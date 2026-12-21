//! First-run sidecar onboarding and explicit `turnip sidecars setup`.

use turnip_core::config::Config;
use turnip_core::sidecar;

use crate::term::{Terminal, picker};

pub struct SetupOutcome {
    pub installed: Vec<sidecar::Candidate>,
    pub missing: Vec<sidecar::Candidate>,
    pub selected: Vec<String>,
    pub saved: bool,
    pub canceled: bool,
}

/// True until the user has selected sidecars or skipped setup.
pub fn needs_setup(config: &Config) -> bool {
    config.resolve("sidecars_setup_done").is_none()
}

pub fn run_setup(terminal: &mut Terminal, config: &mut Config) -> Result<SetupOutcome, String> {
    let all = sidecar::candidates()?;
    let installed: Vec<sidecar::Candidate> = all
        .iter()
        .filter(|candidate| candidate.available)
        .cloned()
        .collect();
    let missing: Vec<sidecar::Candidate> = all
        .iter()
        .filter(|candidate| !candidate.available)
        .cloned()
        .collect();
    let current = config.list("sidecars").unwrap_or_default();

    if installed.is_empty() {
        config
            .persist("sidecars_setup_done", Some("on"))
            .map_err(|error| format!("cannot save sidecar setup: {error}"))?;
        return Ok(SetupOutcome {
            installed,
            missing,
            selected: current,
            saved: true,
            canceled: false,
        });
    }

    let items: Vec<picker::PickerItem> = installed
        .iter()
        .map(|candidate| picker::PickerItem {
            id: candidate.spec.id.to_string(),
            label: format!("{} — {}", candidate.spec.id, candidate.spec.description),
            detail: Some(candidate.path.display().to_string()),
        })
        .collect();
    let selected =
        match picker::pick_many(terminal, "Choose sidecar tools to enable", items, &current)
            .map_err(|error| format!("sidecar picker failed: {error}"))?
        {
            Some(selected) => selected,
            None => {
                return Ok(SetupOutcome {
                    installed,
                    missing,
                    selected: current,
                    saved: false,
                    canceled: true,
                });
            }
        };

    sidecar::verify_selected(&selected)?;
    config
        .persist_list("sidecars", &selected)
        .map_err(|error| format!("cannot save sidecars: {error}"))?;
    config
        .persist("sidecars_setup_done", Some("on"))
        .map_err(|error| format!("cannot save sidecar setup: {error}"))?;
    Ok(SetupOutcome {
        installed,
        missing,
        selected,
        saved: true,
        canceled: false,
    })
}

pub fn messages(outcome: &SetupOutcome) -> Vec<String> {
    let mut messages = Vec::new();
    if outcome.installed.is_empty() {
        messages.push("no first-party sidecars are installed alongside turnip".into());
    }
    for missing in &outcome.missing {
        messages.push(format!(
            "sidecar '{}' unavailable at {}",
            missing.spec.id,
            missing.path.display()
        ));
    }
    if outcome.canceled {
        messages.push("sidecar setup canceled — run `turnip sidecars setup` to try again".into());
    } else if outcome.installed.is_empty() {
        messages.push(
            "run `turnip sidecars setup` after installing a first-party sidecar next to turnip"
                .into(),
        );
    } else if outcome.selected.is_empty() {
        messages.push("sidecars: none enabled".into());
    } else {
        messages.push(format!("sidecars enabled: {}", outcome.selected.join(", ")));
    }
    messages
}
