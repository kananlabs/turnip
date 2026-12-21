//! The generic HTTP provider: one implementation over the two wire dialects,
//! configured by a resolved endpoint.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use super::chat::{self, ChatDialect};
use super::messages::{self, MessagesDialect};
use super::responses::{self, ResponsesDialect};
use super::{Api, Context, Provider, StreamEvent, StreamObserver, headers_from_json};
use crate::model::ModelInfo;
use crate::transport::{
    HttpError, HttpTransport, RetryObserver, SseParser, StreamRequestError, Tick,
};
use crate::{CoreError, Result};

/// Result of establishing a streaming request. Failed HTTP attempts are
/// returned so caller-specific auth can refresh and retry once.
pub(crate) enum WireOutcome {
    Completed,
    Http(HttpError),
}

pub(crate) fn emit_all(events: Vec<StreamEvent>, observer: &mut dyn StreamObserver) -> Result<()> {
    for event in events {
        if !observer.on_event(event) {
            return Err(CoreError::Aborted);
        }
    }
    Ok(())
}

/// Drive one SSE request over `api`, translating events to `observer`.
pub(crate) fn stream_request(
    transport: &HttpTransport,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: &Value,
    api: Api,
    observer: &mut dyn StreamObserver,
) -> Result<WireOutcome> {
    let reader = {
        let mut retry_observer = StreamRetry { observer };
        match transport.post_sse(url, headers, body, &mut retry_observer) {
            Ok(reader) => reader,
            Err(StreamRequestError::Aborted) => return Err(CoreError::Aborted),
            Err(StreamRequestError::Http(error)) => {
                return Ok(WireOutcome::Http(error));
            }
        }
    };
    let idle_timeout_ms = transport.policy.idle_timeout_ms;
    match api {
        Api::ChatCompletions => {
            let mut translator = chat::ChatTranslator::default();
            let mut parser = SseParser::new();
            loop {
                let chunk = {
                    let mut tick = ObserverTick { observer };
                    reader.next_chunk(&mut tick, idle_timeout_ms)?
                };
                let Some(chunk) = chunk else { break };
                for message in parser.feed(&chunk) {
                    if message.data.trim() == "[DONE]" {
                        translator.mark_done();
                        continue;
                    }
                    let Ok(value) = serde_json::from_str::<Value>(&message.data) else {
                        continue;
                    };
                    emit_all(translator.feed_chunk(&value), observer)?;
                }
            }
            emit_all(translator.finish(), observer)?;
        }
        Api::Messages => {
            let mut translator = messages::MessagesTranslator::default();
            let mut parser = SseParser::new();
            loop {
                let chunk = {
                    let mut tick = ObserverTick { observer };
                    reader.next_chunk(&mut tick, idle_timeout_ms)?
                };
                let Some(chunk) = chunk else { break };
                for message in parser.feed(&chunk) {
                    let Ok(value) = serde_json::from_str::<Value>(&message.data) else {
                        continue;
                    };
                    let (events, finished) = translator.feed(message.event.as_deref(), &value);
                    emit_all(events, observer)?;
                    if finished {
                        return Ok(WireOutcome::Completed);
                    }
                }
            }
            emit_all(translator.finish(), observer)?;
        }
        Api::Responses => {
            let mut translator = responses::ResponsesTranslator::default();
            let mut parser = SseParser::new();
            loop {
                let chunk = {
                    let mut tick = ObserverTick { observer };
                    reader.next_chunk(&mut tick, idle_timeout_ms)?
                };
                let Some(chunk) = chunk else { break };
                for message in parser.feed(&chunk) {
                    let Ok(value) = serde_json::from_str::<Value>(&message.data) else {
                        continue;
                    };
                    let (events, finished) = translator.feed(&value);
                    emit_all(events, observer)?;
                    if finished {
                        return Ok(WireOutcome::Completed);
                    }
                }
            }
            emit_all(translator.finish(), observer)?;
        }
    }
    Ok(WireOutcome::Completed)
}

/// Which `/models` listing dialect an endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataApi {
    /// Flat `{"data": [{"id": ...}]}` (also ollama/llama.cpp shapes).
    OpenAi,
    /// Paged `{"data": [...], "has_more": bool, "last_id": "..."}`.
    Anthropic,
}

/// A provider endpoint with every def/config overlay resolved.
#[derive(Debug, Clone)]
pub struct ResolvedEndpoint {
    pub id: String,
    pub display_name: String,
    pub api: Api,
    pub base_url: String,
    pub api_key: Option<String>,
    pub local: bool,
    pub default_model: Option<String>,
    /// Accepted wire effort values, possibly empty.
    pub efforts: Vec<String>,
    pub chat: ChatDialect,
    pub messages: MessagesDialect,
    pub extra_headers: Option<String>,
    pub extra_body: Option<String>,
    pub metadata_api: MetadataApi,
}

/// A provider over an HTTP endpoint speaking Chat Completions or Messages.
pub struct HttpProvider {
    pub endpoint: ResolvedEndpoint,
    transport: HttpTransport,
    models: Mutex<Option<Vec<ModelInfo>>>,
}

impl HttpProvider {
    pub fn new(endpoint: ResolvedEndpoint, transport: HttpTransport) -> Self {
        HttpProvider {
            endpoint,
            transport,
            models: Mutex::new(None),
        }
    }

    /// Cached model list from the last successful [`Provider::list_models`].
    pub fn cached_models(&self) -> Option<Vec<ModelInfo>> {
        self.models.lock().ok().and_then(|guard| guard.clone())
    }

    fn auth_headers(&self, session_id: &str) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        match self.endpoint.api {
            Api::ChatCompletions => {
                if let Some(key) = &self.endpoint.api_key {
                    headers.insert("Authorization".into(), format!("Bearer {key}"));
                }
            }
            Api::Messages => {
                if let Some(key) = &self.endpoint.api_key {
                    headers.insert("x-api-key".into(), key.clone());
                }
                headers.insert("anthropic-version".into(), "2023-06-01".into());
            }
            Api::Responses => {
                if let Some(key) = &self.endpoint.api_key {
                    headers.insert("Authorization".into(), format!("Bearer {key}"));
                }
                if !session_id.is_empty() {
                    headers.insert("session-id".into(), session_id.to_string());
                    headers.insert("x-client-request-id".into(), session_id.to_string());
                }
            }
        }
        for (name, value) in headers_from_json(self.endpoint.extra_headers.as_deref(), session_id) {
            headers.insert(name, value);
        }
        headers
    }

    fn stream_url(&self) -> String {
        match self.endpoint.api {
            Api::ChatCompletions => format!("{}/chat/completions", self.endpoint.base_url),
            Api::Messages => format!("{}/messages", self.endpoint.base_url),
            Api::Responses => format!("{}/responses", self.endpoint.base_url),
        }
    }

    fn list_models_openai(
        &self,
        headers: &BTreeMap<String, String>,
    ) -> std::result::Result<Vec<ModelInfo>, String> {
        let url = format!("{}/models", self.endpoint.base_url);
        let body = self
            .transport
            .request("GET", &url, headers, None, Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        let value: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
        parse_openai_models(&value)
    }

    fn list_models_anthropic(
        &self,
        headers: &BTreeMap<String, String>,
    ) -> std::result::Result<Vec<ModelInfo>, String> {
        let mut models = Vec::new();
        let mut after: Option<String> = None;
        // Page until has_more clears; one round trip for typical setups.
        for _ in 0..16 {
            let mut url = format!("{}/models?limit=1000", self.endpoint.base_url);
            if let Some(after) = &after {
                url.push_str(&format!("&after={after}"));
            }
            let body = self
                .transport
                .request("GET", &url, headers, None, Some(Duration::from_secs(10)))
                .map_err(|e| e.to_string())?;
            let value: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
            for entry in value
                .get("data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(id) = entry.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let mut info = ModelInfo::new(id);
                info.description = entry
                    .get("display_name")
                    .and_then(Value::as_str)
                    .map(String::from);
                models.push(info);
            }
            match (
                value.get("has_more").and_then(Value::as_bool),
                value.get("last_id").and_then(Value::as_str),
            ) {
                (Some(true), Some(last)) => after = Some(last.to_string()),
                _ => break,
            }
        }
        Ok(models)
    }
}

/// Parse the flat OpenAI-style `/models` body, including OpenRouter's
/// per-model `reasoning.supported_efforts` metadata.
fn parse_openai_models(value: &Value) -> std::result::Result<Vec<ModelInfo>, String> {
    let array = value
        .get("data")
        .or_else(|| value.get("models"))
        .and_then(Value::as_array)
        .ok_or("response holds no model list")?;
    let mut models = Vec::new();
    for entry in array {
        let Some(id) = entry
            .get("id")
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let mut info = ModelInfo::new(id);
        info.description = entry
            .get("description")
            .or_else(|| entry.get("display_name"))
            .and_then(Value::as_str)
            .map(String::from);
        if let Some(efforts) = entry
            .get("reasoning")
            .and_then(|reasoning| reasoning.get("supported_efforts"))
            .and_then(Value::as_array)
        {
            let values: Vec<&str> = efforts.iter().filter_map(Value::as_str).collect();
            info.efforts = crate::effort::EffortSet::from_values(values.into_iter());
        }
        models.push(info);
    }
    Ok(models)
}

impl Provider for HttpProvider {
    fn id(&self) -> &str {
        &self.endpoint.id
    }

    fn display_name(&self) -> &str {
        &self.endpoint.display_name
    }

    fn default_model(&self) -> Option<String> {
        self.endpoint.default_model.clone()
    }

    fn model_label(&self, model: &str) -> String {
        model.to_string()
    }

    fn default_effort(&self) -> Option<String> {
        // Most providers send no reasoning effort unless the user picks one;
        // local servers and backends without the concept stay unset.
        None
    }

    fn list_efforts(&self, model: &str) -> Vec<String> {
        if let Some(info) = self
            .cached_models()
            .and_then(|models| models.into_iter().find(|info| info.id == model))
            && info.efforts.known
        {
            return info.efforts.values;
        }
        self.endpoint.efforts.clone()
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        if let Some(models) = self.cached_models() {
            return models.into_iter().find(|info| info.id == model);
        }
        // Fetch metadata on first need so headless and configured-model runs
        // see context limits and capabilities without a picker side effect.
        // A failed fetch is cached as an empty list so a request loop does
        // not retry the metadata endpoint on every round trip.
        let models = match self.list_models() {
            Ok(models) => models,
            Err(_) => {
                if let Ok(mut guard) = self.models.lock()
                    && guard.is_none()
                {
                    *guard = Some(Vec::new());
                }
                return None;
            }
        };
        models.into_iter().find(|info| info.id == model)
    }

    fn is_local(&self) -> bool {
        self.endpoint.local
    }

    fn list_models(&self) -> std::result::Result<Vec<ModelInfo>, String> {
        let headers = self.auth_headers("");
        let models = match self.endpoint.metadata_api {
            MetadataApi::OpenAi => self.list_models_openai(&headers)?,
            MetadataApi::Anthropic => self.list_models_anthropic(&headers)?,
        };
        if let Ok(mut guard) = self.models.lock() {
            *guard = Some(models.clone());
        }
        Ok(models)
    }

    fn stream(
        &self,
        context: &Context,
        model: &str,
        observer: &mut dyn StreamObserver,
    ) -> Result<()> {
        let mut body = match self.endpoint.api {
            Api::ChatCompletions => chat::build_body(context, model, &self.endpoint.chat),
            Api::Messages => messages::build_body(context, model, &self.endpoint.messages),
            Api::Responses => responses::build_body(
                context,
                model,
                &ResponsesDialect {
                    provider: self.endpoint.id.clone(),
                },
            ),
        };
        chat::merge_extra_body(&mut body, self.endpoint.extra_body.as_deref());

        let mut headers = self.auth_headers(context.session_id);
        headers.insert("Accept".into(), "text/event-stream".into());
        let url = self.stream_url();

        match stream_request(
            &self.transport,
            &url,
            &headers,
            &body,
            self.endpoint.api,
            observer,
        )? {
            WireOutcome::Completed => Ok(()),
            WireOutcome::Http(error) => {
                let _ = observer.on_event(StreamEvent::Error {
                    message: error.to_string(),
                    http_status: error.status,
                    usage: None,
                    response: None,
                });
                Ok(())
            }
        }
    }
}

/// Feeds retry decisions and ticks to the transport during connection
/// establishment.
struct StreamRetry<'a> {
    observer: &'a mut dyn StreamObserver,
}

impl<'a> Tick for StreamRetry<'a> {
    fn tick(&mut self) -> bool {
        self.observer.tick()
    }
}

impl<'a> RetryObserver for StreamRetry<'a> {
    fn on_retry(&mut self, attempt: u32, max_attempts: u32, delay_ms: u64, status: Option<u16>) {
        let _ = self.observer.on_event(StreamEvent::Retry {
            attempt,
            max_attempts,
            delay_ms,
            http_status: status.unwrap_or(0),
        });
    }
}

/// Ticks the observer while the stream body is read.
struct ObserverTick<'a> {
    observer: &'a mut dyn StreamObserver,
}

impl<'a> Tick for ObserverTick<'a> {
    fn tick(&mut self) -> bool {
        self.observer.tick()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn openrouter_endpoint() -> ResolvedEndpoint {
        ResolvedEndpoint {
            id: "openrouter".into(),
            display_name: "OpenRouter".into(),
            api: Api::ChatCompletions,
            base_url: "https://openrouter.ai/api/v1".into(),
            api_key: None,
            local: false,
            default_model: None,
            efforts: ["minimal", "low", "medium", "high", "xhigh", "max"]
                .iter()
                .map(|e| e.to_string())
                .collect(),
            chat: ChatDialect::default(),
            messages: MessagesDialect::default(),
            extra_headers: None,
            extra_body: None,
            metadata_api: MetadataApi::OpenAi,
        }
    }

    #[test]
    fn openrouter_models_use_supported_efforts_when_present() {
        let value = serde_json::json!({
            "data": [
                {
                    "id": "google/gemini-3.5-flash",
                    "reasoning": {"supported_efforts": ["high", "medium", "low", "minimal"]}
                },
                {"id": "openrouter/auto"},
                {
                    "id": "no-effort-model",
                    "reasoning": {"supported_efforts": []}
                }
            ]
        });
        let models = parse_openai_models(&value).unwrap();
        assert_eq!(
            models[0].efforts.values,
            vec!["high", "medium", "low", "minimal"]
        );
        assert!(!models[1].efforts.known);
        assert!(models[2].efforts.known);
        assert!(models[2].efforts.values.is_empty());

        let provider = HttpProvider::new(
            openrouter_endpoint(),
            HttpTransport::new(crate::transport::RetryPolicy::default()),
        );
        *provider.models.lock().unwrap() = Some(models);
        assert_eq!(
            provider.list_efforts("google/gemini-3.5-flash"),
            vec!["high", "medium", "low", "minimal"]
        );
        assert_eq!(
            provider.list_efforts("openrouter/auto"),
            vec!["minimal", "low", "medium", "high", "xhigh", "max"]
        );
        assert!(provider.list_efforts("no-effort-model").is_empty());

        let mut config = crate::config::Config::default();
        config.set_run("effort", Some("xhigh"));
        assert_eq!(
            crate::agent::resolve_effort(&provider, &config, Some("google/gemini-3.5-flash")),
            None
        );
        config.set_run("effort", Some("minimal"));
        assert_eq!(
            crate::agent::resolve_effort(&provider, &config, Some("google/gemini-3.5-flash"))
                .as_deref(),
            Some("minimal")
        );
    }
}
