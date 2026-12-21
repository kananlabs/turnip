//! First-party sidecar catalog and sibling-binary resolution.
//!
//! Sidecars are installed next to the running `turnip` executable. Discovery
//! never scans PATH: only this hardcoded catalog and the executable's own
//! directory are consulted.

use std::path::{Path, PathBuf};

use crate::config::Config;

/// One first-party sidecar shipped alongside turnip.
#[derive(Debug, Clone, Copy)]
pub struct SidecarSpec {
    /// Stable id stored in config.json.
    pub id: &'static str,
    /// Executable name without the platform suffix.
    pub binary: &'static str,
    /// One-line description advertised to the model.
    pub description: &'static str,
}

/// First-party sidecars understood by this build of turnip.
pub const CATALOG: &[SidecarSpec] = &[SidecarSpec {
    id: "mcp",
    binary: "turnip-mcp",
    description: "List and call configured MCP tools",
}];

#[derive(Debug, Clone)]
pub struct Candidate {
    pub spec: &'static SidecarSpec,
    pub path: PathBuf,
    pub available: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedSidecar {
    pub spec: &'static SidecarSpec,
    pub path: PathBuf,
}

#[derive(Debug, Default)]
pub struct Resolution {
    pub available: Vec<ResolvedSidecar>,
    pub warnings: Vec<String>,
}

pub fn catalog_ids() -> Vec<&'static str> {
    CATALOG.iter().map(|spec| spec.id).collect()
}

pub fn is_known(id: &str) -> bool {
    find(id).is_some()
}

pub fn find(id: &str) -> Option<&'static SidecarSpec> {
    CATALOG.iter().find(|spec| spec.id == id)
}

pub fn path_in(directory: &Path, spec: &SidecarSpec) -> PathBuf {
    directory.join(format!("{}{}", spec.binary, std::env::consts::EXE_SUFFIX))
}

pub fn executable_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("cannot locate the turnip executable: {error}"))?
        .canonicalize()
        .map_err(|error| format!("cannot resolve the turnip executable path: {error}"))?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "the turnip executable has no parent directory".into())
}

pub fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Check every catalog entry against the sibling executable directory.
pub fn candidates() -> Result<Vec<Candidate>, String> {
    let directory = executable_dir()?;
    Ok(CATALOG
        .iter()
        .map(|spec| {
            let path = path_in(&directory, spec);
            let available = is_executable(&path);
            Candidate {
                spec,
                path,
                available,
            }
        })
        .collect())
}

/// Resolve configured ids against the running executable's directory.
pub fn resolve_enabled(config: &Config) -> Resolution {
    let ids = config.list("sidecars").unwrap_or_default();
    match executable_dir() {
        Ok(directory) => resolve_enabled_in(&ids, &directory),
        Err(error) => {
            let warnings = ids
                .iter()
                .filter(|id| is_known(id))
                .map(|id| format!("sidecar '{id}': {error}"))
                .collect();
            Resolution {
                available: Vec::new(),
                warnings,
            }
        }
    }
}

/// Re-check selected ids after the user confirms setup.
pub fn verify_selected(ids: &[String]) -> Result<(), String> {
    let directory = executable_dir()?;
    verify_selected_in(ids, &directory)
}

fn verify_selected_in(ids: &[String], directory: &Path) -> Result<(), String> {
    for id in ids {
        let spec = find(id).ok_or_else(|| format!("unknown sidecar '{id}'"))?;
        let path = path_in(directory, spec);
        if !is_executable(&path) {
            return Err(format!(
                "sidecar '{id}' is missing or not executable at {}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn resolve_enabled_in(ids: &[String], directory: &Path) -> Resolution {
    let mut resolution = Resolution::default();
    let mut seen: Vec<&str> = Vec::new();
    for id in ids {
        if seen.contains(&id.as_str()) {
            continue;
        }
        let Some(spec) = find(id) else {
            continue;
        };
        seen.push(spec.id);
        let path = path_in(directory, spec);
        if is_executable(&path) {
            resolution.available.push(ResolvedSidecar { spec, path });
        } else {
            resolution.warnings.push(format!(
                "configured sidecar '{id}' is missing or not executable at {}",
                path.display()
            ));
        }
    }
    resolution
}

pub fn prompt_section(available: &[ResolvedSidecar]) -> String {
    if available.is_empty() {
        return String::new();
    }
    let mut section = String::from(
        "Configured sidecar commands (invoke through bash; run with --help for usage):",
    );
    for sidecar in available {
        section.push_str(&format!(
            "\n- {}: {} — {}",
            sidecar.spec.id,
            sidecar.path.display(),
            sidecar.spec.description
        ));
    }
    section
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_paths_are_siblings_with_exe_suffix() {
        let dir = Path::new("/opt/turnip/bin");
        let spec = find("mcp").unwrap();
        assert_eq!(
            path_in(dir, spec),
            dir.join(format!("turnip-mcp{}", std::env::consts::EXE_SUFFIX))
        );
        assert!(is_known("mcp"));
        assert!(!is_known("nope"));
    }

    #[test]
    fn resolution_requires_an_executable_sibling() {
        let dir =
            std::env::temp_dir().join(format!("turnip-sidecar-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let spec = find("mcp").unwrap();
        let path = path_in(&dir, spec);
        let ids = vec!["mcp".to_string()];

        let missing = resolve_enabled_in(&ids, &dir);
        assert!(missing.available.is_empty());
        assert_eq!(missing.warnings.len(), 1);
        assert!(verify_selected_in(&ids, &dir).is_err());

        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        assert!(verify_selected_in(&ids, &dir).is_ok());
        let found = resolve_enabled_in(&ids, &dir);
        assert_eq!(found.available.len(), 1);
        assert!(found.warnings.is_empty());
        assert!(prompt_section(&found.available).contains("turnip-mcp"));

        std::fs::remove_dir_all(&dir).ok();
    }
}
