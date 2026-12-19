//! Conversation compaction: replace the history with a summarization seed
//! so long conversations keep fitting the context window.

use crate::config::Config;
use crate::item::{
    item_estimate_tokens, Item, ItemOrigin, StreamUsage, TurnUsage,
};
use crate::provider::{AbortSignal, Context, Provider, StreamEvent, StreamObserver};

use super::r#loop::TurnHooks;
use super::AgentSession;

const SUMMARY_INSTRUCTIONS: &str = "You are summarizing a conversation between a user and a \
coding assistant so it can continue with a fresh context. Write a dense, factual summary in \
plain text (not markdown headings) that keeps: the user's goals and constraints, decisions made \
and their reasons, files touched and their current state, the latest instructions, and any \
unresolved problem in progress. Preserve exact paths, identifiers, and commands. Omit \
pleasantries and restating the tool plumbing. The summary replaces the history, so everything \
the next response needs must appear in it.";

/// Replace the conversation with a streamed summary. Returns Ok(true) when
/// history was replaced, Ok(false) when there was nothing to summarize, or
/// Err with a user-actionable message (leaving the session unchanged).
pub fn run(
    session: &mut AgentSession,
    provider: &dyn Provider,
    config: &Config,
    hooks: &mut dyn TurnHooks,
    signal: &AbortSignal,
    instructions: Option<&str>,
) -> Result<bool, String> {
    let Some(model) = session.model.clone() else {
        return Err("no model selected".into());
    };
    if session.items.is_empty() {
        return Ok(false);
    }
    let keep_recent = config.tokens_or("compact.keep_recent", 20_000).max(0) as usize;
    let items: Vec<Item> = session.context_items().to_vec();
    let Some(cut) = compaction_cut(&items, keep_recent) else {
        return Ok(false);
    };
    let tail: Vec<Item> = items[cut..]
        .iter()
        .filter(|item| !matches!(item, Item::Usage(_)))
        .cloned()
        .collect();
    let system = match instructions {
        Some(text) if !text.trim().is_empty() => format!("{SUMMARY_INSTRUCTIONS}\n\n{text}"),
        _ => SUMMARY_INSTRUCTIONS.to_string(),
    };
    let context = Context {
        system_prompt: Some(&system),
        items: &items[..cut],
        tools: &[],
        effort: session.effort.as_deref(),
        image_input: false,
        session_id: &session.session_id,
    };

    let mut collector = SummaryCollector {
        text: String::new(),
        usage: None,
        error: None,
        hooks,
        signal,
    };
    let result = provider.stream(&context, &model, &mut collector);
    match result {
        Err(crate::CoreError::Aborted) => return Err("interrupted".into()),
        Err(error) => return Err(error.to_string()),
        Ok(()) => {}
    }
    if let Some(error) = collector.error {
        return Err(error);
    }
    let summary = collector.text.trim();
    if summary.is_empty() {
        return Err("the model returned an empty summary".into());
    }

    // Keep the summarized prefix in `items` (append-only for session
    // persistence and accounting) and mark the new seed as the context
    // floor; every request starts at the newest seed.
    let usage = collector.usage.unwrap_or_default();
    session.items.push(Item::Usage(Box::new(TurnUsage {
        usage,
        elapsed_ms: 0,
        provenance: Default::default(),
        origin: ItemOrigin::Compaction,
    })));
    session.items.push(Item::User {
        text: format!(
            "Summary of the conversation so far, which was compacted to fit the context \
             window:\n\n{summary}"
        ),
        images: Vec::new(),
        origin: ItemOrigin::CompactSeed,
    });
    session.items.extend(tail);
    session.last_user_turn_ms = -1;
    Ok(true)
}

/// Index where compaction cuts the visible context: items before the cut are
/// summarized, items from the cut onward are kept verbatim. The cut keeps at
/// least `keep_recent` estimated tokens when possible, lands on a safe turn
/// or round boundary (never splitting a tool call from its result), and
/// refuses to summarize only a prior summary seed.
fn compaction_cut(items: &[Item], keep_recent_tokens: usize) -> Option<usize> {
    if items.len() <= 1 {
        return None;
    }
    if keep_recent_tokens == 0 {
        return Some(items.len());
    }
    let mut tail_tokens = 0usize;
    let mut desired = items.len();
    for (index, item) in items.iter().enumerate().rev() {
        if tail_tokens >= keep_recent_tokens {
            break;
        }
        tail_tokens += item_estimate_tokens(item);
        desired = index;
    }
    if desired == 0 {
        return None;
    }
    (1..=desired)
        .rev()
        .find(|&index| is_safe_cut(items, index))
        .filter(|&cut| cut > 1)
}

fn is_safe_cut(items: &[Item], index: usize) -> bool {
    match &items[index] {
        Item::User { .. } => true,
        Item::Boundary => items[..index]
            .iter()
            .rev()
            .find(|item| !matches!(item, Item::Boundary | Item::Usage(_)))
            .is_some_and(|item| !matches!(item, Item::User { .. })),
        _ => false,
    }
}

/// Collects the summary stream: text and usage are consumed internally;
/// only retry/error events and the tick reach the frontend.
struct SummaryCollector<'a> {
    text: String,
    usage: Option<StreamUsage>,
    error: Option<String>,
    hooks: &'a mut dyn TurnHooks,
    signal: &'a AbortSignal,
}

impl<'a> StreamObserver for SummaryCollector<'a> {
    fn on_event(&mut self, event: StreamEvent) -> bool {
        match event {
            StreamEvent::TextDelta { text } => {
                self.text.push_str(&text);
                true
            }
            StreamEvent::Done { usage, .. } => {
                self.usage
                    .get_or_insert_with(StreamUsage::empty)
                    .absorb(&usage);
                true
            }
            StreamEvent::Error { message, usage, .. } => {
                if let Some(usage) = usage {
                    self.usage
                        .get_or_insert_with(StreamUsage::empty)
                        .absorb(&usage);
                }
                self.error.get_or_insert(message);
                false
            }
            other => self.hooks.on_event(&other),
        }
    }

    fn tick(&mut self) -> bool {
        !self.signal.is_aborted() && self.hooks.tick()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed() -> Item {
        Item::User {
            text: "Summary".into(),
            images: Vec::new(),
            origin: ItemOrigin::CompactSeed,
        }
    }

    #[test]
    fn cut_keeps_recent_turn_and_prefix_content() {
        let items = vec![
            seed(),
            Item::user("first question"),
            Item::Boundary,
            Item::assistant("first answer"),
            Item::Boundary,
            Item::user("second question"),
            Item::Boundary,
            Item::assistant("second answer"),
        ];
        // One token keeps only the last assistant text; the cut moves back to
        // the start of that user turn.
        assert_eq!(compaction_cut(&items, 1), Some(5));
        assert_eq!(compaction_cut(&items, 0), Some(items.len()));
        // A conversation that fits entirely within keep_recent has nothing to
        // summarize.
        assert_eq!(compaction_cut(&items, 10_000), None);
    }

    #[test]
    fn cut_does_not_split_a_tool_round_or_prior_seed() {
        let items = vec![
            seed(),
            Item::user("run it"),
            Item::Boundary,
            Item::assistant(""),
            Item::ToolCall {
                call_id: "c1".into(),
                tool_name: "bash".into(),
                arguments: "{}".into(),
            },
            Item::ToolResult {
                call_id: "c1".into(),
                output: "done".into(),
                hidden_tail: 0,
                images: Vec::new(),
                origin: ItemOrigin::None,
            },
            Item::Boundary,
            Item::assistant("finished"),
            Item::Boundary,
            Item::assistant("more"),
        ];
        let cut = compaction_cut(&items, 1).unwrap();
        assert_eq!(cut, 8);
        assert!(matches!(items[cut], Item::Boundary));
        // Keeping more history still cuts after the complete tool round.
        assert_eq!(compaction_cut(&items, 2), Some(6));
        // A lone turn after the seed cannot be cut into a summary of nothing.
        let single = vec![seed(), Item::user("hi"), Item::assistant("hello")];
        assert_eq!(compaction_cut(&single, 1), None);
    }
}
