//! OAuth credential storage for subscription providers.
//!
//! Credentials live in a JSON object keyed by provider id under turnip's
//! state directory (mode 0600). The schema mirrors omp's `auth.json` entries
//! closely enough to inspect or reuse tokens by hand.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{CoreError, Result};

fn default_credential_type() -> String {
    "oauth".into()
}

/// A stored OAuth credential. `expires` is milliseconds since the Unix epoch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthCredential {
    #[serde(rename = "type", default = "default_credential_type")]
    pub kind: String,
    /// Long-lived token used to mint fresh access tokens.
    pub refresh: String,
    /// Current access token used for API requests.
    pub access: String,
    pub expires: i64,
    #[serde(
        default,
        rename = "enterpriseUrl",
        skip_serializing_if = "Option::is_none"
    )]
    pub enterprise_url: Option<String>,
}

impl OAuthCredential {
    pub fn oauth(
        refresh: impl Into<String>,
        access: impl Into<String>,
        expires: i64,
        enterprise_url: Option<String>,
    ) -> Self {
        OAuthCredential {
            kind: default_credential_type(),
            refresh: refresh.into(),
            access: access.into(),
            expires,
            enterprise_url,
        }
    }
}

/// Path of the credential file. `TURNIP_AUTH_FILE` overrides the default
/// state-directory location.
pub fn credential_path() -> PathBuf {
    if let Some(path) = std::env::var_os("TURNIP_AUTH_FILE") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    crate::config::state_dir()
        .map(|dir| dir.join("auth.json"))
        .unwrap_or_else(|| PathBuf::from("auth.json"))
}

/// Read one provider's credential from `path`, or None when absent or
/// malformed.
pub fn read_credential(path: &Path, provider_id: &str) -> Option<OAuthCredential> {
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let entry = value.get(provider_id)?.clone();
    serde_json::from_value(entry).ok()
}

/// Insert or replace one provider's credential, preserving other entries.
pub fn write_credential(path: &Path, provider_id: &str, credential: &OAuthCredential) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            crate::private::ensure_private_dir(parent)?;
        }
    }
    let mut map = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    map.insert(
        provider_id.to_string(),
        serde_json::to_value(credential)?,
    );
    write_private_json(path, &Value::Object(map))
}

/// Remove one provider's credential, preserving other entries. Returns
/// whether an entry was removed. Deletes the file when it becomes empty.
pub fn remove_credential(path: &Path, provider_id: &str) -> Result<bool> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(CoreError::message(format!(
                "cannot read credentials: {error}"
            )))
        }
    };
    let mut map = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .ok_or_else(|| {
            CoreError::message("credentials file could not be parsed; refusing to modify it")
        })?;
    if map.remove(provider_id).is_none() {
        return Ok(false);
    }
    if map.is_empty() {
        fs::remove_file(path)
            .map_err(|error| CoreError::message(format!("cannot remove credentials: {error}")))?;
    } else {
        write_private_json(path, &Value::Object(map))?;
    }
    Ok(true)
}

fn write_private_json(path: &Path, value: &Value) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let temp = match parent {
        Some(parent) => parent.join(format!(
            ".{}.{}.tmp",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "auth.json".into()),
            std::process::id()
        )),
        None => path.with_extension(format!("tmp.{}", std::process::id())),
    };
    let bytes = serde_json::to_vec_pretty(value)?;
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .map_err(|error| CoreError::message(format!("cannot write credentials: {error}")))?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all().ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&temp, path)
        .map_err(|error| CoreError::message(format!("cannot replace credentials: {error}")))?;
    Ok(())
}

/// Parse the credential map without type information (useful for tests and
/// future providers that store api-key entries in the same file).
pub fn read_map(path: &Path) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    let Some(Value::Object(object)) = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return out;
    };
    let map: Map<String, Value> = object;
    for (key, value) in map {
        out.insert(key, value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_credentials_privately_and_preserves_other_entries() {
        let dir = std::env::temp_dir().join(format!(
            "turnip-auth-test-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join("auth.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, r#"{"other":{"type":"api_key","key":"secret"}}"#).unwrap();

        let cred = OAuthCredential::oauth("refresh", "access", 1234, Some("ghe.example".into()));
        write_credential(&path, "github-copilot", &cred).unwrap();

        let loaded = read_credential(&path, "github-copilot").unwrap();
        assert_eq!(loaded.access, "access");
        assert_eq!(loaded.refresh, "refresh");
        assert_eq!(loaded.expires, 1234);
        assert_eq!(loaded.enterprise_url.as_deref(), Some("ghe.example"));
        let map = read_map(&path);
        assert_eq!(map["other"]["key"], "secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reads_omp_style_entries_with_extra_fields() {
        let dir = std::env::temp_dir().join(format!(
            "turnip-auth-test-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join("auth.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &path,
            r#"{"github-copilot":{"type":"oauth","refresh":"r","access":"a","expires":42,"availableModelIds":["m"]}}"#,
        )
        .unwrap();
        let loaded = read_credential(&path, "github-copilot").unwrap();
        assert_eq!(loaded.refresh, "r");
        assert_eq!(loaded.access, "a");
        assert_eq!(loaded.expires, 42);
        assert_eq!(loaded.enterprise_url, None);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn removes_one_credential_and_cleans_up_empty_file() {
        let dir = std::env::temp_dir().join(format!(
            "turnip-auth-test-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join("auth.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, r#"{"other":{"type":"api_key","key":"secret"}}"#).unwrap();
        let cred = OAuthCredential::oauth("refresh", "access", 1234, None);
        write_credential(&path, "github-copilot", &cred).unwrap();
        assert!(remove_credential(&path, "github-copilot").unwrap());
        assert!(read_credential(&path, "github-copilot").is_none());
        assert_eq!(read_map(&path)["other"]["key"], "secret");
        assert!(!remove_credential(&path, "github-copilot").unwrap());
        assert!(remove_credential(&path, "other").unwrap());
        assert!(!path.exists());

        fs::write(&path, "{not json").unwrap();
        assert!(remove_credential(&path, "github-copilot").is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_or_malformed_credentials_are_none() {
        let dir = std::env::temp_dir().join(format!(
            "turnip-auth-test-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join("auth.json");
        assert!(read_credential(&path, "github-copilot").is_none());
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "{not json").unwrap();
        assert!(read_credential(&path, "github-copilot").is_none());
        fs::remove_dir_all(&dir).ok();
    }
}
