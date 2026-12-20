//! The agent turn loop: stream a response, execute its tool calls, repeat
//! until the model answers without calls or a limit stops it.

use std::time::Instant;

use crate::config::Config;
use crate::item::{Item, ItemOrigin, items_estimate_tokens};
use crate::provider::{AbortSignal, Provider, StreamEvent, StreamObserver};
use crate::tools::{ToolIo, ToolRegistry, ToolSink};

use super::AgentSession;
use super::compact;
use super::turn::{PendingCall, SealedTurn, TurnAssembly};

/// Why a turn stopped.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnOutcome {
    /// The model answered without tool calls.
    Done,
    /// The provider reported a fatal error.
    Error(String),
    /// The user interrupted the turn.
    Interrupted,
    /// The tool round-trip limit stopped the turn; an empty submit continues.
    MaxTurns,
}

/// Frontend hooks rendered during a turn.
pub trait TurnHooks {
    /// Observe a raw stream event (text deltas, reasoning, retries, errors).
    /// Return false to abort the stream.
    fn on_event(&mut self, _event: &StreamEvent) -> bool {
        true
    }
    /// A tool started: display its call line. Return false to abort.
    fn on_tool_start(&mut self, _call: &PendingCallView) -> bool {
        true
    }
    /// Live output bytes from the running tool.
    fn on_tool_output(&mut self, _bytes: &[u8]) {}
    /// Display-only note for the tool call (e.g. a diff preview).
    fn on_tool_note(&mut self, _text: &str) {}
    /// A tool finished; `output` is its user-facing result. Any model-only
    /// trailing annotation has already been omitted.
    fn on_tool_end(&mut self, _call: &PendingCallView, _output: &str) {}
    /// Pump UI events while the turn waits. Return false to interrupt.
    fn tick(&mut self) -> bool {
        true
    }
    /// Automatic compaction started (true) or finished successfully (false).
    fn on_compaction(&mut self, _started: bool) {}
}

/// Read-only view of a pending tool call for display.
pub struct PendingCallView {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// One complete user turn: streaming, tool execution, and multi-round-trip
/// continuation, with usage and timing recorded into the session.
///
/// The caller appends the user prompt (or nothing for an empty-send
/// continuation) and passes the session; on return the conversation holds
/// everything the turn produced.
pub fn run_user_turn(
    session: &mut AgentSession,
    provider: &dyn Provider,
    tools: &ToolRegistry,
    config: &Config,
    hooks: &mut dyn TurnHooks,
    signal: &AbortSignal,
) -> TurnOutcome {
    let started = Instant::now();
    let Some(model) = session.model.clone() else {
        return TurnOutcome::Error("no model selected".into());
    };

    let outcome = round_trip_loop(session, provider, tools, config, hooks, signal, &model);

    // Record the wall time of the completed user turn.
    session.add_worked(started.elapsed().as_millis() as i64);
    outcome
}

fn round_trip_loop(
    session: &mut AgentSession,
    provider: &dyn Provider,
    tools: &ToolRegistry,
    config: &Config,
    hooks: &mut dyn TurnHooks,
    signal: &AbortSignal,
    model: &str,
) -> TurnOutcome {
    let max_turns = config.int_or("max_turns", 0).max(0);
    let mut round: i64 = 0;
    loop {
        // Compact automatically before a request that would overflow the
        // context window, so the model keeps answering instead of failing.
        if config.bool_or("compact.auto", true)
            && round == 0
            && let Err(error) = maybe_autocompact(session, provider, config, hooks, signal)
        {
            return TurnOutcome::Error(error);
        }

        session.add_boundary();
        round += 1;
        let mut assembly = TurnAssembly::new();
        let stream_started = Instant::now();
        let image_input = provider
            .model_info(model)
            .map(|info| info.image_input.permits())
            .unwrap_or(true);

        let result = {
            let mut sink = TurnSink {
                hooks,
                assembly: &mut assembly,
                provider: session.provider_id.as_str(),
                model,
                signal,
            };
            provider.stream(&session.context(provider), model, &mut sink)
        };
        match result {
            Err(crate::CoreError::Aborted) => {
                return finish_failed_round(
                    session,
                    &mut assembly,
                    stream_started.elapsed().as_millis() as i64,
                    TurnOutcome::Interrupted,
                );
            }
            Err(error) => {
                return finish_failed_round(
                    session,
                    &mut assembly,
                    stream_started.elapsed().as_millis() as i64,
                    TurnOutcome::Error(error.to_string()),
                );
            }
            Ok(()) => {}
        }

        if let Some(message) = assembly.error_message.clone() {
            // A provider error keeps only assistant text: a call that never
            // ran would need a fabricated result, and with both dropped a
            // retry re-issues the same request.
            return finish_failed_round(
                session,
                &mut assembly,
                stream_started.elapsed().as_millis() as i64,
                TurnOutcome::Error(message),
            );
        }

        // Completed stream: seal reasoning, text, and calls.
        let SealedTurn {
            items,
            calls,
            usage,
            response,
            ..
        } = assembly.seal();
        session.absorb(items);
        if let Some(usage) = usage.as_ref() {
            session.add_turn_usage(
                usage,
                stream_started.elapsed().as_millis() as i64,
                response.as_ref(),
                ItemOrigin::None,
            );
        }
        if calls.is_empty() {
            return TurnOutcome::Done;
        }
        execute_calls(session, tools, hooks, signal, calls, image_input);
        if signal.is_aborted() {
            session.mark_interrupt();
            return TurnOutcome::Interrupted;
        }

        if max_turns > 0 && round >= max_turns {
            return TurnOutcome::MaxTurns;
        }
    }
}

/// Repair and record a round that ended in an error or abort.
fn finish_failed_round(
    session: &mut AgentSession,
    assembly: &mut TurnAssembly,
    elapsed_ms: i64,
    outcome: TurnOutcome,
) -> TurnOutcome {
    assembly.abort_repair();
    let sealed = assembly.seal();
    session.absorb(sealed.items);
    if let Some(usage) = sealed.usage.as_ref() {
        session.add_turn_usage(
            usage,
            elapsed_ms,
            sealed.response.as_ref(),
            ItemOrigin::None,
        );
    }
    session.mark_interrupt();
    outcome
}

fn execute_calls(
    session: &mut AgentSession,
    tools: &ToolRegistry,
    hooks: &mut dyn TurnHooks,
    signal: &AbortSignal,
    calls: Vec<PendingCall>,
    image_input: bool,
) {
    let mut calls = calls.into_iter();
    while let Some(call) = calls.next() {
        let view = PendingCallView {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        };
        if !hooks.on_tool_start(&view) || signal.is_aborted() {
            skip_remaining(session, std::iter::once(call).chain(calls));
            return;
        }
        if session.raw_mode {
            hooks.on_tool_end(&view, super::REFUSED_RESULT);
            session.items.push(Item::ToolResult {
                call_id: call.id,
                output: super::REFUSED_RESULT.to_string(),
                hidden_tail: 0,
                images: Vec::new(),
                origin: ItemOrigin::Refused,
            });
            continue;
        }
        let mut io = ToolIo {
            sink: Some(&mut HooksToolSink { hooks, signal }),
            image_input,
            images: Vec::new(),
            hidden_tail: 0,
            interrupted: false,
        };
        let output = tools.dispatch(&call.name, &call.arguments, &mut io);
        let images = std::mem::take(&mut io.images);
        let hidden_tail = io.hidden_tail;
        let interrupted = io.interrupted;
        drop(io);
        let call_id = call.id.clone();
        hooks.on_tool_end(&view, display_output(&output, hidden_tail));
        session.items.push(Item::ToolResult {
            call_id,
            output,
            hidden_tail,
            images,
            origin: if interrupted {
                ItemOrigin::Interrupted
            } else {
                ItemOrigin::None
            },
        });
        if interrupted || signal.is_aborted() {
            skip_remaining(session, calls);
            return;
        }
    }
}

/// Append skipped tool results for calls that never ran, so every ToolCall
/// stays matched and providers accept the next request.
fn skip_remaining(session: &mut AgentSession, calls: impl Iterator<Item = PendingCall>) {
    for call in calls {
        session.items.push(Item::ToolResult {
            call_id: call.id,
            output: super::INTERRUPT_MARKER.to_string(),
            hidden_tail: 0,
            images: Vec::new(),
            origin: ItemOrigin::Skipped,
        });
    }
}

/// The tool result minus a trailing model-only annotation, when that
/// annotation lands on a character boundary.
fn display_output(output: &str, hidden_tail: usize) -> &str {
    if hidden_tail == 0 || hidden_tail > output.len() {
        return output;
    }
    let end = output.len() - hidden_tail;
    if output.is_char_boundary(end) {
        &output[..end]
    } else {
        output
    }
}

/// Feeds stream events into both the assembly and the frontend hooks.
struct TurnSink<'a> {
    hooks: &'a mut dyn TurnHooks,
    assembly: &'a mut TurnAssembly,
    provider: &'a str,
    model: &'a str,
    signal: &'a AbortSignal,
}

impl<'a> StreamObserver for TurnSink<'a> {
    fn on_event(&mut self, event: StreamEvent) -> bool {
        self.assembly.consume(&event, self.provider, self.model);
        if self.signal.is_aborted() {
            return false;
        }
        self.hooks.on_event(&event)
    }

    fn tick(&mut self) -> bool {
        !self.signal.is_aborted() && self.hooks.tick()
    }
}

/// Adapts [`TurnHooks`] to the tool sink interface.
struct HooksToolSink<'a> {
    hooks: &'a mut dyn TurnHooks,
    signal: &'a AbortSignal,
}

impl<'a> ToolSink for HooksToolSink<'a> {
    fn display(&mut self, bytes: &[u8]) {
        self.hooks.on_tool_output(bytes);
    }

    fn note(&mut self, text: &str) {
        self.hooks.on_tool_note(text);
    }

    fn tick(&mut self) -> bool {
        !self.signal.is_aborted() && self.hooks.tick()
    }
}

/// Compact before sending when the recorded context crossed the configured
/// fraction of the model's window. Unknown windows never compact.
fn maybe_autocompact(
    session: &mut AgentSession,
    provider: &dyn Provider,
    config: &Config,
    hooks: &mut dyn TurnHooks,
    signal: &AbortSignal,
) -> Result<(), String> {
    let Some(model) = session.model.clone() else {
        return Ok(());
    };
    let threshold = config.int_or("compact.threshold", 85).clamp(1, 100);
    let configured_window = config.tokens_or("context_limit", 0);
    let provider_window = provider
        .model_info(&model)
        .map(|info| info.context_window)
        .unwrap_or(0);
    let context_window = if configured_window > 0 {
        configured_window
    } else {
        provider_window
    };
    if context_window <= 0 {
        return Ok(());
    }
    let last_input = session
        .last_context_tokens()
        .unwrap_or_else(|| items_estimate_tokens(session.context_items()) as i64);
    if last_input * 100 < context_window * threshold {
        return Ok(());
    }
    hooks.on_compaction(true);
    let result = compact::run(session, provider, config, hooks, signal, None);
    hooks.on_compaction(false);
    result.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolEnv;

    fn session() -> AgentSession {
        AgentSession {
            provider_id: "test".into(),
            provider_label: "Test".into(),
            model: Some("test-model".into()),
            model_label: None,
            effort: None,
            system_prompt: String::new(),
            raw_mode: false,
            tools: Vec::new(),
            items: Vec::new(),
            retired: Vec::new(),
            worked_ms: 0,
            last_user_turn_ms: -1,
            session_id: "s".into(),
        }
    }

    fn registry() -> ToolRegistry {
        let cwd = std::env::temp_dir().join(format!("turnip-test-loop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        ToolRegistry::new(ToolEnv {
            cwd,
            config: Config::default(),
        })
    }

    fn call(id: &str, command: &str) -> PendingCall {
        PendingCall {
            id: id.to_string(),
            name: "bash".to_string(),
            arguments: serde_json::json!({"command": command}).to_string(),
        }
    }

    struct Hooks {
        deny_first: bool,
        deny_second: bool,
        interrupt_tick: bool,
        seen: usize,
    }

    impl TurnHooks for Hooks {
        fn on_tool_start(&mut self, _call: &PendingCallView) -> bool {
            self.seen += 1;
            !(self.deny_first && self.seen == 1) && !(self.deny_second && self.seen == 2)
        }

        fn tick(&mut self) -> bool {
            !self.interrupt_tick
        }
    }

    fn results(session: &AgentSession) -> Vec<(String, ItemOrigin)> {
        session
            .items
            .iter()
            .filter_map(|item| match item {
                Item::ToolResult {
                    call_id, origin, ..
                } => Some((call_id.clone(), *origin)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn interrupt_before_execution_skips_every_call() {
        let mut session = session();
        let tools = registry();
        let mut hooks = Hooks {
            deny_first: true,
            deny_second: false,
            interrupt_tick: false,
            seen: 0,
        };
        execute_calls(
            &mut session,
            &tools,
            &mut hooks,
            &AbortSignal::new(),
            vec![
                call("c1", "echo one"),
                call("c2", "echo two"),
                call("c3", "echo three"),
            ],
            false,
        );
        assert_eq!(
            results(&session),
            vec![
                ("c1".into(), ItemOrigin::Skipped),
                ("c2".into(), ItemOrigin::Skipped),
                ("c3".into(), ItemOrigin::Skipped),
            ]
        );
    }

    #[test]
    fn interrupt_between_calls_skips_remaining_calls() {
        let mut session = session();
        let tools = registry();
        let mut hooks = Hooks {
            deny_first: false,
            deny_second: true,
            interrupt_tick: false,
            seen: 0,
        };
        execute_calls(
            &mut session,
            &tools,
            &mut hooks,
            &AbortSignal::new(),
            vec![
                call("c1", "echo one"),
                call("c2", "echo two"),
                call("c3", "echo three"),
            ],
            false,
        );
        let results = results(&session);
        assert_eq!(
            results,
            vec![
                ("c1".into(), ItemOrigin::None),
                ("c2".into(), ItemOrigin::Skipped),
                ("c3".into(), ItemOrigin::Skipped),
            ]
        );
    }

    #[test]
    fn context_limit_override_can_lower_the_window() {
        use crate::model::ModelInfo;
        use crate::provider::{Context, Provider, StreamEvent, StreamObserver};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct StubProvider {
            window: i64,
            calls: Arc<AtomicUsize>,
        }

        impl Provider for StubProvider {
            fn id(&self) -> &str {
                "stub"
            }
            fn display_name(&self) -> &str {
                "Stub"
            }
            fn default_model(&self) -> Option<String> {
                Some("m".into())
            }
            fn model_label(&self, model: &str) -> String {
                model.to_string()
            }
            fn default_effort(&self) -> Option<String> {
                None
            }
            fn list_efforts(&self, _model: &str) -> Vec<String> {
                Vec::new()
            }
            fn model_info(&self, _model: &str) -> Option<ModelInfo> {
                Some(ModelInfo {
                    id: "m".into(),
                    context_window: self.window,
                    ..Default::default()
                })
            }
            fn is_local(&self) -> bool {
                false
            }
            fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
                Ok(Vec::new())
            }
            fn stream(
                &self,
                _context: &Context,
                _model: &str,
                observer: &mut dyn StreamObserver,
            ) -> crate::Result<()> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if !observer.on_event(StreamEvent::TextDelta {
                    text: "summary".into(),
                }) {
                    return Err(crate::CoreError::Aborted);
                }
                if !observer.on_event(StreamEvent::Done {
                    stop_reason: Some("stop".into()),
                    usage: crate::item::StreamUsage::default(),
                    response: None,
                }) {
                    return Err(crate::CoreError::Aborted);
                }
                Ok(())
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let provider = StubProvider {
            window: 100_000,
            calls: Arc::clone(&calls),
        };
        let mut config = Config::default();
        config.set_run("context_limit", Some("100"));
        config.set_run("compact.keep_recent", Some("0"));
        let mut session = session();
        session.model = Some("m".into());
        session.items.push(Item::user("x".repeat(400)));
        session.items.push(Item::assistant("y".repeat(400)));
        let mut hooks = Hooks {
            deny_first: false,
            deny_second: false,
            interrupt_tick: false,
            seen: 0,
        };
        maybe_autocompact(
            &mut session,
            &provider,
            &config,
            &mut hooks,
            &AbortSignal::new(),
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            session.items.last(),
            Some(Item::Assistant { .. })
                | Some(Item::User {
                    origin: ItemOrigin::CompactSeed,
                    ..
                })
        ));
    }

    #[test]
    fn interrupted_tool_skips_remaining_calls() {
        let mut session = session();
        let tools = registry();
        let mut hooks = Hooks {
            deny_first: false,
            deny_second: false,
            interrupt_tick: true,
            seen: 0,
        };
        execute_calls(
            &mut session,
            &tools,
            &mut hooks,
            &AbortSignal::new(),
            vec![call("c1", "sleep 5"), call("c2", "echo two")],
            false,
        );
        assert_eq!(
            results(&session),
            vec![
                ("c1".into(), ItemOrigin::Interrupted),
                ("c2".into(), ItemOrigin::Skipped),
            ]
        );
    }
}
