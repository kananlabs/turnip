//! Turn assembly: fold provider stream events into conversation items.
//!
//! A response is assembled from an open text buffer, an open reasoning
//! buffer, and tool calls accumulating argument fragments; sealing order is
//! reasoning first, then assistant text, then tool calls, matching how the
//! model produced them.

use crate::item::{Item, ItemOrigin, StreamResponse, StreamUsage};
use crate::provider::StreamEvent;

/// A tool call whose arguments may still be streaming.
#[derive(Debug, Clone)]
pub struct PendingCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Default)]
pub struct TurnAssembly {
    /// Open assistant text buffer.
    pub text: String,
    /// Open reasoning buffer and the wire member it arrived in.
    reasoning_text: Option<String>,
    reasoning_field: Option<&'static str>,
    /// Sealed reasoning items (opaque signed blocks).
    sealed_reasoning: Vec<Item>,
    pub calls: Vec<PendingCall>,
    /// Items completed out of the open buffers, in arrival order.
    pub sealed: Vec<Item>,
    pub error_message: Option<String>,
    /// Usage recorded for the final attempt, or the failure's.
    pub usage: Option<StreamUsage>,
    /// Identity of the response behind the final attempt.
    pub response: Option<StreamResponse>,
}

/// The items, pending calls, and outcome metadata a stream produced.
#[derive(Debug, Default)]
pub struct SealedTurn {
    pub items: Vec<Item>,
    pub calls: Vec<PendingCall>,
    pub usage: Option<StreamUsage>,
    pub response: Option<StreamResponse>,
    pub error: Option<String>,
}

impl TurnAssembly {
    pub fn new() -> TurnAssembly {
        TurnAssembly::default()
    }

    /// Consume one stream event. `provider`/`model` bind reasoning provenance.
    pub fn consume(&mut self, event: &StreamEvent, provider: &str, model: &str) {
        match event {
            StreamEvent::TextDelta { text } => self.text.push_str(text),
            StreamEvent::ToolCallStart { id, name } => {
                self.flush_text();
                self.calls.push(PendingCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: String::new(),
                });
            }
            StreamEvent::ToolCallDelta { id, args_delta } => {
                // Route by id when present (Anthropic always sends it; some
                // Chat servers omit it on continuation deltas).
                let call = if !id.is_empty() {
                    self.calls.iter_mut().rev().find(|c| c.id == *id)
                } else {
                    self.calls.last_mut()
                };
                if let Some(call) = call {
                    call.arguments.push_str(args_delta);
                }
            }
            StreamEvent::ToolCallEnd { .. } => {}
            StreamEvent::ReasoningItem { json } => {
                self.sealed_reasoning.push(Item::Reasoning {
                    json: Some(json.clone()),
                    text: None,
                    field: None,
                    provider: Some(provider.to_string()),
                    model: Some(model.to_string()),
                });
            }
            StreamEvent::ReasoningDelta { text, field } => {
                self.reasoning_text
                    .get_or_insert_with(String::new)
                    .extend(text.iter().cloned());
                if self.reasoning_field.is_none() {
                    self.reasoning_field = *field;
                }
            }
            StreamEvent::Retry { .. } | StreamEvent::Progress { .. } => {}
            StreamEvent::Done {
                usage, response, ..
            } => {
                self.usage
                    .get_or_insert_with(StreamUsage::empty)
                    .absorb(usage);
                if response.is_some() {
                    self.response = response.clone();
                }
            }
            StreamEvent::Error {
                usage,
                message,
                response,
                ..
            } => {
                if self.error_message.is_none() {
                    self.error_message = Some(message.clone());
                }
                if let Some(usage) = usage {
                    self.usage
                        .get_or_insert_with(StreamUsage::empty)
                        .absorb(usage);
                }
                if response.is_some() {
                    self.response = response.clone();
                }
            }
        }
    }

    /// Seal the assembly into a turn result after a completed stream.
    pub fn seal(&mut self) -> SealedTurn {
        let mut items = std::mem::take(&mut self.sealed_reasoning);
        let reasoning = self.reasoning_text.take().filter(|t| !t.is_empty());
        if let Some(reasoning) = reasoning {
            items.push(Item::Reasoning {
                json: None,
                text: Some(reasoning),
                field: self.reasoning_field.take().map(String::from),
                provider: None,
                model: None,
            });
        }
        self.flush_text();
        items.append(&mut self.sealed);
        let calls = std::mem::take(&mut self.calls);
        for call in &calls {
            items.push(Item::ToolCall {
                call_id: call.id.clone(),
                tool_name: call.name.clone(),
                arguments: call.arguments.clone(),
            });
        }
        SealedTurn {
            items,
            calls,
            usage: self.usage.take(),
            response: self.response.take(),
            error: self.error_message.take(),
        }
    }
    fn flush_text(&mut self) {
        if !self.text.is_empty() {
            let text = std::mem::take(&mut self.text);
            self.sealed.push(Item::Assistant {
                text,
                origin: ItemOrigin::None,
            });
        }
    }

    /// Repair an aborted turn. Truncated reasoning re-sent as finished state
    /// derails models, so no repair replays it; an open (partial) tool call
    /// is dropped alongside, since a retry re-issues the same request.
    pub fn abort_repair(&mut self) {
        self.reasoning_text = None;
        self.reasoning_field = None;
        self.sealed_reasoning.clear();
        self.calls.clear();
        self.flush_text();
        for item in &mut self.sealed {
            if let Item::Assistant { origin, .. } = item {
                *origin = ItemOrigin::Interrupted;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembles_text_reasoning_and_calls() {
        let mut assembly = TurnAssembly::new();
        assembly.consume(
            &StreamEvent::ReasoningDelta {
                text: Some("hm".into()),
                field: Some("thinking"),
            },
            "p",
            "m",
        );
        assembly.consume(
            &StreamEvent::TextDelta {
                text: "Hello ".into(),
            },
            "p",
            "m",
        );
        assembly.consume(
            &StreamEvent::TextDelta {
                text: "world".into(),
            },
            "p",
            "m",
        );
        assembly.consume(
            &StreamEvent::ToolCallStart {
                id: "c1".into(),
                name: "bash".into(),
            },
            "p",
            "m",
        );
        assembly.consume(
            &StreamEvent::ToolCallDelta {
                id: "c1".into(),
                args_delta: "{\"comma".into(),
            },
            "p",
            "m",
        );
        assembly.consume(
            &StreamEvent::ToolCallDelta {
                id: "c1".into(),
                args_delta: "nd\": \"ls\"}".into(),
            },
            "p",
            "m",
        );
        let sealed = assembly.seal();
        let items = sealed.items;
        assert_eq!(items.len(), 3);
        assert_eq!(sealed.calls.len(), 1);
        assert!(
            matches!(&items[0], Item::Reasoning { text: Some(t), field: Some(f), .. } if t == "hm" && f == "thinking")
        );
        assert!(matches!(&items[1], Item::Assistant { text, .. } if text == "Hello world"));
        assert!(
            matches!(&items[2], Item::ToolCall { call_id, tool_name, arguments }
            if call_id == "c1" && tool_name == "bash" && arguments == "{\"command\": \"ls\"}")
        );
    }

    #[test]
    fn abort_repair_keeps_text_drops_rest() {
        let mut assembly = TurnAssembly::new();
        assembly.consume(
            &StreamEvent::TextDelta {
                text: "partial".into(),
            },
            "p",
            "m",
        );
        assembly.consume(
            &StreamEvent::ToolCallStart {
                id: "c1".into(),
                name: "bash".into(),
            },
            "p",
            "m",
        );
        assembly.abort_repair();
        let sealed = assembly.seal();
        assert_eq!(sealed.items.len(), 1);
        assert!(sealed.calls.is_empty());
        assert!(matches!(
            &sealed.items[0],
            Item::Assistant {
                origin: ItemOrigin::Interrupted,
                ..
            }
        ));
    }
}
