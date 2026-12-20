//! Provider-independent conversation records.
//!
//! The conversation is a flat log of [`Item`]s. Adapters translate items into
//! their wire format when a request is built (adjacent items may be grouped
//! into compound messages when the protocol requires it) and turn stream
//! events back into new items. This mirrors hax's design: one canonical
//! representation that persistence, rendering, and every provider share.

use serde::{Deserialize, Serialize};

/// Why a synthetic item exists. Zero is an ordinary, externally authored item.
/// Agent-authored provenance cannot be inferred from content because users,
/// models, and tools may reproduce the same marker text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemOrigin {
    #[default]
    None,
    /// Synthetic user message summarizing the history before it.
    CompactSeed,
    /// Synthetic user message appended after an interrupted turn.
    Continuation,
    /// Assistant message or killed tool result cut short by an abort.
    Interrupted,
    /// Tool result for a call that did not run after an abort.
    Skipped,
    /// Tool result for a call disabled by the frontend.
    Refused,
    /// Tool result standing in for separately displayed output.
    Summarized,
    /// Synthetic user message reporting finished background tasks.
    TaskNote,
    /// Usage footer of a summarization request, not an agent turn.
    Compaction,
}

/// One inline image carried by an item: base64 payload plus the metadata
/// adapters, display, and persistence need. Dimensions are parsed from the
/// image header at ingestion (0 = unknown).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemImage {
    pub mime: String,
    pub data_b64: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

/// One conversation record. Variants mirror hax's item kinds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    User {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ItemImage>,
        #[serde(default, skip_serializing_if = "is_default_origin")]
        origin: ItemOrigin,
    },
    Assistant {
        text: String,
        #[serde(default, skip_serializing_if = "is_default_origin")]
        origin: ItemOrigin,
    },
    ToolCall {
        call_id: String,
        tool_name: String,
        /// JSON object literal (not necessarily valid while streaming).
        arguments: String,
    },
    ToolResult {
        call_id: String,
        output: String,
        /// Length of a trailing model-only annotation in `output`;
        /// user-facing rendering omits it.
        #[serde(default, skip_serializing_if = "is_zero")]
        hidden_tail: usize,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ItemImage>,
        #[serde(default, skip_serializing_if = "is_default_origin")]
        origin: ItemOrigin,
    },
    /// May carry opaque provider state (ready to send back unchanged),
    /// displayable text, or both.
    Reasoning {
        #[serde(rename = "reasoning_json", skip_serializing_if = "Option::is_none")]
        json: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// The wire member reasoning text streamed in on (Chat Completions);
        /// needed to replay it on the next request.
        #[serde(skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Fieldless marker before each model request; adapters do not serialize it
    /// to the wire, but session files do.
    Boundary,
    /// Usage for the preceding model request.
    Usage(Box<TurnUsage>),
}

fn is_default_origin(origin: &ItemOrigin) -> bool {
    *origin == ItemOrigin::None
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

impl Item {
    pub fn user(text: impl Into<String>) -> Item {
        Item::User {
            text: text.into(),
            images: Vec::new(),
            origin: ItemOrigin::None,
        }
    }

    pub fn assistant(text: impl Into<String>) -> Item {
        Item::Assistant {
            text: text.into(),
            origin: ItemOrigin::None,
        }
    }

    pub fn tool_result(call_id: impl Into<String>, output: impl Into<String>) -> Item {
        Item::ToolResult {
            call_id: call_id.into(),
            output: output.into(),
            hidden_tail: 0,
            images: Vec::new(),
            origin: ItemOrigin::None,
        }
    }

    pub fn kind(&self) -> ItemKind {
        match self {
            Item::User { .. } => ItemKind::UserMessage,
            Item::Assistant { .. } => ItemKind::AssistantMessage,
            Item::ToolCall { .. } => ItemKind::ToolCall,
            Item::ToolResult { .. } => ItemKind::ToolResult,
            Item::Reasoning { .. } => ItemKind::Reasoning,
            Item::Boundary => ItemKind::TurnBoundary,
            Item::Usage(_) => ItemKind::TurnUsage,
        }
    }

    pub fn origin(&self) -> ItemOrigin {
        match self {
            Item::User { origin, .. }
            | Item::Assistant { origin, .. }
            | Item::ToolResult { origin, .. } => *origin,
            Item::Usage(usage) => usage.origin,
            _ => ItemOrigin::None,
        }
    }

    /// True for a prompt the user typed: synthetic compaction, continuation,
    /// and task-note messages are excluded. This is the unit /undo and /fork
    /// count, in memory and in the session file.
    pub fn is_typed_prompt(&self) -> bool {
        matches!(
            self,
            Item::User {
                origin: ItemOrigin::None,
                ..
            }
        )
    }
}

/// Item kinds, for match ergonomics and display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    UserMessage,
    AssistantMessage,
    ToolCall,
    ToolResult,
    Reasoning,
    TurnBoundary,
    TurnUsage,
}

/// Usage reported for one response. `None` means unreported. `cached_tokens`
/// and `cache_write_tokens` are normally subsets of `input_tokens`, but
/// providers may report overlapping cache reads and writes; consumers must not
/// assume those categories subtract cleanly. `cost` is a provider-reported USD
/// charge, never an estimate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamUsage {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub cache_write_1h_tokens: Option<i64>,
    pub cost: Option<f64>,
}

impl StreamUsage {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Fill fields `self` reports as `None` from `other` (a retried attempt's
    /// partial report contributes only fields the final attempt omitted).
    pub fn absorb(&mut self, other: &StreamUsage) {
        macro_rules! add {
            ($f:ident) => {
                if self.$f.is_none() {
                    self.$f = other.$f;
                }
            };
        }
        add!(input_tokens);
        add!(output_tokens);
        add!(cached_tokens);
        add!(cache_write_tokens);
        add!(cache_write_1h_tokens);
        add!(cost);
    }
}

/// Identity of the response behind one turn, as the provider reported it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// May resolve an alias or a router's choice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Upstream endpoint a gateway selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
}

/// Display identity recorded with one usage footer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnProvenance {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
}

/// Accounting payload stored in a usage item. Costs are USD; `None` is
/// unknown.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnUsage {
    pub usage: StreamUsage,
    /// Wall time of this attempt in milliseconds.
    #[serde(default)]
    pub elapsed_ms: i64,
    pub provenance: TurnProvenance,
    #[serde(default, skip_serializing_if = "is_default_origin")]
    pub origin: ItemOrigin,
}

/// Keeping at most 20 images preserves Anthropic's larger per-image dimension
/// limit; reserving 20 MiB of base64 under its 32 MB body limit leaves room
/// for prompts, tools, and text history.
pub const IMAGE_REQUEST_BASE64_BUDGET_BYTES: usize = 20 * 1024 * 1024;
pub const IMAGE_REQUEST_MAX_COUNT: usize = 20;

/// Whether each image carried by each item may be sent, keeping the newest
/// images within the request budget. Disallowed images render as text
/// placeholders. `image_input == false` disallows every image.
pub fn image_keep_plan(items: &[Item], image_input: bool) -> Vec<Vec<bool>> {
    let mut plan: Vec<Vec<bool>> = items
        .iter()
        .map(|item| match item {
            Item::User { images, .. } | Item::ToolResult { images, .. } => {
                vec![false; images.len()]
            }
            _ => Vec::new(),
        })
        .collect();
    if !image_input {
        return plan;
    }
    let mut count = 0usize;
    let mut bytes = 0usize;
    for (item_index, item) in items.iter().enumerate().rev() {
        let images = match item {
            Item::User { images, .. } | Item::ToolResult { images, .. } => images,
            _ => continue,
        };
        for (image_index, image) in images.iter().enumerate().rev() {
            let size = image.data_b64.len();
            if count < IMAGE_REQUEST_MAX_COUNT && bytes + size <= IMAGE_REQUEST_BASE64_BUDGET_BYTES
            {
                plan[item_index][image_index] = true;
                count += 1;
                bytes += size;
            }
        }
    }
    plan
}

/// Index of the newest compaction seed, or 0 when there is none. Compaction
/// summarizes a prefix instead of discarding it, so a request built from
/// `items` starts there, not at 0.
pub fn items_context_floor(items: &[Item]) -> usize {
    items
        .iter()
        .rposition(|i| i.origin() == ItemOrigin::CompactSeed)
        .unwrap_or(0)
}

/// Index where a cut keeping the first `keep_user_turns` typed prompts lands:
/// before the next prompt's turn boundary, so the kept tail ends with its own
/// response. Returns `items.len()` when nothing is cut.
pub fn items_user_turn_cut(items: &[Item], keep_user_turns: usize) -> usize {
    items_user_turn_cut_from(items, 0, keep_user_turns)
}

/// Like [`items_user_turn_cut`], counting only prompts at or after `start`.
/// The cut never lands before `start`.
pub fn items_user_turn_cut_from(items: &[Item], start: usize, keep_user_turns: usize) -> usize {
    let start = start.min(items.len());
    let mut seen = 0;
    for (index, item) in items.iter().enumerate().skip(start) {
        if item.is_typed_prompt() {
            if seen == keep_user_turns {
                // Cut before a boundary immediately preceding this prompt;
                // never jump back across the previous turn's response.
                return if index > start && matches!(items[index - 1], Item::Boundary) {
                    index - 1
                } else {
                    index
                };
            }
            seen += 1;
        }
    }
    items.len()
}

/// Number of typed user prompts in the item list.
pub fn items_user_turn_count(items: &[Item]) -> usize {
    items.iter().filter(|i| i.is_typed_prompt()).count()
}

/// Rough token estimate for one item, used when a provider does not report
/// usage. Text is estimated at four bytes per token and images at a flat
/// 1200 tokens each.
pub fn item_estimate_tokens(item: &Item) -> usize {
    let text_tokens = |text: &str| text.len() / 4;
    match item {
        Item::User { text, images, .. } => text_tokens(text) + images.len() * 1200,
        Item::Assistant { text, .. } => text_tokens(text),
        Item::Reasoning { json, text, .. } => {
            json.as_deref().map_or(0, text_tokens) + text.as_deref().map_or(0, text_tokens)
        }
        Item::ToolCall {
            tool_name,
            arguments,
            ..
        } => text_tokens(tool_name) + text_tokens(arguments),
        Item::ToolResult { output, images, .. } => text_tokens(output) + images.len() * 1200,
        Item::Boundary | Item::Usage(_) => 0,
    }
}

/// Rough token estimate for a run of items.
pub fn items_estimate_tokens(items: &[Item]) -> usize {
    items.iter().map(item_estimate_tokens).sum()
}

/// Sum usage across every usage footer, including retired turns and
/// compaction requests.
pub fn usage_totals<'a>(items: impl IntoIterator<Item = &'a Item>) -> StreamUsage {
    let mut totals = StreamUsage::default();
    for item in items {
        let Item::Usage(usage) = item else {
            continue;
        };
        let usage = &usage.usage;
        totals.input_tokens = sum_opt(totals.input_tokens, usage.input_tokens);
        totals.output_tokens = sum_opt(totals.output_tokens, usage.output_tokens);
        totals.cached_tokens = sum_opt(totals.cached_tokens, usage.cached_tokens);
        totals.cache_write_tokens = sum_opt(totals.cache_write_tokens, usage.cache_write_tokens);
        totals.cache_write_1h_tokens =
            sum_opt(totals.cache_write_1h_tokens, usage.cache_write_1h_tokens);
        totals.cost = match (totals.cost, usage.cost) {
            (Some(a), Some(b)) => Some(a + b),
            (a, b) => a.or(b),
        };
    }
    totals
}

fn sum_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, None) => a,
        (None, b) => b,
    }
}

/// One-line text replacement for an image part, when it cannot be attached.
pub fn item_image_placeholder(image: &ItemImage) -> String {
    let dims = if image.width > 0 && image.height > 0 {
        format!(" ({}x{})", image.width, image.height)
    } else {
        String::new()
    };
    format!("[image: {}{}]", image.mime, dims)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_prompts_exclude_synthetic_origins() {
        assert!(Item::user("hi").is_typed_prompt());
        assert!(
            !Item::User {
                text: "hi".into(),
                images: vec![],
                origin: ItemOrigin::Continuation
            }
            .is_typed_prompt()
        );
    }

    #[test]
    fn user_turn_cut_keeps_whole_turns() {
        let items = vec![
            Item::Boundary,
            Item::user("one"),
            Item::assistant("a1"),
            Item::Boundary,
            Item::user("two"),
            Item::assistant("a2"),
            Item::Boundary,
            Item::user("three"),
        ];
        assert_eq!(items_user_turn_count(&items), 3);
        assert_eq!(items_user_turn_cut(&items, 2), 6);
        assert_eq!(items_user_turn_cut(&items, 3), items.len());
        assert_eq!(items_user_turn_cut(&items, 10), items.len());
    }

    #[test]
    fn user_turn_cut_handles_prompt_before_boundary() {
        let items = vec![
            Item::user("one"),
            Item::Boundary,
            Item::assistant("a1"),
            Item::user("two"),
            Item::Boundary,
            Item::assistant("a2"),
        ];
        assert_eq!(items_user_turn_cut(&items, 1), 3);
        assert_eq!(items_user_turn_cut(&items, 2), items.len());
    }

    #[test]
    fn context_floor_is_newest_seed() {
        let items = vec![
            Item::User {
                text: "summary".into(),
                images: vec![],
                origin: ItemOrigin::CompactSeed,
            },
            Item::user("hi"),
            Item::User {
                text: "newer summary".into(),
                images: vec![],
                origin: ItemOrigin::CompactSeed,
            },
            Item::user("again"),
        ];
        assert_eq!(items_context_floor(&items), 2);
    }

    #[test]
    fn image_plan_keeps_newest_within_budget() {
        let image = |len: usize| ItemImage {
            mime: "image/png".into(),
            data_b64: "a".repeat(len),
            width: 1,
            height: 1,
        };
        let items = vec![
            Item::User {
                text: "old".into(),
                images: vec![image(4)],
                origin: ItemOrigin::None,
            },
            Item::User {
                text: "new".into(),
                images: vec![image(4), image(4)],
                origin: ItemOrigin::None,
            },
        ];
        let plan = image_keep_plan(&items, true);
        assert_eq!(plan, vec![vec![true], vec![true, true]]);
        assert_eq!(
            image_keep_plan(&items, false),
            vec![vec![false], vec![false, false]]
        );
        let mut many = Vec::new();
        for index in 0..IMAGE_REQUEST_MAX_COUNT + 1 {
            many.push(Item::User {
                text: index.to_string(),
                images: vec![image(1)],
                origin: ItemOrigin::None,
            });
        }
        let plan = image_keep_plan(&many, true);
        assert!(!plan[0][0]);
        assert!(plan[IMAGE_REQUEST_MAX_COUNT][0]);
    }

    #[test]
    fn session_json_roundtrip() {
        let item = Item::ToolResult {
            call_id: "call_1".into(),
            output: "done".into(),
            hidden_tail: 4,
            images: vec![],
            origin: ItemOrigin::Skipped,
        };
        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains(r#""type":"tool_result""#));
        let back: Item = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Item::ToolResult { .. }));
    }
}
