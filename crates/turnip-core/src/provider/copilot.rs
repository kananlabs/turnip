//! GitHub Copilot provider: OAuth device-code login, Copilot token exchange
//! and refresh, per-model wire API selection, and Copilot request headers.
//!
//! The authentication flow and request headers mirror omp's GitHub Copilot
//! implementation (`packages/ai/src/auth/oauth/github-copilot.ts` and
//! `packages/ai/src/api/github-copilot-headers.ts`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::chat::{self, ChatDialect};
use super::http::{WireOutcome, stream_request};
use super::messages::{self, MessagesDialect};
use super::responses::{self, ResponsesDialect};
use super::{Api, Context, Provider, StreamEvent, StreamObserver, headers_from_json};
use crate::auth::{self, OAuthCredential};
use crate::effort::EffortSet;
use crate::item::Item;
use crate::model::{Capability, ModelInfo};
use crate::transport::HttpTransport;
use crate::{CoreError, Result};

const PROVIDER_ID: &str = "github-copilot";
const CLIENT_ID_B64: &str = "SXYxLmI1MDdhMDhjODdlY2ZlOTg=";
const USER_AGENT: &str = "GitHubCopilotChat/0.35.0";
const EDITOR_VERSION: &str = "vscode/1.107.0";
const EDITOR_PLUGIN_VERSION: &str = "copilot-chat/0.35.0";
const INTEGRATION_ID: &str = "vscode-chat";
const COPILOT_API_VERSION: &str = "2026-06-01";
const DEFAULT_BASE_URL: &str = "https://api.individual.githubcopilot.com";
const TOKEN_REFRESH_MARGIN_MS: i64 = 5 * 60 * 1000;

fn client_id() -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(CLIENT_ID_B64)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Normalize a GitHub Enterprise URL/domain to a bare hostname.
pub fn normalize_domain(input: &str) -> std::result::Result<Option<String>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let host_part = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let host = host_part.split('/').next().unwrap_or("").trim();
    if host.is_empty()
        || host.contains('@')
        || host.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!("invalid GitHub Enterprise URL/domain: {input}"));
    }
    let host = if host.starts_with('[') {
        host
    } else {
        host.split(':').next().unwrap_or(host)
    };
    Ok(Some(host.to_ascii_lowercase()))
}

fn copilot_urls(domain: &str) -> (String, String, String) {
    (
        format!("https://{domain}/login/device/code"),
        format!("https://{domain}/login/oauth/access_token"),
        format!("https://api.{domain}/copilot_internal/v2/token"),
    )
}

fn base_copilot_headers(token: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".into(), format!("Bearer {token}"));
    headers.insert("User-Agent".into(), USER_AGENT.into());
    headers.insert("Editor-Version".into(), EDITOR_VERSION.into());
    headers.insert("Editor-Plugin-Version".into(), EDITOR_PLUGIN_VERSION.into());
    headers.insert("Copilot-Integration-Id".into(), INTEGRATION_ID.into());
    headers
}

fn proxy_ep_from_token(token: &str) -> Option<&str> {
    let marker = "proxy-ep=";
    let start = token.find(marker)? + marker.len();
    let rest = &token[start..];
    let end = rest.find(';').unwrap_or(rest.len());
    let host = &rest[..end];
    (!host.is_empty()).then_some(host)
}

/// Derive the Copilot API base URL from a Copilot token's `proxy-ep`, with
/// enterprise and individual fallbacks.
pub fn copilot_base_url(token: &str, enterprise_domain: Option<&str>) -> String {
    if let Some(proxy) = proxy_ep_from_token(token) {
        let host = match proxy.strip_prefix("proxy.") {
            Some(rest) => format!("api.{rest}"),
            None => proxy.to_string(),
        };
        return format!("https://{host}");
    }
    match enterprise_domain {
        Some(domain) if !domain.is_empty() => format!("https://copilot-api.{domain}"),
        _ => DEFAULT_BASE_URL.to_string(),
    }
}

fn resolve_base_url(
    token: &str,
    enterprise_domain: Option<&str>,
    override_url: Option<&str>,
) -> String {
    match override_url {
        Some(url) => url.trim_end_matches('/').to_string(),
        None => copilot_base_url(token, enterprise_domain),
    }
}

fn not_logged_in() -> String {
    "GitHub Copilot is not logged in — run `turnip login github-copilot` or set COPILOT_GITHUB_TOKEN".into()
}

#[derive(Debug)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    interval_secs: u64,
    expires_in_secs: u64,
}

enum PollResult {
    Complete(String),
    Pending,
    SlowDown(Option<u64>),
    Failed(String),
}

fn start_device_flow(
    transport: &HttpTransport,
    domain: &str,
) -> std::result::Result<DeviceCode, String> {
    let (device_url, _, _) = copilot_urls(domain);
    let mut headers = BTreeMap::new();
    headers.insert("Accept".into(), "application/json".into());
    headers.insert("User-Agent".into(), USER_AGENT.into());
    let client_id = client_id();
    let body = transport
        .request_form(
            &device_url,
            &headers,
            &[("client_id", client_id.as_str()), ("scope", "read:user")],
            Some(Duration::from_secs(15)),
        )
        .map_err(|error| format!("GitHub device flow failed: {error}"))?;
    let value: Value = serde_json::from_str(&body)
        .map_err(|error| format!("invalid GitHub device code response: {error}"))?;
    let device_code = value
        .get("device_code")
        .and_then(Value::as_str)
        .ok_or("invalid GitHub device code response")?
        .to_string();
    let user_code = value
        .get("user_code")
        .and_then(Value::as_str)
        .ok_or("invalid GitHub device code response")?
        .to_string();
    let verification_uri = value
        .get("verification_uri")
        .and_then(Value::as_str)
        .ok_or("invalid GitHub device code response")?
        .to_string();
    if !verification_uri.starts_with("https://") {
        return Err("untrusted verification_uri in device code response".into());
    }
    let interval_secs = value
        .get("interval")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .max(1);
    let expires_in_secs = value
        .get("expires_in")
        .and_then(Value::as_u64)
        .ok_or("invalid GitHub device code response")?;
    Ok(DeviceCode {
        device_code,
        user_code,
        verification_uri,
        interval_secs,
        expires_in_secs,
    })
}

fn poll_device_token_once(
    transport: &HttpTransport,
    domain: &str,
    device: &DeviceCode,
) -> std::result::Result<PollResult, String> {
    let (_, token_url, _) = copilot_urls(domain);
    let mut headers = BTreeMap::new();
    headers.insert("Accept".into(), "application/json".into());
    headers.insert("User-Agent".into(), USER_AGENT.into());
    let client_id = client_id();
    let form = [
        ("client_id", client_id.as_str()),
        ("device_code", device.device_code.as_str()),
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
    ];
    let body =
        match transport.request_form(&token_url, &headers, &form, Some(Duration::from_secs(15))) {
            Ok(body) => body,
            Err(error) => {
                let message = error.message.trim();
                if message == "authorization_pending" {
                    return Ok(PollResult::Pending);
                }
                if message == "slow_down" {
                    return Ok(PollResult::SlowDown(None));
                }
                return Ok(PollResult::Failed(format!("Device flow failed: {error}")));
            }
        };
    let value: Value = serde_json::from_str(&body)
        .map_err(|error| format!("invalid GitHub device token response: {error}"))?;
    if let Some(token) = value.get("access_token").and_then(Value::as_str) {
        return Ok(PollResult::Complete(token.to_string()));
    }
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return Ok(match error {
            "authorization_pending" => PollResult::Pending,
            "slow_down" => PollResult::SlowDown(value.get("interval").and_then(Value::as_u64)),
            other => {
                let description = value
                    .get("error_description")
                    .and_then(Value::as_str)
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default();
                PollResult::Failed(format!("Device flow failed: {other}{description}"))
            }
        });
    }
    Ok(PollResult::Failed(
        "invalid GitHub device token response".into(),
    ))
}

fn poll_device_token(
    transport: &HttpTransport,
    domain: &str,
    device: &DeviceCode,
) -> std::result::Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(device.expires_in_secs);
    let mut interval = Duration::from_secs(device.interval_secs.max(1));
    let wait = |duration: Duration| -> std::result::Result<(), String> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Device flow timed out".into());
        }
        std::thread::sleep(duration.min(remaining));
        Ok(())
    };
    wait(interval)?;
    loop {
        match poll_device_token_once(transport, domain, device)? {
            PollResult::Complete(token) => return Ok(token),
            PollResult::Pending => {}
            PollResult::SlowDown(server_interval) => {
                interval = match server_interval {
                    Some(seconds) if seconds > 0 => Duration::from_secs(seconds.max(1)),
                    _ => (interval + Duration::from_secs(5)).max(Duration::from_secs(1)),
                };
            }
            PollResult::Failed(message) => return Err(message),
        }
        if Instant::now() >= deadline {
            return Err("Device flow timed out".into());
        }
        wait(interval)?;
    }
}

/// Exchange a GitHub OAuth access token for a Copilot session token.
fn refresh_copilot_token(
    transport: &HttpTransport,
    refresh_token: &str,
    enterprise_domain: Option<&str>,
) -> std::result::Result<OAuthCredential, String> {
    let domain = enterprise_domain
        .filter(|d| !d.is_empty())
        .unwrap_or("github.com");
    let (_, _, token_url) = copilot_urls(domain);
    let mut headers = base_copilot_headers(refresh_token);
    headers.insert("Accept".into(), "application/json".into());
    let body = transport
        .request(
            "GET",
            &token_url,
            &headers,
            None,
            Some(Duration::from_secs(15)),
        )
        .map_err(|error| {
            format!(
                "GitHub Copilot token exchange failed: {error} — try `turnip login github-copilot`"
            )
        })?;
    let value: Value = serde_json::from_str(&body)
        .map_err(|error| format!("invalid Copilot token response: {error}"))?;
    let token = value
        .get("token")
        .and_then(Value::as_str)
        .ok_or("invalid Copilot token response: missing token")?
        .to_string();
    let expires_at = value
        .get("expires_at")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|number| number as i64))
        })
        .ok_or("invalid Copilot token response: missing expires_at")?;
    let expires = expires_at
        .saturating_mul(1000)
        .saturating_sub(TOKEN_REFRESH_MARGIN_MS);
    Ok(OAuthCredential::oauth(
        refresh_token,
        token,
        expires,
        enterprise_domain.map(String::from),
    ))
}

/// Best-effort policy enablement for Copilot models the account lists as
/// `unconfigured` (some Claude/Grok models require this before use).
fn enable_pending_models(
    transport: &HttpTransport,
    token: &str,
    base_url: &str,
) -> std::result::Result<(), String> {
    let mut headers = base_copilot_headers(token);
    headers.insert("Accept".into(), "application/json".into());
    headers.insert("X-GitHub-Api-Version".into(), COPILOT_API_VERSION.into());
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let body = transport
        .request("GET", &url, &headers, None, Some(Duration::from_secs(15)))
        .map_err(|error| error.to_string())?;
    let value: Value = serde_json::from_str(&body).map_err(|error| error.to_string())?;
    let Some(data) = value.get("data").and_then(Value::as_array) else {
        return Ok(());
    };
    let ids: Vec<String> = data
        .iter()
        .filter_map(|entry| {
            let id = entry.get("id").and_then(Value::as_str)?;
            if entry.pointer("/policy/state").and_then(Value::as_str) != Some("unconfigured") {
                return None;
            }
            if entry.get("model_picker_enabled").and_then(Value::as_bool) == Some(false) {
                return None;
            }
            if entry.pointer("/capabilities/type").and_then(Value::as_str) == Some("decisions") {
                return None;
            }
            if entry
                .pointer("/capabilities/supports/tool_calls")
                .and_then(Value::as_bool)
                == Some(false)
            {
                return None;
            }
            Some(id.to_string())
        })
        .collect();
    for id in ids {
        let url = format!("{}/models/{id}/policy", base_url.trim_end_matches('/'));
        let mut headers = base_copilot_headers(token);
        headers.insert("openai-intent".into(), "chat-policy".into());
        headers.insert("x-interaction-type".into(), "chat-policy".into());
        match transport.request(
            "POST",
            &url,
            &headers,
            Some(&json!({ "state": "enabled" })),
            Some(Duration::from_secs(15)),
        ) {
            Ok(_) => {}
            Err(error) if error.status == Some(429) => break,
            Err(_) => continue,
        }
    }
    Ok(())
}

/// Run the GitHub device-code login flow and return a Copilot OAuth
/// credential. `notify` receives human-readable instructions to display.
pub fn login(
    transport: &HttpTransport,
    enterprise: Option<&str>,
    notify: &mut dyn FnMut(&str),
) -> std::result::Result<OAuthCredential, String> {
    let enterprise_domain = normalize_domain(enterprise.unwrap_or(""))?;
    let domain = enterprise_domain.as_deref().unwrap_or("github.com");
    let device = start_device_flow(transport, domain)?;
    notify(&format!(
        "Open {} in your browser and enter code: {}",
        device.verification_uri, device.user_code
    ));
    let github_token = poll_device_token(transport, domain, &device)?;
    let credential = refresh_copilot_token(transport, &github_token, enterprise_domain.as_deref())?;
    let base_url = copilot_base_url(&credential.access, enterprise_domain.as_deref());
    let _ = enable_pending_models(transport, &credential.access, &base_url);
    Ok(credential)
}

/// Pick the wire API for a Copilot model id. Claude 4/5 models use Anthropic
/// Messages; GPT, Grok, OSWE, and MAI models use OpenAI Responses; other
/// chat models use Chat Completions.
pub fn copilot_model_api(model: &str) -> Api {
    if is_claude_copilot(model) {
        return Api::Messages;
    }
    if model.starts_with("gpt-")
        || model.starts_with("grok-")
        || model.starts_with("oswe")
        || model.starts_with("mai-")
    {
        return Api::Responses;
    }
    Api::ChatCompletions
}

fn is_claude_copilot(model: &str) -> bool {
    let Some(rest) = model.strip_prefix("claude-") else {
        return false;
    };
    let Some((family, version)) = rest.split_once('-') else {
        return false;
    };
    if !matches!(family, "haiku" | "sonnet" | "opus" | "fable") {
        return false;
    }
    let mut chars = version.chars();
    matches!(chars.next(), Some('4' | '5')) && matches!(chars.next(), None | Some('.' | '-'))
}

/// Parse the authenticated account's Copilot `/models` catalog into the
/// picker's model list. Classifier, non-tool, disabled, and Responses-only
/// models are excluded.
pub fn parse_copilot_catalog(value: &Value, base_url: &str) -> Vec<ModelInfo> {
    let Some(data) = value.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut picker_models = Vec::new();
    let mut policy_models = Vec::new();
    for entry in data {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        if entry.pointer("/capabilities/type").and_then(Value::as_str) == Some("decisions") {
            continue;
        }
        if entry
            .pointer("/capabilities/supports/tool_calls")
            .and_then(Value::as_bool)
            == Some(false)
        {
            continue;
        }
        let policy_state = entry.pointer("/policy/state").and_then(Value::as_str);
        if policy_state == Some("disabled") {
            continue;
        }
        let api = copilot_model_api(id);
        let mut info = ModelInfo::new(id);
        info.description = entry
            .get("name")
            .or_else(|| entry.get("display_name"))
            .and_then(Value::as_str)
            .map(String::from);
        let limits = entry.pointer("/capabilities/limits");
        info.context_window = limits
            .and_then(|limits| limits.get("max_context_window_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        info.max_output = limits
            .and_then(|limits| limits.get("max_output_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let supports = entry.pointer("/capabilities/supports");
        if let Some(vision) = supports
            .and_then(|supports| supports.get("vision"))
            .and_then(Value::as_bool)
        {
            info.image_input = Capability::from_bool(vision);
        }
        if let Some(tools) = supports
            .and_then(|supports| supports.get("tool_calls"))
            .and_then(Value::as_bool)
        {
            info.tools = Capability::from_bool(tools);
        }
        if let Some(efforts) = supports
            .and_then(|supports| {
                supports
                    .get("reasoning_effort")
                    .or_else(|| supports.get("reasoning_efforts"))
            })
            .and_then(Value::as_array)
        {
            let values: Vec<&str> = efforts.iter().filter_map(Value::as_str).collect();
            info.efforts = EffortSet::from_values(values.into_iter());
        }
        if !info.efforts.known {
            match api {
                Api::Messages => {
                    info.efforts = EffortSet::from_values(
                        ["minimal", "low", "medium", "high", "xhigh"].into_iter(),
                    );
                }
                Api::Responses => {
                    info.efforts = EffortSet::from_values(["low", "medium", "high"].into_iter());
                }
                Api::ChatCompletions => {}
            }
        }
        let picker = entry.get("model_picker_enabled").and_then(Value::as_bool) == Some(true);
        if picker {
            picker_models.push(info.clone());
        }
        if policy_state == Some("enabled") {
            policy_models.push(info);
        }
    }
    if !picker_models.is_empty() {
        return picker_models;
    }
    // Some individual accounts report no picker models until policies are
    // enabled; fall back to explicitly enabled policy models there.
    if base_url.trim_end_matches('/') == DEFAULT_BASE_URL {
        policy_models
    } else {
        Vec::new()
    }
}

pub(crate) enum TokenSource {
    Static(String),
    OAuth {
        path: PathBuf,
        cache: Mutex<Option<OAuthCredential>>,
    },
}

impl TokenSource {
    fn can_refresh(&self) -> bool {
        matches!(self, TokenSource::OAuth { .. })
    }

    fn session(
        &self,
        transport: &HttpTransport,
        base_url_override: Option<&str>,
        force_refresh: bool,
    ) -> std::result::Result<CopilotSession, String> {
        match self {
            TokenSource::Static(token) => Ok(CopilotSession {
                token: token.clone(),
                base_url: resolve_base_url(token, None, base_url_override),
            }),
            TokenSource::OAuth { path, cache } => {
                let mut guard = cache.lock().unwrap_or_else(|error| error.into_inner());
                if guard.is_none() {
                    *guard = auth::read_credential(path, PROVIDER_ID);
                }
                let Some(credential) = guard.as_ref() else {
                    return Err(not_logged_in());
                };
                let needs_refresh = force_refresh
                    || credential.access.is_empty()
                    || credential.expires <= now_ms() + 60_000;
                if needs_refresh {
                    let refreshed = refresh_copilot_token(
                        transport,
                        &credential.refresh,
                        credential.enterprise_url.as_deref(),
                    )?;
                    let _ = auth::write_credential(path, PROVIDER_ID, &refreshed);
                    *guard = Some(refreshed);
                }
                let credential = guard.as_ref().expect("credential set above");
                Ok(CopilotSession {
                    token: credential.access.clone(),
                    base_url: resolve_base_url(
                        &credential.access,
                        credential.enterprise_url.as_deref(),
                        base_url_override,
                    ),
                })
            }
        }
    }
}

struct CopilotSession {
    token: String,
    base_url: String,
}

/// Configuration captured from the registry for one Copilot provider.
pub struct CopilotOptions {
    pub id: String,
    pub display_name: String,
    pub base_url_override: Option<String>,
    pub extra_headers: Option<String>,
    pub extra_body: Option<String>,
    pub max_tokens: i64,
    pub default_model: Option<String>,
}

pub struct CopilotProvider {
    id: String,
    display_name: String,
    transport: HttpTransport,
    token: TokenSource,
    base_url_override: Option<String>,
    extra_headers: Option<String>,
    extra_body: Option<String>,
    max_tokens: i64,
    default_model: Option<String>,
    models: Mutex<Option<Vec<ModelInfo>>>,
}

impl CopilotProvider {
    pub(crate) fn new(
        transport: HttpTransport,
        token: TokenSource,
        options: CopilotOptions,
    ) -> CopilotProvider {
        CopilotProvider {
            id: options.id,
            display_name: options.display_name,
            transport,
            token,
            base_url_override: options.base_url_override,
            extra_headers: options.extra_headers,
            extra_body: options.extra_body,
            max_tokens: options.max_tokens,
            default_model: options.default_model,
            models: Mutex::new(None),
        }
    }

    pub(crate) fn static_token(token: String) -> TokenSource {
        TokenSource::Static(token)
    }

    pub(crate) fn oauth_token(path: PathBuf) -> TokenSource {
        TokenSource::OAuth {
            path,
            cache: Mutex::new(None),
        }
    }

    fn cached_models(&self) -> Option<Vec<ModelInfo>> {
        self.models.lock().ok().and_then(|guard| guard.clone())
    }

    fn session(&self, force_refresh: bool) -> std::result::Result<CopilotSession, String> {
        self.token.session(
            &self.transport,
            self.base_url_override.as_deref(),
            force_refresh,
        )
    }

    fn fetch_models(&self) -> std::result::Result<Vec<ModelInfo>, String> {
        let mut force_refresh = false;
        for attempt in 0..2 {
            let session = self.session(force_refresh)?;
            let mut headers = base_copilot_headers(&session.token);
            headers.insert("Accept".into(), "application/json".into());
            headers.insert("X-GitHub-Api-Version".into(), COPILOT_API_VERSION.into());
            let url = format!("{}/models", session.base_url.trim_end_matches('/'));
            match self
                .transport
                .request("GET", &url, &headers, None, Some(Duration::from_secs(15)))
            {
                Ok(body) => {
                    let value: Value = serde_json::from_str(&body)
                        .map_err(|error| format!("invalid Copilot model catalog: {error}"))?;
                    return Ok(parse_copilot_catalog(&value, &session.base_url));
                }
                Err(error)
                    if error.status == Some(401) && self.token.can_refresh() && attempt == 0 =>
                {
                    force_refresh = true;
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        Err("GitHub Copilot model listing failed after token refresh".into())
    }

    fn stream_headers(&self, context: &Context, token: &str, api: Api) -> BTreeMap<String, String> {
        let mut headers = base_copilot_headers(token);
        headers.insert("Accept".into(), "text/event-stream".into());
        if api == Api::Messages {
            headers.insert("anthropic-version".into(), "2023-06-01".into());
        }
        if api == Api::Responses && !context.session_id.is_empty() {
            headers.insert("session-id".into(), context.session_id.to_string());
            headers.insert("x-client-request-id".into(), context.session_id.to_string());
        }
        headers.insert(
            "X-Initiator".into(),
            if last_item_is_user(context.items) {
                "user".into()
            } else {
                "agent".into()
            },
        );
        headers.insert("Openai-Intent".into(), "conversation-edits".into());
        if context_has_images(context) {
            headers.insert("Copilot-Vision-Request".into(), "true".into());
        }
        for (name, value) in headers_from_json(self.extra_headers.as_deref(), context.session_id) {
            headers.insert(name, value);
        }
        headers
    }
}

fn last_item_is_user(items: &[Item]) -> bool {
    items
        .iter()
        .rev()
        .find(|item| !matches!(item, Item::Boundary | Item::Usage(_)))
        .is_none_or(|item| matches!(item, Item::User { .. }))
}

fn context_has_images(context: &Context) -> bool {
    context.image_input
        && context.items.iter().any(|item| match item {
            Item::User { images, .. } | Item::ToolResult { images, .. } => !images.is_empty(),
            _ => false,
        })
}

fn stream_url(base_url: &str, api: Api) -> String {
    let base = base_url.trim_end_matches('/');
    match api {
        Api::ChatCompletions => format!("{base}/chat/completions"),
        Api::Messages => {
            if base.ends_with("/v1") {
                format!("{base}/messages")
            } else {
                format!("{base}/v1/messages")
            }
        }
        Api::Responses => format!("{base}/responses"),
    }
}

impl Provider for CopilotProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn default_model(&self) -> Option<String> {
        self.default_model.clone()
    }

    fn model_label(&self, model: &str) -> String {
        model.to_string()
    }

    fn default_effort(&self) -> Option<String> {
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
        match copilot_model_api(model) {
            Api::Messages => ["minimal", "low", "medium", "high", "xhigh"]
                .iter()
                .map(|level| level.to_string())
                .collect(),
            Api::Responses => ["low", "medium", "high"]
                .iter()
                .map(|level| level.to_string())
                .collect(),
            Api::ChatCompletions => Vec::new(),
        }
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        if let Some(models) = self.cached_models() {
            return models.into_iter().find(|info| info.id == model);
        }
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
        false
    }

    fn list_models(&self) -> std::result::Result<Vec<ModelInfo>, String> {
        let models = self.fetch_models()?;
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
        let api = copilot_model_api(model);
        let mut force_refresh = false;
        for attempt in 0..2 {
            let session = self.session(force_refresh).map_err(CoreError::message)?;
            let mut body = match api {
                Api::ChatCompletions => chat::build_body(
                    context,
                    model,
                    &ChatDialect {
                        reasoning_roundtrip: None,
                        send_stream_options: true,
                        reasoning_required: false,
                    },
                ),
                Api::Messages => messages::build_body(
                    context,
                    model,
                    &MessagesDialect {
                        max_tokens: self.max_tokens,
                        strict_signatures: true,
                    },
                ),
                Api::Responses => responses::build_body(
                    context,
                    model,
                    &ResponsesDialect {
                        provider: self.id.clone(),
                    },
                ),
            };
            if let Some(extra) = self.extra_body.as_deref() {
                chat::merge_extra_body(&mut body, Some(extra));
            }
            let headers = self.stream_headers(context, &session.token, api);
            let url = stream_url(&session.base_url, api);
            match stream_request(&self.transport, &url, &headers, &body, api, observer)? {
                WireOutcome::Completed => return Ok(()),
                WireOutcome::Http(error)
                    if error.status == Some(401) && self.token.can_refresh() && attempt == 0 =>
                {
                    force_refresh = true;
                }
                WireOutcome::Http(error) => {
                    let _ = observer.on_event(StreamEvent::Error {
                        message: error.to_string(),
                        http_status: error.status,
                        usage: None,
                        response: None,
                    });
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::{Item, ItemImage};

    #[test]
    fn routes_copilot_models_by_family() {
        assert_eq!(copilot_model_api("claude-sonnet-4.6"), Api::Messages);
        assert_eq!(copilot_model_api("claude-opus-5"), Api::Messages);
        assert_eq!(
            copilot_model_api("gemini-3-flash-preview"),
            Api::ChatCompletions
        );
        assert_eq!(copilot_model_api("gpt-5.3-codex"), Api::Responses);
        assert_eq!(copilot_model_api("grok-code-fast-1"), Api::Responses);
        assert_eq!(copilot_model_api("oswe-v1"), Api::Responses);
        assert_eq!(copilot_model_api("mai-code-1"), Api::Responses);
        assert_eq!(copilot_model_api("claude-3.5-sonnet"), Api::ChatCompletions);
    }

    #[test]
    fn derives_base_url_from_token_proxy_and_enterprise() {
        let token = "tid=test;exp=9999999999;proxy-ep=proxy.individual.githubcopilot.com;";
        assert_eq!(
            copilot_base_url(token, None),
            "https://api.individual.githubcopilot.com"
        );
        assert_eq!(
            copilot_base_url("opaque", Some("company.ghe.com")),
            "https://copilot-api.company.ghe.com"
        );
        assert_eq!(copilot_base_url("opaque", None), DEFAULT_BASE_URL);
    }

    #[test]
    fn normalizes_enterprise_domains() {
        assert_eq!(normalize_domain(" ").unwrap(), None);
        assert_eq!(
            normalize_domain("https://Company.GHE.com/login").unwrap(),
            Some("company.ghe.com".into())
        );
        assert_eq!(
            normalize_domain("company.ghe.com").unwrap(),
            Some("company.ghe.com".into())
        );
        assert!(normalize_domain("bad domain").is_err());
    }

    #[test]
    fn parses_catalog_filters_and_metadata() {
        let value = json!({
            "data": [
                {
                    "id": "claude-sonnet-4.6",
                    "name": "Claude Sonnet 4.6",
                    "model_picker_enabled": true,
                    "capabilities": {
                        "type": "chat",
                        "limits": {
                            "max_context_window_tokens": 1000000,
                            "max_output_tokens": 64000
                        },
                        "supports": {"tool_calls": true, "vision": true}
                    }
                },
                {
                    "id": "gpt-5.3-codex",
                    "model_picker_enabled": true,
                    "capabilities": {
                        "type": "chat",
                        "supports": {"tool_calls": true}
                    }
                },
                {
                    "id": "gemini-3-flash-preview",
                    "model_picker_enabled": true,
                    "capabilities": {
                        "type": "chat",
                        "supports": {"tool_calls": true, "vision": true}
                    }
                },
                {
                    "id": "disabled-model",
                    "model_picker_enabled": true,
                    "policy": {"state": "disabled"},
                    "capabilities": {"supports": {"tool_calls": true}}
                },
                {
                    "id": "no-tools",
                    "model_picker_enabled": true,
                    "capabilities": {"supports": {"tool_calls": false}}
                },
                {
                    "id": "decision-model",
                    "capabilities": {"type": "decisions", "supports": {}}
                },
                {
                    "id": "hidden-model",
                    "model_picker_enabled": false,
                    "capabilities": {"supports": {"tool_calls": true}}
                }
            ]
        });
        let models = parse_copilot_catalog(&value, DEFAULT_BASE_URL);
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "claude-sonnet-4.6",
                "gpt-5.3-codex",
                "gemini-3-flash-preview"
            ]
        );
        let claude = &models[0];
        assert_eq!(claude.context_window, 1_000_000);
        assert_eq!(claude.max_output, 64_000);
        assert!(claude.image_input.permits());
        assert_eq!(
            claude.efforts.values,
            vec!["minimal", "low", "medium", "high", "xhigh"]
        );
    }

    #[test]
    fn catalog_explicit_empty_efforts_stay_empty() {
        let value = json!({
            "data": [{
                "id": "claude-sonnet-4.6",
                "model_picker_enabled": true,
                "capabilities": {
                    "supports": {
                        "tool_calls": true,
                        "vision": true,
                        "reasoning_effort": []
                    }
                }
            }]
        });
        let models = parse_copilot_catalog(&value, DEFAULT_BASE_URL);
        assert_eq!(models.len(), 1);
        assert!(models[0].efforts.known);
        assert!(models[0].efforts.values.is_empty());
    }

    #[test]
    fn catalog_policy_fallback_only_on_individual_endpoint() {
        let value = json!({
            "data": [{
                "id": "claude-sonnet-4.6",
                "model_picker_enabled": false,
                "policy": {"state": "enabled"},
                "capabilities": {"supports": {"tool_calls": true}}
            }]
        });
        assert_eq!(parse_copilot_catalog(&value, DEFAULT_BASE_URL).len(), 1);
        assert!(parse_copilot_catalog(&value, "https://copilot-api.company.ghe.com").is_empty());
    }

    #[test]
    fn request_headers_track_initiator_and_vision() {
        let items = vec![Item::user("hello"), Item::Boundary, Item::assistant("hi")];
        assert!(!last_item_is_user(&items));
        let image = ItemImage {
            mime: "image/png".into(),
            data_b64: "aGVsbG8=".into(),
            width: 1,
            height: 1,
        };
        let image_items = vec![Item::User {
            text: "look".into(),
            images: vec![image],
            origin: crate::item::ItemOrigin::None,
        }];
        let context = Context {
            system_prompt: None,
            items: &image_items,
            tools: &[],
            effort: None,
            image_input: true,
            session_id: "s1",
        };
        assert!(last_item_is_user(&image_items));
        assert!(context_has_images(&context));
        let empty = Context {
            items: &items,
            image_input: true,
            ..context
        };
        assert!(!context_has_images(&empty));
    }

    #[test]
    fn stream_urls_match_copilot_paths() {
        assert_eq!(
            stream_url(
                "https://api.individual.githubcopilot.com",
                Api::ChatCompletions
            ),
            "https://api.individual.githubcopilot.com/chat/completions"
        );
        assert_eq!(
            stream_url("https://api.individual.githubcopilot.com", Api::Messages),
            "https://api.individual.githubcopilot.com/v1/messages"
        );
        assert_eq!(
            stream_url("https://proxy.example/v1/", Api::Messages),
            "https://proxy.example/v1/messages"
        );
        assert_eq!(
            stream_url("https://api.individual.githubcopilot.com", Api::Responses),
            "https://api.individual.githubcopilot.com/responses"
        );
    }
}
