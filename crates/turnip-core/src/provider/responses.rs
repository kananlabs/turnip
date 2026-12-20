//! OpenAI-compatible Responses API dialect: request construction and
//! stream-event translation.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::{Context, StreamEvent, StreamUsage, ToolDef};
use crate::item::{Item, ItemImage, StreamResponse, image_keep_plan, item_image_placeholder};

/// Dialect settings resolved from the provider definition and configuration.
#[derive(Debug, Clone)]
pub struct ResponsesDialect {
    /// Provider id stored with reasoning items; opaque reasoning is replayed
    /// only to the provider and model that produced it.
    pub provider: String,
}

fn input_text(text: &str) -> Value {
    json!({ "type": "input_text", "text": text })
}

fn input_image(image: &ItemImage) -> Value {
    json!({
        "type": "input_image",
        "image_url": format!("data:{};base64,{}", image.mime, image.data_b64),
        "detail": "auto",
    })
}

fn user_content(text: &str, images: &[ItemImage], keep: &[bool]) -> Value {
    if images.is_empty() {
        return json!([input_text(text)]);
    }
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(input_text(text));
    }
    for (image, keep) in images.iter().zip(keep) {
        if *keep {
            parts.push(input_image(image));
        } else {
            parts.push(input_text(&item_image_placeholder(image)));
        }
    }
    Value::Array(parts)
}

fn tool_result_output(output: &str, images: &[ItemImage], keep: &[bool]) -> Value {
    if images.is_empty() {
        if output.trim().is_empty() {
            return Value::String("(no tool output)".into());
        }
        return Value::String(output.to_string());
    }
    let mut parts = Vec::new();
    if !output.trim().is_empty() {
        parts.push(input_text(output));
    }
    for (image, keep) in images.iter().zip(keep) {
        if *keep {
            parts.push(input_image(image));
        } else {
            parts.push(input_text(&item_image_placeholder(image)));
        }
    }
    Value::Array(parts)
}

/// Build the request body for one Responses stream.
pub fn build_body(context: &Context, model: &str, dialect: &ResponsesDialect) -> Value {
    let keep_plan = image_keep_plan(context.items, context.image_input);
    let mut input: Vec<Value> = Vec::new();
    for (item_index, item) in context.items.iter().enumerate() {
        match item {
            Item::User { text, images, .. } => {
                input.push(json!({
                    "role": "user",
                    "content": user_content(text, images, &keep_plan[item_index]),
                }));
            }
            Item::Assistant { text, .. } => {
                if !text.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "id": format!("msg_turn_{item_index}"),
                        "status": "completed",
                        "content": [{
                            "type": "output_text",
                            "text": text,
                            "annotations": [],
                        }],
                    }));
                }
            }
            Item::ToolCall {
                call_id,
                tool_name,
                arguments,
            } => {
                input.push(json!({
                    "type": "function_call",
                    "call_id": call_id,
                    "name": tool_name,
                    "arguments": arguments,
                    "status": "completed",
                }));
            }
            Item::ToolResult {
                call_id,
                output,
                images,
                ..
            } => {
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": tool_result_output(output, images, &keep_plan[item_index]),
                }));
            }
            Item::Reasoning {
                json: Some(raw),
                provider,
                model: item_model,
                ..
            } => {
                if provider
                    .as_deref()
                    .is_some_and(|provider| provider != dialect.provider)
                {
                    continue;
                }
                if item_model
                    .as_deref()
                    .is_some_and(|item_model| item_model != model)
                {
                    continue;
                }
                if let Ok(value) = serde_json::from_str::<Value>(raw)
                    && value.get("type").and_then(Value::as_str) == Some("reasoning")
                {
                    input.push(value);
                }
            }
            Item::Reasoning { .. } | Item::Boundary | Item::Usage(_) => {}
        }
    }

    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("input".into(), Value::Array(input));
    body.insert("stream".into(), json!(true));
    body.insert("store".into(), json!(false));
    if let Some(system) = context.system_prompt
        && !system.is_empty()
    {
        body.insert("instructions".into(), json!(system));
    }
    if !context.tools.is_empty() {
        body.insert("tools".into(), json!(tool_definitions(context.tools)));
    }
    if let Some(effort) = context.effort
        && effort != "none"
    {
        body.insert(
            "reasoning".into(),
            json!({ "effort": effort, "summary": "auto" }),
        );
        body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }
    if !context.session_id.is_empty() {
        let cache_key: String = context.session_id.chars().take(64).collect();
        body.insert("prompt_cache_key".into(), json!(cache_key));
    }
    Value::Object(body)
}

fn tool_definitions(tools: &[ToolDef]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.schema(),
                "strict": false,
            })
        })
        .collect()
}

#[derive(Debug, Default)]
struct PendingTool {
    id: String,
    name: String,
    args: String,
    started: bool,
    ended: bool,
}

/// Reconcile a complete arguments string with what was already streamed.
fn reconcile_arguments(call: &mut PendingTool, full: &str) -> Option<String> {
    if call.args == full {
        return None;
    }
    if call.args.is_empty() {
        call.args = full.to_string();
        return (!full.is_empty()).then(|| full.to_string());
    }
    if let Some(suffix) = full.strip_prefix(call.args.as_str())
        && !suffix.is_empty()
    {
        call.args = full.to_string();
        return Some(suffix.to_string());
    }
    None
}

fn parse_usage(value: Option<&Value>) -> Option<StreamUsage> {
    let usage = value?;
    if usage.as_object().is_none_or(|object| object.is_empty()) {
        return None;
    }
    let parsed = StreamUsage {
        input_tokens: usage
            .get("input_tokens")
            .and_then(Value::as_i64)
            .or_else(|| usage.get("prompt_tokens").and_then(Value::as_i64)),
        output_tokens: usage
            .get("output_tokens")
            .and_then(Value::as_i64)
            .or_else(|| usage.get("completion_tokens").and_then(Value::as_i64)),
        cached_tokens: usage
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_i64)
            .or_else(|| usage.get("cached_tokens").and_then(Value::as_i64)),
        cache_write_tokens: usage
            .pointer("/input_tokens_details/cache_write_tokens")
            .and_then(Value::as_i64),
        ..Default::default()
    };
    Some(parsed)
}

fn response_error_message(response: &Value) -> String {
    if let Some(error) = response.get("error") {
        let code = error.get("code").and_then(Value::as_str);
        let message = error.get("message").and_then(Value::as_str);
        match (code, message) {
            (Some(code), Some(message)) => return format!("{code}: {message}"),
            (Some(code), None) => return code.to_string(),
            (None, Some(message)) => return message.to_string(),
            (None, None) => {}
        }
    }
    if let Some(reason) = response
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str)
    {
        return format!("Response incomplete: {reason}");
    }
    "OpenAI Responses request failed".into()
}

/// Incremental translator from Responses SSE events to stream events.
#[derive(Debug, Default)]
pub struct ResponsesTranslator {
    calls: HashMap<u64, PendingTool>,
    text_seen: HashSet<u64>,
    usage: Option<StreamUsage>,
    response: Option<StreamResponse>,
    done_emitted: bool,
}

impl ResponsesTranslator {
    fn capture_response(&mut self, response: &Value) {
        if let Some(id) = response.get("id").and_then(Value::as_str) {
            self.response.get_or_insert_with(StreamResponse::default).id = Some(id.to_string());
        }
        if let Some(model) = response.get("model").and_then(Value::as_str) {
            self.response
                .get_or_insert_with(StreamResponse::default)
                .model = Some(model.to_string());
        }
        if let Some(usage) = parse_usage(response.get("usage")) {
            self.usage = Some(usage);
        }
    }

    fn tool_identity(item: &Value) -> (String, String) {
        let id = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        (id, name)
    }

    fn output_item_added(&mut self, index: u64, item: &Value, events: &mut Vec<StreamEvent>) {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return;
        }
        let (id, name) = Self::tool_identity(item);
        if id.is_empty() || name.is_empty() {
            return;
        }
        let call = self.calls.entry(index).or_default();
        if !call.started {
            call.id = id.clone();
            call.name = name.clone();
            call.started = true;
            events.push(StreamEvent::ToolCallStart {
                id: id.clone(),
                name,
            });
        }
        if let Some(arguments) = item.get("arguments").and_then(Value::as_str)
            && !arguments.is_empty()
        {
            let delta = reconcile_arguments(call, arguments);
            if let Some(delta) = delta {
                events.push(StreamEvent::ToolCallDelta {
                    id: call.id.clone(),
                    args_delta: delta,
                });
            }
        }
    }

    fn output_item_done(&mut self, index: u64, item: &Value, events: &mut Vec<StreamEvent>) {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                events.push(StreamEvent::ReasoningItem {
                    json: item.to_string(),
                });
            }
            Some("message") => {
                if !self.text_seen.contains(&index) {
                    let text: String = item
                        .get("content")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|part| {
                            part.get("text")
                                .or_else(|| part.get("refusal"))
                                .and_then(Value::as_str)
                        })
                        .collect();
                    if !text.is_empty() {
                        self.text_seen.insert(index);
                        events.push(StreamEvent::TextDelta { text });
                    }
                }
            }
            Some("function_call") => {
                let (id, name) = Self::tool_identity(item);
                if !self.calls.contains_key(&index) && !id.is_empty() && !name.is_empty() {
                    let call = self.calls.entry(index).or_default();
                    call.id = id.clone();
                    call.name = name.clone();
                    call.started = true;
                    events.push(StreamEvent::ToolCallStart { id, name });
                }
                let Some(call) = self.calls.get_mut(&index) else {
                    return;
                };
                if let Some(arguments) = item.get("arguments").and_then(Value::as_str)
                    && let Some(delta) = reconcile_arguments(call, arguments)
                {
                    events.push(StreamEvent::ToolCallDelta {
                        id: call.id.clone(),
                        args_delta: delta,
                    });
                }
                if !call.ended {
                    call.ended = true;
                    events.push(StreamEvent::ToolCallEnd {
                        id: call.id.clone(),
                    });
                }
            }
            _ => {}
        }
    }

    fn finalize_open_calls(&mut self, events: &mut Vec<StreamEvent>) {
        let mut indices: Vec<u64> = self.calls.keys().copied().collect();
        indices.sort_unstable();
        for index in indices {
            if let Some(call) = self.calls.get_mut(&index)
                && call.started
                && !call.ended
            {
                call.ended = true;
                events.push(StreamEvent::ToolCallEnd {
                    id: call.id.clone(),
                });
            }
        }
    }

    fn terminal_response(
        &mut self,
        response: &Value,
        incomplete_event: bool,
        events: &mut Vec<StreamEvent>,
    ) -> bool {
        self.capture_response(response);
        self.finalize_open_calls(events);
        let status = response.get("status").and_then(Value::as_str);
        if status == Some("failed") {
            events.push(StreamEvent::Error {
                message: response_error_message(response),
                http_status: None,
                usage: self.usage,
                response: self.response.clone(),
            });
            self.done_emitted = true;
            return true;
        }
        let reason = response
            .pointer("/incomplete_details/reason")
            .and_then(Value::as_str);
        if incomplete_event || status == Some("incomplete") {
            if reason == Some("max_output_tokens") {
                events.push(StreamEvent::Done {
                    stop_reason: Some("length".into()),
                    usage: self.usage.unwrap_or_default(),
                    response: self.response.clone(),
                });
            } else {
                events.push(StreamEvent::Error {
                    message: response_error_message(response),
                    http_status: None,
                    usage: self.usage,
                    response: self.response.clone(),
                });
            }
            self.done_emitted = true;
            return true;
        }
        let had_calls = self.calls.values().any(|call| call.started);
        events.push(StreamEvent::Done {
            stop_reason: Some(if had_calls { "tool_calls" } else { "stop" }.into()),
            usage: self.usage.unwrap_or_default(),
            response: self.response.clone(),
        });
        self.done_emitted = true;
        true
    }

    /// Feed one parsed SSE event; returns its events and whether the stream
    /// reached a terminal event.
    pub fn feed(&mut self, event: &Value) -> (Vec<StreamEvent>, bool) {
        let mut events = Vec::new();
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "response.created" => {
                if let Some(response) = event.get("response") {
                    self.capture_response(response);
                }
            }
            "response.output_item.added" => {
                let index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(item) = event.get("item") {
                    self.output_item_added(index, item, &mut events);
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                    events.push(StreamEvent::ReasoningDelta {
                        text: Some(delta.to_string()),
                        field: Some(if kind.contains("summary") {
                            "summary"
                        } else {
                            "reasoning_text"
                        }),
                    });
                }
            }
            "response.reasoning_summary_part.done" => {
                events.push(StreamEvent::ReasoningDelta {
                    text: Some("\n\n".into()),
                    field: Some("summary"),
                });
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                let index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.text_seen.insert(index);
                if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                    events.push(StreamEvent::TextDelta {
                        text: delta.to_string(),
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                let index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(delta) = event.get("delta").and_then(Value::as_str)
                    && let Some(call) = self.calls.get_mut(&index)
                {
                    call.args.push_str(delta);
                    events.push(StreamEvent::ToolCallDelta {
                        id: call.id.clone(),
                        args_delta: delta.to_string(),
                    });
                }
            }
            "response.function_call_arguments.done" => {
                let index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(full) = event.get("arguments").and_then(Value::as_str)
                    && let Some(call) = self.calls.get_mut(&index)
                    && let Some(delta) = reconcile_arguments(call, full)
                {
                    events.push(StreamEvent::ToolCallDelta {
                        id: call.id.clone(),
                        args_delta: delta,
                    });
                }
            }
            "response.output_item.done" => {
                let index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(item) = event.get("item") {
                    self.output_item_done(index, item, &mut events);
                }
            }
            "response.completed" | "response.incomplete" => {
                let response = event.get("response").cloned().unwrap_or_default();
                let finished =
                    self.terminal_response(&response, kind == "response.incomplete", &mut events);
                return (events, finished);
            }
            "response.done" => {
                let response = event.get("response").cloned().unwrap_or_default();
                let status = response.get("status").and_then(Value::as_str);
                if status == Some("failed") || status == Some("incomplete") {
                    let finished = self.terminal_response(
                        &response,
                        status == Some("incomplete"),
                        &mut events,
                    );
                    return (events, finished);
                }
                let finished = self.terminal_response(&response, false, &mut events);
                return (events, finished);
            }
            "response.failed" => {
                let response = event.get("response").cloned().unwrap_or_default();
                self.capture_response(&response);
                self.finalize_open_calls(&mut events);
                events.push(StreamEvent::Error {
                    message: response_error_message(&response),
                    http_status: None,
                    usage: self.usage,
                    response: self.response.clone(),
                });
                self.done_emitted = true;
                return (events, true);
            }
            "error" => {
                let code = event.get("code").and_then(Value::as_str);
                let message = event
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| event.pointer("/error/message").and_then(Value::as_str))
                    .unwrap_or("provider error");
                let message = match code {
                    Some(code) => format!("Error Code {code}: {message}"),
                    None => message.to_string(),
                };
                events.push(StreamEvent::Error {
                    message,
                    http_status: None,
                    usage: self.usage,
                    response: self.response.clone(),
                });
                self.done_emitted = true;
                return (events, true);
            }
            _ => {}
        }
        (events, false)
    }

    /// The stream ended; report an error if no terminal event arrived.
    pub fn finish(&mut self) -> Vec<StreamEvent> {
        if self.done_emitted {
            return Vec::new();
        }
        self.done_emitted = true;
        vec![StreamEvent::Error {
            message: "OpenAI Responses stream ended before a terminal response event".into(),
            http_status: None,
            usage: self.usage,
            response: self.response.clone(),
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::ItemOrigin;
    use crate::provider::ToolDef;

    fn context<'a>(items: &'a [Item], tools: &'a [ToolDef]) -> Context<'a> {
        Context {
            system_prompt: Some("sys"),
            items,
            tools,
            effort: None,
            image_input: false,
            session_id: "session-123",
        }
    }

    fn dialect() -> ResponsesDialect {
        ResponsesDialect {
            provider: "openai".into(),
        }
    }

    #[test]
    fn builds_input_for_user_assistant_tools_and_reasoning() {
        let items = vec![
            Item::user("hello"),
            Item::Reasoning {
                json: Some(
                    json!({
                        "type": "reasoning",
                        "id": "rs_1",
                        "summary": [],
                        "encrypted_content": "secret"
                    })
                    .to_string(),
                ),
                text: None,
                field: None,
                provider: Some("openai".into()),
                model: Some("gpt-5".into()),
            },
            Item::Reasoning {
                json: Some(
                    json!({"type": "reasoning", "id": "rs_other", "encrypted_content": "x"})
                        .to_string(),
                ),
                text: None,
                field: None,
                provider: Some("anthropic".into()),
                model: Some("claude".into()),
            },
            Item::Reasoning {
                json: None,
                text: Some("visible only".into()),
                field: Some("summary".into()),
                provider: None,
                model: None,
            },
            Item::assistant("working"),
            Item::ToolCall {
                call_id: "call_1".into(),
                tool_name: "bash".into(),
                arguments: "{\"command\":\"ls\"}".into(),
            },
            Item::tool_result("call_1", "out"),
        ];
        let tool = ToolDef {
            name: "bash",
            description: "Run a command",
            params: &[],
        };
        let tools = [tool];
        let body = build_body(&context(&items, &tools), "gpt-5", &dialect());
        assert_eq!(body["instructions"], "sys");
        assert_eq!(body["store"], false);
        assert_eq!(body["prompt_cache_key"], "session-123");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        // Only the same-provider, same-model opaque reasoning item replays.
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[1]["id"], "rs_1");
        assert_eq!(input[2]["type"], "message");
        assert_eq!(input[2]["role"], "assistant");
        assert_eq!(input[2]["content"][0]["type"], "output_text");
        assert_eq!(input[3]["type"], "function_call");
        assert_eq!(input[3]["call_id"], "call_1");
        assert_eq!(input[3]["status"], "completed");
        assert_eq!(input[4]["type"], "function_call_output");
        assert_eq!(input[4]["output"], "out");
        assert_eq!(body["tools"][0]["name"], "bash");
        assert_eq!(body["tools"][0]["strict"], false);
    }

    #[test]
    fn includes_effort_images_and_empty_tool_output_placeholder() {
        let image = ItemImage {
            mime: "image/png".into(),
            data_b64: "abc".into(),
            width: 1,
            height: 1,
        };
        let items = vec![
            Item::User {
                text: "look".into(),
                images: vec![image],
                origin: ItemOrigin::None,
            },
            Item::tool_result("call_1", ""),
            Item::ToolResult {
                call_id: "call_2".into(),
                output: "pic".into(),
                hidden_tail: 0,
                images: vec![ItemImage {
                    mime: "image/jpeg".into(),
                    data_b64: "def".into(),
                    width: 1,
                    height: 1,
                }],
                origin: ItemOrigin::None,
            },
        ];
        let mut ctx = context(&items, &[]);
        ctx.image_input = true;
        ctx.effort = Some("high");
        let body = build_body(&ctx, "gpt-5", &dialect());
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["content"][1]["type"], "input_image");
        assert_eq!(input[1]["output"], "(no tool output)");
        assert_eq!(input[2]["output"][1]["type"], "input_image");
    }

    #[test]
    fn translator_streams_reasoning_text_and_tool_calls() {
        let mut translator = ResponsesTranslator::default();
        let (events, finished) = translator.feed(&json!({
            "type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5"}
        }));
        assert!(!finished);
        assert!(events.is_empty());

        let (events, _) = translator.feed(&json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1"}
        }));
        assert!(events.is_empty());
        let (events, _) = translator.feed(&json!({
            "type": "response.reasoning_summary_text.delta",
            "output_index": 0,
            "delta": "thinking"
        }));
        assert!(
            matches!(&events[0], StreamEvent::ReasoningDelta { text: Some(t), .. } if t == "thinking")
        );
        let (events, _) = translator.feed(&json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "enc"}
        }));
        assert!(
            matches!(&events[0], StreamEvent::ReasoningItem { json } if json.contains("encrypted_content"))
        );

        let (events, _) = translator.feed(&json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "bash", "arguments": ""}
        }));
        assert!(
            matches!(&events[0], StreamEvent::ToolCallStart { id, name } if id == "call_1" && name == "bash")
        );
        let (events, _) = translator.feed(&json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 1,
            "delta": "{\"command\":"
        }));
        assert!(
            matches!(&events[0], StreamEvent::ToolCallDelta { id, args_delta } if id == "call_1" && args_delta == "{\"command\":")
        );
        let (events, _) = translator.feed(&json!({
            "type": "response.function_call_arguments.done",
            "output_index": 1,
            "arguments": "{\"command\":\"ls\"}"
        }));
        assert!(
            matches!(&events[0], StreamEvent::ToolCallDelta { args_delta, .. } if args_delta == "\"ls\"}")
        );
        let (events, _) = translator.feed(&json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "bash", "arguments": "{\"command\":\"ls\"}"}
        }));
        assert!(matches!(&events[0], StreamEvent::ToolCallEnd { id } if id == "call_1"));

        let (events, finished) = translator.feed(&json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "model": "gpt-5",
                "status": "completed",
                "usage": {
                    "input_tokens": 20,
                    "output_tokens": 7,
                    "input_tokens_details": {"cached_tokens": 5}
                }
            }
        }));
        assert!(finished);
        let done = events.iter().find_map(|event| match event {
            StreamEvent::Done {
                stop_reason,
                usage,
                response,
            } => Some((stop_reason.clone(), *usage, response.clone())),
            _ => None,
        });
        let (stop_reason, usage, response) = done.unwrap();
        assert_eq!(stop_reason.as_deref(), Some("tool_calls"));
        assert_eq!(usage.input_tokens, Some(20));
        assert_eq!(usage.output_tokens, Some(7));
        assert_eq!(usage.cached_tokens, Some(5));
        assert_eq!(response.unwrap().id.as_deref(), Some("resp_1"));
    }

    #[test]
    fn translator_errors_and_incomplete_responses() {
        let mut translator = ResponsesTranslator::default();
        let (events, finished) = translator.feed(&json!({
            "type": "response.failed",
            "response": {"status": "failed", "error": {"code": "bad", "message": "nope"}}
        }));
        assert!(finished);
        assert!(matches!(&events[0], StreamEvent::Error { message, .. } if message == "bad: nope"));

        let mut translator = ResponsesTranslator::default();
        let (events, finished) = translator.feed(&json!({
            "type": "response.incomplete",
            "response": {"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}}
        }));
        assert!(finished);
        assert!(
            matches!(&events[0], StreamEvent::Done { stop_reason: Some(r), .. } if r == "length")
        );

        let mut translator = ResponsesTranslator::default();
        let (events, finished) = translator.feed(&json!({
            "type": "response.incomplete",
            "response": {"status": "incomplete", "incomplete_details": {"reason": "content_filter"}}
        }));
        assert!(finished);
        assert!(
            matches!(&events[0], StreamEvent::Error { message, .. } if message.contains("content_filter"))
        );

        let mut translator = ResponsesTranslator::default();
        let events = translator.finish();
        assert!(
            matches!(&events[0], StreamEvent::Error { message, .. } if message.contains("terminal"))
        );
    }

    #[test]
    fn translator_recovers_text_without_delta_events() {
        let mut translator = ResponsesTranslator::default();
        let (events, _) = translator.feed(&json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "message",
                "content": [{"type": "output_text", "text": "whole answer"}]
            }
        }));
        assert!(matches!(&events[0], StreamEvent::TextDelta { text } if text == "whole answer"));
    }
}
