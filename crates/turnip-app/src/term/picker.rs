//! A small interactive list picker with substring filtering, used for
//! models, providers, efforts, sessions, and sidecar setup. Runs as a modal
//! overlay inside the live region.

use std::io;

use crossterm::event::{KeyCode, KeyModifiers};

use super::{LineStyle, StyledLine, Terminal};

/// Result of a single-select action picker.
pub enum PickAction {
    Selected(String),
    Reset(String),
    Cancelled,
}

/// One selectable row.
pub struct PickerItem {
    /// The value returned on selection.
    pub id: String,
    /// Primary label shown.
    pub label: String,
    /// Optional secondary detail.
    pub detail: Option<String>,
}

/// Filter `items` by a case-insensitive substring over id, label, or detail.
fn matches(item: &PickerItem, filter: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    let filter = filter.to_ascii_lowercase();
    item.id.to_ascii_lowercase().contains(&filter)
        || item.label.to_ascii_lowercase().contains(&filter)
        || item
            .detail
            .as_deref()
            .is_some_and(|d| d.to_ascii_lowercase().contains(&filter))
}

/// Run the picker; returns the selected id, or None on Escape / empty list.
pub fn pick(
    terminal: &mut Terminal,
    title: &str,
    items: Vec<PickerItem>,
    initial_filter: &str,
) -> io::Result<Option<String>> {
    pick_selected(terminal, title, items, initial_filter, None)
}

/// Like [`pick`], but starts with the cursor on `selected_id` when present.
pub fn pick_selected(
    terminal: &mut Terminal,
    title: &str,
    items: Vec<PickerItem>,
    initial_filter: &str,
    selected_id: Option<&str>,
) -> io::Result<Option<String>> {
    pick_internal(
        terminal,
        title,
        None,
        items,
        initial_filter,
        selected_id,
        None,
        false,
        false,
    )
    .map(|outcome| match outcome {
        InternalOutcome::Selected(mut ids) => ids.pop(),
        InternalOutcome::Reset(_) | InternalOutcome::Cancelled => None,
    })
}

/// Single-select picker that also reports Delete as a reset action.
pub fn pick_action(
    terminal: &mut Terminal,
    title: &str,
    hint: &str,
    items: Vec<PickerItem>,
    selected_id: Option<&str>,
) -> io::Result<PickAction> {
    pick_internal(
        terminal,
        title,
        Some(hint),
        items,
        "",
        selected_id,
        None,
        false,
        true,
    )
    .map(|outcome| match outcome {
        InternalOutcome::Selected(mut ids) => ids
            .pop()
            .map(PickAction::Selected)
            .unwrap_or(PickAction::Cancelled),
        InternalOutcome::Reset(key) => PickAction::Reset(key),
        InternalOutcome::Cancelled => PickAction::Cancelled,
    })
}

/// Multi-select picker: Space toggles the current row, Enter confirms all
/// checked ids in item order, Escape cancels.
pub fn pick_many(
    terminal: &mut Terminal,
    title: &str,
    items: Vec<PickerItem>,
    initial_selected: &[String],
) -> io::Result<Option<Vec<String>>> {
    pick_internal(
        terminal,
        title,
        None,
        items,
        "",
        None,
        Some(initial_selected),
        true,
        false,
    )
    .map(|outcome| match outcome {
        InternalOutcome::Selected(ids) => Some(ids),
        InternalOutcome::Reset(_) | InternalOutcome::Cancelled => None,
    })
}

enum InternalOutcome {
    Selected(Vec<String>),
    Reset(String),
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
fn pick_internal(
    terminal: &mut Terminal,
    title: &str,
    custom_hint: Option<&str>,
    items: Vec<PickerItem>,
    initial_filter: &str,
    selected_id: Option<&str>,
    initial_selected: Option<&[String]>,
    multi: bool,
    allow_reset: bool,
) -> io::Result<InternalOutcome> {
    if items.is_empty() {
        return Ok(InternalOutcome::Cancelled);
    }
    let mut filter = initial_filter.to_string();
    let mut cursor = selected_id
        .and_then(|id| {
            items
                .iter()
                .filter(|item| matches(item, &filter))
                .position(|item| item.id == id)
        })
        .unwrap_or(0);
    let mut checked: Vec<String> = match initial_selected {
        Some(ids) => items
            .iter()
            .filter(|item| ids.contains(&item.id))
            .map(|item| item.id.clone())
            .collect(),
        None => Vec::new(),
    };

    loop {
        let visible: Vec<&PickerItem> = items.iter().filter(|i| matches(i, &filter)).collect();
        if cursor >= visible.len() {
            cursor = visible.len().saturating_sub(1);
        }
        let (width, height) = terminal.size();
        // Leave at least one item row on small screens when possible.
        let show_title = height >= 4;
        let show_count = height >= 3;
        let rows = height.saturating_sub(1 + usize::from(show_title) + usize::from(show_count));

        let mut lines = Vec::new();
        if show_title {
            let hint = custom_hint.unwrap_or(if multi {
                "Space: toggle, Enter: confirm, Esc: cancel"
            } else {
                "Enter: select, Esc: cancel"
            });
            lines.push(StyledLine::styled(
                turnip_core::text::truncate_columns(&format!("{title} ({hint})"), width),
                LineStyle {
                    bold: true,
                    ..Default::default()
                },
            ));
        }
        let filter_row = lines.len();
        // Show the end of a long filter and keep its cursor on screen.
        let mut filter_tail = String::new();
        let mut columns = 0;
        for ch in filter.chars().rev() {
            let cells = turnip_core::text::char_width(ch).unwrap_or(0);
            if columns + cells > width.saturating_sub(2) {
                break;
            }
            filter_tail.insert(0, ch);
            columns += cells;
        }
        lines.push(StyledLine::styled(
            turnip_core::text::truncate_columns(&format!("/{filter_tail}"), width),
            LineStyle {
                accent: true,
                ..Default::default()
            },
        ));
        let start = cursor
            .saturating_sub(rows / 2)
            .min(visible.len().saturating_sub(rows));
        for (index, item) in visible.iter().enumerate().skip(start).take(rows) {
            let marker = if index == cursor { "› " } else { "  " };
            let checkbox = if multi {
                if checked.contains(&item.id) {
                    "[x] "
                } else {
                    "[ ] "
                }
            } else {
                ""
            };
            let mut text = format!("{marker}{checkbox}{}", item.label);
            if let Some(detail) = &item.detail {
                text.push_str(&format!("  {detail}"));
            }
            let style = LineStyle {
                accent: index == cursor,
                dim: index != cursor,
                ..Default::default()
            };
            let text = turnip_core::text::sanitize_str(&text).replace('\n', " ");
            lines.push(StyledLine::styled(
                turnip_core::text::truncate_columns(&text, width),
                style,
            ));
        }
        if visible.is_empty() && rows > 0 {
            lines.push(StyledLine::styled(
                turnip_core::text::truncate_columns("  no matches", width),
                LineStyle {
                    dim: true,
                    ..Default::default()
                },
            ));
        }
        let count_note = if visible.len() == items.len() {
            format!("{} items", items.len())
        } else {
            format!("{}/{}", visible.len(), items.len())
        };
        let count_note = if multi {
            format!("{} selected · {count_note}", checked.len())
        } else {
            count_note
        };
        if show_count {
            lines.push(StyledLine::styled(
                turnip_core::text::truncate_columns(&count_note, width),
                LineStyle {
                    dim: true,
                    ..Default::default()
                },
            ));
        }
        terminal.render_region_at(&lines, filter_row as u16, (1 + columns) as u16)?;

        // Input loop.
        let event = loop {
            match terminal.wait_event(std::time::Duration::from_millis(200))? {
                Some(crate::term::TermEvent::Key(key)) => break Some(key),
                Some(crate::term::TermEvent::Paste(text)) => {
                    if !multi {
                        filter.push_str(&turnip_core::text::sanitize_str(&text).replace('\n', " "));
                        cursor = 0;
                    }
                    break None;
                }
                Some(crate::term::TermEvent::Resize) => break None,
                None => continue,
            }
        };
        match event {
            None => continue,
            Some(key) => match key.code {
                KeyCode::Esc => return Ok(InternalOutcome::Cancelled),
                KeyCode::Delete if allow_reset => {
                    if let Some(item) = visible.get(cursor) {
                        return Ok(InternalOutcome::Reset(item.id.clone()));
                    }
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(InternalOutcome::Cancelled);
                }
                KeyCode::Enter => {
                    if multi {
                        let selected = items
                            .iter()
                            .filter(|item| checked.contains(&item.id))
                            .map(|item| item.id.clone())
                            .collect();
                        return Ok(InternalOutcome::Selected(selected));
                    }
                    if let Some(item) = visible.get(cursor) {
                        return Ok(InternalOutcome::Selected(vec![item.id.clone()]));
                    }
                }
                KeyCode::Char(' ') if multi => {
                    if let Some(item) = visible.get(cursor) {
                        if let Some(index) = checked.iter().position(|id| id == &item.id) {
                            checked.remove(index);
                        } else {
                            checked.push(item.id.clone());
                        }
                    }
                }
                KeyCode::Up => {
                    if cursor > 0 {
                        cursor -= 1;
                    } else {
                        terminal.beep();
                    }
                }
                KeyCode::Down => {
                    if cursor + 1 < visible.len() {
                        cursor += 1;
                    } else {
                        terminal.beep();
                    }
                }
                KeyCode::Backspace => {
                    filter.pop();
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    filter.push(ch);
                }
                _ => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, label: &str, detail: Option<&str>) -> PickerItem {
        PickerItem {
            id: id.into(),
            label: label.into(),
            detail: detail.map(String::from),
        }
    }

    #[test]
    fn filters_by_id_label_or_detail() {
        let copilot = item("github-copilot", "GitHub Copilot", None);
        let openrouter = item(
            "openrouter",
            "OpenRouter",
            Some("OPENROUTER_API_KEY is not set"),
        );
        assert!(matches(&copilot, "github-copilot"));
        assert!(matches(&copilot, "copilot"));
        assert!(matches(&openrouter, "openrouter"));
        assert!(matches(&openrouter, "api_key"));
        assert!(!matches(&copilot, "openrouter"));
    }
}
