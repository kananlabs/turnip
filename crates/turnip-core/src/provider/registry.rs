//! The provider registry: shipped provider definitions overridable
//! key-by-key by `providers.<id>` configuration blocks, plus custom
//! config-only providers, availability checks, and autoselection.

use std::time::Duration;

use super::chat::ChatDialect;
use super::copilot::{CopilotOptions, CopilotProvider};
use super::http::{HttpProvider, MetadataApi, ResolvedEndpoint};
use super::messages::MessagesDialect;
use super::{Api, Provider, ProviderDescriptor};
use crate::auth;
use crate::config::{Config, parse_bool};
use crate::transport::HttpTransport;

/// One shipped provider definition: default field values overridable by a
/// matching `providers.<id>` config block.
#[derive(Debug)]
pub struct DefSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub api: Api,
    pub base_url: Option<&'static str>,
    /// Default for the `{port}` placeholder.
    pub port: u16,
    pub api_key_env: Option<&'static str>,
    /// No key needed; probed for availability.
    pub local: bool,
    pub efforts: &'static [&'static str],
    pub reasoning_roundtrip: Option<&'static str>,
    pub reasoning_required: bool,
    pub send_stream_options: bool,
    pub extra_headers: Option<&'static str>,
    pub extra_body: Option<&'static str>,
    pub max_tokens: i64,
    pub metadata_api: MetadataApi,
    pub strict_signatures: bool,
    pub oauth: bool,
    pub unconfigured_reason: Option<&'static str>,
    pub default_model: Option<&'static str>,
}

const fn def(
    id: &'static str,
    display_name: &'static str,
    api: Api,
    base_url: Option<&'static str>,
    api_key_env: Option<&'static str>,
) -> DefSpec {
    DefSpec {
        id,
        display_name,
        api,
        base_url,
        port: 0,
        api_key_env,
        local: false,
        efforts: &[],
        reasoning_roundtrip: None,
        reasoning_required: false,
        send_stream_options: true,
        extra_headers: None,
        extra_body: None,
        max_tokens: 16_384,
        metadata_api: MetadataApi::OpenAi,
        strict_signatures: true,
        oauth: false,
        unconfigured_reason: None,
        default_model: None,
    }
}

/// Shipped defs, user-facing ones first in autoselect priority order.
pub static DEFS: &[DefSpec] = &[
    DefSpec {
        efforts: &["low", "medium", "high"],
        ..def(
            "openai",
            "OpenAI",
            Api::Responses,
            Some("https://api.openai.com/v1"),
            Some("OPENAI_API_KEY"),
        )
    },
    DefSpec {
        api: Api::Messages,
        efforts: &["minimal", "low", "medium", "high", "xhigh"],
        metadata_api: MetadataApi::Anthropic,
        ..def(
            "anthropic",
            "Anthropic",
            Api::Messages,
            Some("https://api.anthropic.com/v1"),
            Some("ANTHROPIC_API_KEY"),
        )
    },
    DefSpec {
        oauth: true,
        base_url: Some("https://api.individual.githubcopilot.com"),
        ..def(
            "github-copilot",
            "GitHub Copilot",
            Api::ChatCompletions,
            Some("https://api.individual.githubcopilot.com"),
            Some("COPILOT_GITHUB_TOKEN"),
        )
    },
    DefSpec {
        extra_headers: Some(
            r#"{"X-Title": "turnip", "HTTP-Referer": "https://github.com/kananlabs/turnip"}"#,
        ),
        efforts: &["minimal", "low", "medium", "high", "xhigh", "max"],
        ..def(
            "openrouter",
            "OpenRouter",
            Api::ChatCompletions,
            Some("https://openrouter.ai/api/v1"),
            Some("OPENROUTER_API_KEY"),
        )
    },
    DefSpec {
        extra_headers: Some(r#"{"x-opencode-client": "turnip"}"#),
        ..def(
            "opencode-zen",
            "OpenCode Zen",
            Api::ChatCompletions,
            Some("https://opencode.ai/zen/v1"),
            Some("OPENCODE_API_KEY"),
        )
    },
    DefSpec {
        extra_headers: Some(r#"{"x-opencode-client": "turnip"}"#),
        ..def(
            "opencode-go",
            "OpenCode Go",
            Api::ChatCompletions,
            Some("https://opencode.ai/zen/go/v1"),
            Some("OPENCODE_API_KEY"),
        )
    },
    DefSpec {
        reasoning_roundtrip: Some("reasoning_content"),
        reasoning_required: true,
        ..def(
            "deepseek",
            "DeepSeek",
            Api::ChatCompletions,
            Some("https://api.deepseek.com"),
            Some("DEEPSEEK_API_KEY"),
        )
    },
    DefSpec {
        display_name: "llama.cpp",
        base_url: Some("http://127.0.0.1:{port}/v1"),
        port: 8080,
        local: true,
        reasoning_roundtrip: Some("reasoning_content"),
        send_stream_options: false,
        unconfigured_reason: Some("llama-server is not reachable"),
        ..def("llamacpp", "llama.cpp", Api::ChatCompletions, None, None)
    },
    DefSpec {
        base_url: Some("http://127.0.0.1:{port}/v1"),
        port: 11434,
        local: true,
        reasoning_roundtrip: Some("reasoning"),
        send_stream_options: false,
        unconfigured_reason: Some("ollama is not running"),
        ..def("ollama", "Ollama", Api::ChatCompletions, None, None)
    },
    DefSpec {
        api: Api::ChatCompletions,
        unconfigured_reason: Some("TURNIP_OPENAI_BASE_URL not set"),
        ..def(
            "openai-compatible",
            "OpenAI-compatible",
            Api::ChatCompletions,
            None,
            Some("OPENAI_API_KEY"),
        )
    },
    DefSpec {
        api: Api::Messages,
        strict_signatures: false,
        unconfigured_reason: Some("TURNIP_ANTHROPIC_BASE_URL not set"),
        ..def(
            "anthropic-compatible",
            "Anthropic-compatible",
            Api::Messages,
            None,
            Some("TURNIP_ANTHROPIC_API_KEY"),
        )
    },
];

fn find_shipped(id: &str) -> Option<&'static DefSpec> {
    DEFS.iter().find(|d| d.id == id)
}

fn provider_leaf(config: &Config, id: &str, leaf: &str) -> Option<String> {
    config.str(&format!("providers.{id}.{leaf}"))
}

fn default_api_key_env(id: &str) -> String {
    find_shipped(id)
        .and_then(|spec| spec.api_key_env)
        .map(String::from)
        .unwrap_or_else(|| id.to_ascii_uppercase().replace('-', "_"))
}

fn is_local_url(url: &str) -> bool {
    url.starts_with("http://127.0.0.1") || url.starts_with("http://localhost")
}

/// Resolve a descriptor for every user-facing provider: shipped defs plus
/// config-defined ones, in autoselect order.
pub fn descriptors(config: &Config) -> Vec<ProviderDescriptor> {
    let mut list: Vec<ProviderDescriptor> = DEFS
        .iter()
        .map(|spec| descriptor_of(config, spec))
        .collect();
    // Config-only providers, in config order, after the shipped ones.
    for name in config.object_keys("providers") {
        if find_shipped(&name).is_some() {
            continue;
        }
        let api = match provider_leaf(config, &name, "api").as_deref() {
            Some("messages") | Some("anthropic-messages") => Api::Messages,
            Some("responses") | Some("openai-responses") => Api::Responses,
            _ => Api::ChatCompletions,
        };
        let base_url = provider_leaf(config, &name, "base_url");
        let local = provider_leaf(config, &name, "api_key").is_none()
            && base_url.as_deref().is_some_and(is_local_url);
        let unconfigured_reason = base_url
            .is_none()
            .then(|| "no base_url configured".to_string());
        list.push(ProviderDescriptor {
            display_name: provider_leaf(config, &name, "display_name")
                .unwrap_or_else(|| name.clone()),
            api,
            base_url,
            api_key_env: Some(default_api_key_env(&name)),
            local,
            unconfigured_reason,
            ..ProviderDescriptor {
                id: name,
                ..Default::default()
            }
        });
    }
    list
}

fn descriptor_of(config: &Config, spec: &DefSpec) -> ProviderDescriptor {
    let base_url = provider_leaf(config, spec.id, "base_url").or_else(|| {
        spec.base_url.map(|url| {
            if url.contains("{port}") {
                let port = provider_leaf(config, spec.id, "port")
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(if spec.port != 0 { spec.port } else { 8080 });
                url.replace("{port}", &port.to_string())
            } else {
                url.to_string()
            }
        })
    });
    let unconfigured_reason = if base_url.is_some() {
        None
    } else {
        spec.unconfigured_reason.map(String::from)
    };
    ProviderDescriptor {
        id: spec.id.to_string(),
        display_name: provider_leaf(config, spec.id, "display_name")
            .unwrap_or_else(|| spec.display_name.to_string()),
        api: match provider_leaf(config, spec.id, "api").as_deref() {
            Some("messages") | Some("anthropic-messages") => Api::Messages,
            Some("responses") | Some("openai-responses") => Api::Responses,
            Some("chat") | Some("completions") | Some("openai-completions") => Api::ChatCompletions,
            _ => spec.api,
        },
        base_url,
        api_key_env: spec.api_key_env.map(String::from),
        local: spec.local,
        oauth: spec.oauth,
        unconfigured_reason,
    }
}

/// Look up a descriptor by id (shipped names take precedence).
pub fn find(config: &Config, id: &str) -> Option<ProviderDescriptor> {
    if let Some(spec) = find_shipped(id) {
        return Some(descriptor_of(config, spec));
    }
    descriptors(config).into_iter().find(|d| d.id == id)
}

/// Build a usable provider for `descriptor`, or None when configuration is
/// insufficient (no base URL).
pub fn build(
    config: &Config,
    descriptor: &ProviderDescriptor,
    transport: HttpTransport,
) -> Option<Box<dyn Provider>> {
    let id = &descriptor.id;
    let spec = find_shipped(id);
    let base_url = descriptor.base_url.clone()?;

    // API key: config block, then the provider's environment variable.
    let api_key = provider_leaf(config, id, "api_key").or_else(|| {
        api_key_from_env(
            descriptor
                .api_key_env
                .as_deref()
                .unwrap_or(&default_api_key_env(id)),
        )
    });

    let api = descriptor.api;
    let efforts: Vec<String> = spec
        .map(|s| s.efforts.iter().map(|e| e.to_string()).collect())
        .unwrap_or_default();
    let max_tokens = provider_leaf(config, id, "max_tokens")
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| spec.map(|s| s.max_tokens).unwrap_or(16_384));

    if descriptor.oauth {
        let token = match api_key {
            Some(key) => CopilotProvider::static_token(key),
            None => CopilotProvider::oauth_token(auth::credential_path()),
        };
        let options = CopilotOptions {
            id: id.clone(),
            display_name: descriptor.display_name.clone(),
            base_url_override: provider_leaf(config, id, "base_url"),
            extra_headers: provider_leaf(config, id, "extra_headers")
                .or_else(|| spec.and_then(|s| s.extra_headers).map(String::from)),
            extra_body: provider_leaf(config, id, "extra_body")
                .or_else(|| spec.and_then(|s| s.extra_body).map(String::from)),
            max_tokens,
            default_model: provider_leaf(config, id, "model")
                .or_else(|| spec.and_then(|s| s.default_model.map(String::from))),
        };
        return Some(Box::new(CopilotProvider::new(transport, token, options)));
    }

    let endpoint = ResolvedEndpoint {
        id: id.clone(),
        display_name: descriptor.display_name.clone(),
        api,
        base_url,
        api_key,
        local: descriptor.local,
        default_model: provider_leaf(config, id, "model")
            .or_else(|| spec.and_then(|s| s.default_model.map(String::from))),
        efforts,
        chat: ChatDialect {
            reasoning_roundtrip: spec
                .and_then(|s| s.reasoning_roundtrip)
                .map(String::from)
                .or_else(|| provider_leaf(config, id, "reasoning_roundtrip")),
            send_stream_options: spec.map(|s| s.send_stream_options).unwrap_or(true),
            reasoning_required: provider_leaf(config, id, "reasoning_required")
                .as_deref()
                .and_then(parse_bool)
                .unwrap_or_else(|| spec.map(|s| s.reasoning_required).unwrap_or(false)),
        },
        messages: MessagesDialect {
            max_tokens,
            strict_signatures: provider_leaf(config, id, "strict_signatures")
                .as_deref()
                .and_then(parse_bool)
                .unwrap_or_else(|| spec.map(|s| s.strict_signatures).unwrap_or(true)),
        },
        extra_headers: provider_leaf(config, id, "extra_headers")
            .or_else(|| spec.and_then(|s| s.extra_headers).map(String::from)),
        extra_body: provider_leaf(config, id, "extra_body")
            .or_else(|| spec.and_then(|s| s.extra_body).map(String::from)),
        metadata_api: match provider_leaf(config, id, "metadata_api").as_deref() {
            Some("anthropic") => MetadataApi::Anthropic,
            Some("openai") => MetadataApi::OpenAi,
            _ => spec.map(|s| s.metadata_api).unwrap_or(match api {
                Api::Messages => MetadataApi::Anthropic,
                Api::ChatCompletions | Api::Responses => MetadataApi::OpenAi,
            }),
        },
    };
    Some(Box::new(HttpProvider::new(endpoint, transport)))
}

/// Read an API key from the environment. The `TURNIP_`-prefixed name wins;
/// the bare provider-declared name (e.g. `OPENROUTER_API_KEY`) is accepted
/// as the portable fallback.
fn api_key_from_env(bare: &str) -> Option<String> {
    for name in [format!("TURNIP_{bare}"), bare.to_string()] {
        if let Ok(value) = std::env::var(&name)
            && !value.is_empty()
        {
            return Some(value);
        }
    }
    None
}

/// A warning when an API key is being read from the bare provider-declared
/// env var rather than the `TURNIP_`-prefixed one or a config block, so the
/// selection stays explicit. None when nothing is worth reporting.
pub fn bare_api_key_warning(config: &Config, descriptor: &ProviderDescriptor) -> Option<String> {
    let env = descriptor.api_key_env.as_deref()?;
    if provider_leaf(config, &descriptor.id, "api_key").is_some() {
        return None;
    }
    let prefixed = format!("TURNIP_{env}");
    if std::env::var(&prefixed).is_ok_and(|v| !v.is_empty()) {
        return None;
    }
    if std::env::var(env).is_ok_and(|v| !v.is_empty()) {
        return Some(format!("using {env}; set {prefixed} to be explicit"));
    }
    None
}

/// Whether a provider is usable right now. `Err(reason)` explains why not.
/// Local servers are probed with a short request; keyed providers are
/// available whenever their key is set.
pub fn availability(
    config: &Config,
    descriptor: &ProviderDescriptor,
    transport: &HttpTransport,
) -> Result<(), String> {
    let Some(base_url) = &descriptor.base_url else {
        return Err(descriptor
            .unconfigured_reason
            .clone()
            .unwrap_or_else(|| "no base_url configured".into()));
    };
    if descriptor.oauth {
        let has_key = provider_leaf(config, &descriptor.id, "api_key").is_some()
            || descriptor
                .api_key_env
                .as_deref()
                .is_some_and(|env| api_key_from_env(env).is_some());
        let has_credential =
            auth::read_credential(&auth::credential_path(), &descriptor.id).is_some();
        if has_key || has_credential {
            return Ok(());
        }
        let env = descriptor
            .api_key_env
            .as_deref()
            .unwrap_or("COPILOT_GITHUB_TOKEN");
        return Err(format!(
            "not logged in — run `turnip login {}` or set {env}",
            descriptor.id
        ));
    }
    if descriptor.local {
        let url = format!("{base_url}/models");
        let mut headers = std::collections::BTreeMap::new();
        if let Some(env) = &descriptor.api_key_env
            && let Some(key) = api_key_from_env(env)
        {
            headers.insert("Authorization".into(), format!("Bearer {key}"));
        }
        let probe = transport.request("GET", &url, &headers, None, Some(Duration::from_secs(2)));
        if probe.is_err() {
            return Err(format!("{} is not reachable", descriptor.display_name));
        }
        return Ok(());
    }
    match &descriptor.api_key_env {
        Some(env) => {
            let var = format!("TURNIP_{env}");
            if api_key_from_env(env).is_some()
                || provider_leaf(config, &descriptor.id, "api_key").is_some()
            {
                Ok(())
            } else {
                Err(format!("{var} (or {env}) is not set"))
            }
        }
        None => {
            if provider_leaf(config, &descriptor.id, "api_key").is_some() {
                Ok(())
            } else {
                Err(format!("providers.{}.api_key is not set", descriptor.id))
            }
        }
    }
}

/// The highest-priority available provider, or None when nothing is
/// configured. Returns the descriptor so callers can report what won.
pub fn autoselect(
    config: &Config,
    transport: &HttpTransport,
) -> Option<(ProviderDescriptor, Box<dyn Provider>)> {
    for descriptor in descriptors(config) {
        if availability(config, &descriptor, transport).is_ok()
            && let Some(provider) = build(config, &descriptor, transport.clone())
        {
            return Some((descriptor, provider));
        }
    }
    None
}

/// Transport from configuration (`http.*` settings).
pub fn transport_from_config(config: &Config) -> HttpTransport {
    HttpTransport::new(crate::transport::RetryPolicy {
        max_retries: config.int_or("http.max_retries", 4) as u32,
        retry_base_ms: config.duration_ms_or("http.retry_base", 1000) as u64,
        idle_timeout_ms: config.duration_ms_or("http.idle_timeout", 600_000) as u64,
    })
    .with_transcript(config.str("transcript").map(std::path::PathBuf::from))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openrouter_advertises_reasoning_efforts() {
        let mut config = Config::default();
        config.set_run("effort", Some("high"));
        let descriptor = find(&config, "openrouter").unwrap();
        let transport = transport_from_config(&config);
        let provider = build(&config, &descriptor, transport).unwrap();
        assert_eq!(
            provider.list_efforts("openai/gpt-5"),
            vec!["minimal", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            crate::agent::resolve_effort(provider.as_ref(), &config, Some("openai/gpt-5"))
                .as_deref(),
            Some("high")
        );
        config.set_run("effort", Some("none"));
        assert_eq!(
            crate::agent::resolve_effort(provider.as_ref(), &config, Some("openai/gpt-5")),
            None
        );
    }
}
