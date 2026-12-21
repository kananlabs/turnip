//! turnip: a minimalist, terminal-native coding agent.

mod bootstrap;
mod oneshot;
mod repl;
mod settings_editor;
mod term;

use std::io::{self, Write};

use clap::{Parser, Subcommand};
use turnip_core::session;

use bootstrap::{App, Selection};

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Edit configuration settings in the terminal UI
    Edit,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Edit configuration settings
    Config {
        #[command(subcommand)]
        command: Option<ConfigCommand>,
    },
    /// Log in to a subscription provider
    Login {
        /// Provider id (default: github-copilot)
        #[arg(default_value = "github-copilot")]
        provider: String,
        /// GitHub Enterprise URL/domain (default: github.com)
        #[arg(long)]
        enterprise: Option<String>,
    },
    /// Log out from a subscription provider
    Logout {
        /// Provider id (default: github-copilot)
        #[arg(default_value = "github-copilot")]
        provider: String,
    },
}

#[derive(Debug, Parser)]
#[command(
    name = "turnip",
    version,
    about = "A minimalist, terminal-native coding agent",
    disable_help_subcommand = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Run one prompt non-interactively and exit
    #[arg(short, long, value_name = "PROMPT")]
    prompt: Option<String>,

    /// Provider id (openai, anthropic, openrouter, deepseek, llamacpp, ollama, ...)
    #[arg(long)]
    provider: Option<String>,

    /// Model id
    #[arg(long)]
    model: Option<String>,

    /// Reasoning effort level
    #[arg(long)]
    effort: Option<String>,

    /// Resume the newest recorded session for this directory
    #[arg(short, long, conflicts_with_all = ["resume", "fork"])]
    r#continue: bool,

    /// Resume a specific session file
    #[arg(short, long, value_name = "PATH", conflicts_with_all = ["continue", "fork"])]
    resume: Option<String>,

    /// Branch from a session file into a new one instead of continuing it
    #[arg(long, value_name = "PATH", conflicts_with_all = ["continue", "resume"])]
    fork: Option<String>,

    /// List recorded sessions for this directory
    #[arg(long)]
    list_sessions: bool,

    /// One-shot: print the conversation as JSONL records on stdout
    #[arg(long, requires = "prompt")]
    json: bool,

    /// Send only user content; advertise no tools
    #[arg(long)]
    raw: bool,

    /// Fresh context: skip AGENTS.md
    #[arg(long)]
    bare: bool,

    /// Disable session recording for this run
    #[arg(long)]
    no_session: bool,
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    match &cli.command {
        Some(Command::Login {
            provider,
            enterprise,
        }) => return login(provider, enterprise.as_deref()),
        Some(Command::Logout { provider }) => return logout(provider),
        Some(Command::Config { command }) => match command {
            Some(ConfigCommand::Edit) | None => return config_edit(),
        },
        None => {}
    }
    if cli.list_sessions {
        return list_sessions();
    }

    let selection = Selection {
        provider: cli.provider.clone(),
        model: cli.model.clone(),
        effort: cli.effort.clone(),
    };
    let mut app = match App::bootstrap(&selection, cli.json, cli.raw, cli.no_session) {
        Ok(app) => app,
        Err(error) => {
            eprintln!("turnip: {error}");
            return std::process::ExitCode::from(1);
        }
    };
    if cli.bare {
        app.config.set_run("no_agents_md", Some("on"));
    }

    // Session selection: --resume, --fork, --continue.
    let session_path: Option<std::path::PathBuf> = if let Some(path) = &cli.resume {
        Some(std::path::PathBuf::from(path))
    } else if let Some(path) = &cli.fork {
        Some(std::path::PathBuf::from(path))
    } else if cli.r#continue {
        match app.newest_session() {
            Some(path) => Some(path),
            None => {
                eprintln!("turnip: no recorded sessions for this directory; starting a fresh one");
                None
            }
        }
    } else {
        None
    };
    if let Some(path) = session_path {
        if let Err(error) = app.load_session(&path) {
            eprintln!("turnip: {error}");
            return std::process::ExitCode::from(1);
        }
        if let Some(source) = &cli.fork {
            // Branch: write the loaded items into a fresh file and continue
            // recording there.
            let loaded = app.loaded.as_ref().expect("loaded above");
            let mut meta = loaded.meta.clone();
            if let Some(provider) = app
                .provider_descriptor
                .as_ref()
                .map(|descriptor| descriptor.id.clone())
                .or_else(|| loaded.meta.provider.clone())
            {
                meta.provider = Some(provider);
            }
            match session::fork_file(
                std::path::Path::new(source),
                &loaded.items,
                &loaded.retired,
                loaded.worked_ms,
                &meta,
            ) {
                Ok(forked) => {
                    if let Err(error) = app.load_session(&forked) {
                        eprintln!("turnip: {error}");
                        return std::process::ExitCode::from(1);
                    }
                }
                Err(error) => {
                    eprintln!("turnip: {error}");
                    return std::process::ExitCode::from(1);
                }
            }
        }
        app.adopt_loaded();
    }

    // Interactive or one-shot.
    let interactive = cli.prompt.is_none();
    if interactive {
        match repl::Repl::start(app) {
            Ok(repl) => std::process::ExitCode::from(repl.run() as u8),
            Err(error) => {
                eprintln!("turnip: {error}");
                std::process::ExitCode::from(1)
            }
        }
    } else {
        let prompt = match cli.prompt {
            Some(prompt) => prompt,
            None => return std::process::ExitCode::from(1),
        };
        std::process::ExitCode::from(oneshot::run(&mut app, prompt) as u8)
    }
}

/// `turnip config [edit]`: edit configuration settings in the TUI editor.
fn config_edit() -> std::process::ExitCode {
    let mut config = turnip_core::Config::load();
    for warning in &config.warnings {
        eprintln!("warning: {warning}");
    }
    config.warnings.clear();
    let outcome = {
        let mut terminal = match term::Terminal::new() {
            Ok(terminal) => terminal,
            Err(error) => {
                eprintln!("turnip: cannot enter raw mode: {error}");
                return std::process::ExitCode::from(1);
            }
        };
        settings_editor::run(&mut terminal, &mut config)
    };
    match outcome {
        Ok(outcome) => {
            if outcome.changed.is_empty() {
                println!("no settings changed");
            } else {
                for key in outcome.changed {
                    println!("saved: {key}");
                }
            }
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("turnip: {error}");
            std::process::ExitCode::from(1)
        }
    }
}

/// `turnip login`: authenticate a subscription provider.
fn login(provider: &str, enterprise: Option<&str>) -> std::process::ExitCode {
    if provider != "github-copilot" {
        eprintln!("turnip: unknown login provider '{provider}' (supported: github-copilot)");
        return std::process::ExitCode::from(1);
    }
    let config = turnip_core::Config::load();
    let transport = turnip_core::provider::registry::transport_from_config(&config);
    let enterprise = match enterprise {
        Some(domain) => domain.to_string(),
        None => {
            print!("GitHub Enterprise URL/domain (blank for github.com): ");
            let _ = io::stdout().flush();
            let mut line = String::new();
            if io::stdin().read_line(&mut line).is_err() {
                eprintln!("turnip: cannot read from stdin");
                return std::process::ExitCode::from(1);
            }
            line.trim().to_string()
        }
    };
    let mut notify = |message: &str| println!("{message}");
    match turnip_core::provider::copilot::login(
        &transport,
        (!enterprise.is_empty()).then_some(enterprise.as_str()),
        &mut notify,
    ) {
        Ok(credential) => {
            let path = turnip_core::auth::credential_path();
            match turnip_core::auth::write_credential(&path, "github-copilot", &credential) {
                Ok(()) => {
                    println!(
                        "Logged in to GitHub Copilot; credentials saved to {}",
                        path.display()
                    );
                    std::process::ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("turnip: {error}");
                    std::process::ExitCode::from(1)
                }
            }
        }
        Err(error) => {
            eprintln!("turnip: {error}");
            std::process::ExitCode::from(1)
        }
    }
}

/// `turnip logout`: remove a saved subscription credential.
fn logout(provider: &str) -> std::process::ExitCode {
    if provider != "github-copilot" {
        eprintln!("turnip: unknown logout provider '{provider}' (supported: github-copilot)");
        return std::process::ExitCode::from(1);
    }
    let path = turnip_core::auth::credential_path();
    match turnip_core::auth::remove_credential(&path, provider) {
        Ok(true) => {
            println!(
                "Logged out of GitHub Copilot; credentials removed from {}",
                path.display()
            );
            std::process::ExitCode::SUCCESS
        }
        Ok(false) => {
            println!("Not logged in to GitHub Copilot");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("turnip: {error}");
            std::process::ExitCode::from(1)
        }
    }
}

/// `--list-sessions`: print this directory's sessions with their first prompt.
fn list_sessions() -> std::process::ExitCode {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut entries = session::list(&cwd);
    if entries.is_empty() {
        println!("no recorded sessions for {}", cwd.display());
        return std::process::ExitCode::SUCCESS;
    }
    for entry in &mut entries {
        session::label_read(entry, 60);
        let prompt = entry
            .label
            .prompt
            .clone()
            .unwrap_or_else(|| "(no prompt recorded)".into());
        let model = entry.label.model.clone().unwrap_or_default();
        let provider = entry.label.provider.clone().unwrap_or_default();
        println!(
            "{}  {:<14} {:<28} {}",
            session::format_mtime(entry.mtime_secs),
            provider,
            model,
            prompt
        );
    }
    let newest = entries.first().map(|e| e.path.clone()).unwrap_or_default();
    println!("resume with: turnip --resume {}", newest.display());
    std::process::ExitCode::SUCCESS
}
