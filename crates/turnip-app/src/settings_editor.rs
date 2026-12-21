//! Modal settings editor shared by first-run onboarding and the explicit
//! `turnip config` / `/config edit` entry point.

use crossterm::event::{KeyCode, KeyModifiers};
use turnip_core::config::{Config, Kind, SETTINGS, Setting, validate_setting};
use turnip_core::sidecar;

use crate::term::picker::{self, PickAction, PickerItem};
use crate::term::{LineEditor, LineStyle, StyledLine, TermEvent, Terminal};

#[derive(Debug, Default)]
pub struct Outcome {
    /// Settings keys persisted or reset by this editor session.
    pub changed: Vec<String>,
}

enum EntryKind {
    Sidecars,
    Bool,
    Tristate,
    Choices(Vec<&'static str>),
    Text { secret: bool },
}

struct Entry {
    key: &'static str,
    description: &'static str,
    kind: EntryKind,
}

pub fn run(terminal: &mut Terminal, config: &mut Config) -> Result<Outcome, String> {
    let mut outcome = edit_all(terminal, config)?;
    config
        .persist("setup_done", Some("on"))
        .map_err(|error| format!("cannot save setup_done: {error}"))?;
    config.set_run("setup_done", None);
    outcome.changed.retain(|key| key != "setup_done");
    Ok(outcome)
}

fn edit_all(terminal: &mut Terminal, config: &mut Config) -> Result<Outcome, String> {
    let entries = entries();
    let mut outcome = Outcome::default();
    let mut last_key: Option<String> = None;

    loop {
        let items: Vec<PickerItem> = entries
            .iter()
            .map(|entry| PickerItem {
                id: entry.key.to_string(),
                label: format!("{} = {}", entry.key, display_value(config, entry)),
                detail: Some(entry.description.to_string()),
            })
            .collect();
        let action = picker::pick_action(
            terminal,
            "Settings",
            "Enter: edit · Delete: reset · Esc: close",
            items,
            last_key.as_deref(),
        )
        .map_err(|error| format!("settings picker failed: {error}"))?;
        match action {
            PickAction::Cancelled => break,
            PickAction::Reset(key) => {
                reset_key(config, &key)?;
                push_unique(&mut outcome.changed, &key);
                last_key = Some(key);
            }
            PickAction::Selected(key) => {
                last_key = Some(key.clone());
                let Some(entry) = entries.iter().find(|entry| entry.key == key) else {
                    continue;
                };
                if edit_entry(terminal, config, entry)? {
                    push_unique(&mut outcome.changed, &key);
                }
            }
        }
    }
    Ok(outcome)
}

fn entries() -> Vec<Entry> {
    let mut entries = vec![Entry {
        key: "sidecars",
        description: "First-party sidecar tools installed next to turnip.",
        kind: EntryKind::Sidecars,
    }];
    for setting in SETTINGS {
        if matches!(setting.key, "provider" | "model" | "effort" | "setup_done") {
            continue;
        }
        let kind = match setting.kind {
            Kind::Bool => EntryKind::Bool,
            Kind::Tristate => EntryKind::Tristate,
            Kind::String if setting.choices.is_some() => EntryKind::Choices(
                setting
                    .choices
                    .unwrap_or_default()
                    .split('|')
                    .collect::<Vec<_>>(),
            ),
            _ => EntryKind::Text {
                secret: is_secret(setting),
            },
        };
        entries.push(Entry {
            key: setting.key,
            description: setting.description,
            kind,
        });
    }
    entries
}

fn is_secret(setting: &Setting) -> bool {
    setting.key.ends_with("api_key") || setting.key.contains("token")
}

fn display_value(config: &Config, entry: &Entry) -> String {
    if matches!(entry.kind, EntryKind::Sidecars) {
        let ids = config.list("sidecars").unwrap_or_default();
        return if ids.is_empty() {
            "none".into()
        } else {
            ids.join(", ")
        };
    }
    match &entry.kind {
        EntryKind::Text { secret: true } => match config.resolve(entry.key) {
            Some((_, source)) => format!("•••••• ({})", source.as_str()),
            None => "unset".into(),
        },
        _ => match config.resolve(entry.key) {
            Some((value, source)) => format!("{value} ({})", source.as_str()),
            None => "unset".into(),
        },
    }
}

fn edit_entry(terminal: &mut Terminal, config: &mut Config, entry: &Entry) -> Result<bool, String> {
    match &entry.kind {
        EntryKind::Sidecars => Ok(edit_sidecars(terminal, config)?.is_some()),
        EntryKind::Bool => {
            let current = config.str(entry.key).unwrap_or_default();
            let Some(value) = pick_choice(terminal, entry.key, &["on", "off"], &current)? else {
                return Ok(false);
            };
            save_scalar(config, entry.key, &value)?;
            Ok(true)
        }
        EntryKind::Tristate => {
            let current = config.str(entry.key).unwrap_or_default();
            let Some(value) = pick_choice(terminal, entry.key, &["auto", "on", "off"], &current)?
            else {
                return Ok(false);
            };
            save_scalar(config, entry.key, &value)?;
            Ok(true)
        }
        EntryKind::Choices(choices) => {
            let current = config.str(entry.key).unwrap_or_default();
            let Some(value) = pick_choice(terminal, entry.key, choices, &current)? else {
                return Ok(false);
            };
            save_scalar(config, entry.key, &value)?;
            Ok(true)
        }
        EntryKind::Text { secret } => {
            let current = if *secret {
                String::new()
            } else {
                config.str(entry.key).unwrap_or_default()
            };
            let Some(value) = prompt_text(terminal, entry.key, &current, *secret, |value| {
                validate_setting(entry.key, value).map_err(|error| error.to_string())
            })?
            else {
                return Ok(false);
            };
            if value.is_empty() {
                reset_key(config, entry.key)?;
            } else {
                save_scalar(config, entry.key, &value)?;
            }
            Ok(true)
        }
    }
}

fn pick_choice(
    terminal: &mut Terminal,
    key: &str,
    choices: &[&str],
    current: &str,
) -> Result<Option<String>, String> {
    let items = choices
        .iter()
        .map(|choice| PickerItem {
            id: (*choice).to_string(),
            label: (*choice).to_string(),
            detail: None,
        })
        .collect();
    picker::pick_selected(terminal, &format!("Set {key}"), items, "", Some(current))
        .map_err(|error| format!("settings picker failed: {error}"))
}

fn save_scalar(config: &mut Config, key: &str, value: &str) -> Result<(), String> {
    config
        .persist(key, Some(value))
        .map_err(|error| format!("cannot save '{key}': {error}"))?;
    config.set_run(key, None);
    Ok(())
}

fn reset_key(config: &mut Config, key: &str) -> Result<(), String> {
    config
        .persist(key, None)
        .map_err(|error| format!("cannot reset '{key}': {error}"))?;
    config.set_run(key, None);
    Ok(())
}

pub fn edit_sidecars(
    terminal: &mut Terminal,
    config: &mut Config,
) -> Result<Option<Vec<String>>, String> {
    let candidates = sidecar::candidates()?;
    let installed: Vec<_> = candidates
        .into_iter()
        .filter(|candidate| candidate.available)
        .collect();
    if installed.is_empty() {
        return Err("no first-party sidecars are installed alongside turnip".into());
    }
    let items: Vec<PickerItem> = installed
        .iter()
        .map(|candidate| PickerItem {
            id: candidate.spec.id.to_string(),
            label: format!("{} — {}", candidate.spec.id, candidate.spec.description),
            detail: Some(candidate.path.display().to_string()),
        })
        .collect();
    let current = config.list("sidecars").unwrap_or_default();
    let Some(selected) =
        picker::pick_many(terminal, "Choose sidecar tools to enable", items, &current)
            .map_err(|error| format!("sidecar picker failed: {error}"))?
    else {
        return Ok(None);
    };
    sidecar::verify_selected(&selected)?;
    config
        .persist_list("sidecars", &selected)
        .map_err(|error| format!("cannot save sidecars: {error}"))?;
    config.set_run("sidecars", None);
    Ok(Some(selected))
}

fn prompt_text(
    terminal: &mut Terminal,
    key: &str,
    initial: &str,
    secret: bool,
    validate: impl Fn(&str) -> Result<(), String>,
) -> Result<Option<String>, String> {
    let mut editor = LineEditor::new(Vec::new());
    editor.insert_str(initial);
    let mut error: Option<String> = None;

    'draw: loop {
        let (width, height) = terminal.size();
        let hint = if secret {
            "Enter: save (blank clears) · Esc: cancel"
        } else {
            "Enter: save (empty resets) · Alt+Enter: newline · Esc: cancel"
        };
        let note = error.as_deref().unwrap_or(hint);
        let mut lines = vec![
            StyledLine::styled(
                turnip_core::text::truncate_columns(&format!("Edit {key}"), width),
                LineStyle {
                    bold: true,
                    ..Default::default()
                },
            ),
            StyledLine::styled(
                turnip_core::text::truncate_columns(
                    &turnip_core::text::sanitize_str(note).replace('\n', " "),
                    width,
                ),
                LineStyle {
                    error: error.is_some(),
                    dim: error.is_none(),
                    ..Default::default()
                },
            ),
        ];
        let rows = height.saturating_sub(3).max(1);
        let (cursor_row, cursor_col) = if secret {
            let count = editor.text.chars().count();
            let shown = format!("› {}", "•".repeat(count));
            lines.push(StyledLine::styled(
                turnip_core::text::truncate_columns(&shown, width),
                LineStyle {
                    accent: true,
                    ..Default::default()
                },
            ));
            (0usize, count.saturating_add(2).min(width.saturating_sub(1)))
        } else {
            let (view, position) = editor.view(width, rows);
            lines.extend(view);
            position
        };
        terminal
            .render_region_at(&lines, (2 + cursor_row) as u16, cursor_col as u16)
            .map_err(|error| format!("cannot render settings editor: {error}"))?;

        let key_event = loop {
            match terminal
                .wait_event(std::time::Duration::from_millis(200))
                .map_err(|error| format!("terminal input failed: {error}"))?
            {
                None => continue,
                Some(TermEvent::Resize) => continue 'draw,
                Some(TermEvent::Paste(text)) => {
                    editor.insert_str(&text);
                    continue 'draw;
                }
                Some(TermEvent::Key(key)) => break key,
            }
        };

        if key_event.code == KeyCode::Esc
            || (key_event.code == KeyCode::Char('c')
                && key_event.modifiers.contains(KeyModifiers::CONTROL))
        {
            return Ok(None);
        }
        if key_event.code == KeyCode::Enter && !key_event.modifiers.intersects(KeyModifiers::ALT) {
            let value = editor.text.clone();
            if !value.is_empty() {
                if let Err(message) = validate(&value) {
                    error = Some(message);
                    continue;
                }
            }
            return Ok(Some(value));
        }
        editor
            .handle_key(&key_event, terminal)
            .map_err(|error| format!("cannot edit settings value: {error}"))?;
    }
}

fn push_unique(keys: &mut Vec<String>, key: &str) {
    if !keys.iter().any(|existing| existing == key) {
        keys.push(key.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_edit_known_settings_and_skip_runtime_selection() {
        let entries = entries();
        assert!(entries.iter().any(|entry| entry.key == "sidecars"));
        assert!(entries.iter().any(|entry| entry.key == "compact.threshold"));
        assert!(!entries.iter().any(|entry| entry.key == "provider"));
        assert!(!entries.iter().any(|entry| entry.key == "model"));
        assert!(!entries.iter().any(|entry| entry.key == "effort"));
        assert!(!entries.iter().any(|entry| entry.key == "setup_done"));
        let api_key = entries
            .iter()
            .find(|entry| entry.key == "providers.openai-compatible.api_key")
            .unwrap();
        assert!(matches!(api_key.kind, EntryKind::Text { secret: true }));
    }

    #[test]
    fn secret_values_are_masked_in_display() {
        let mut config = Config::default();
        config.set_run("providers.openai-compatible.api_key", Some("secret"));
        let entry = entries()
            .into_iter()
            .find(|entry| entry.key == "providers.openai-compatible.api_key")
            .unwrap();
        let shown = display_value(&config, &entry);
        assert!(shown.contains('•'));
        assert!(!shown.contains("secret"));
    }
}
