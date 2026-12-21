use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// Command-line interface for the standalone MCP client.
#[derive(Debug, Parser)]
#[command(
    name = "turnip-mcp",
    version,
    about = "Standalone stdio MCP client for turnip sidecar workflows"
)]
pub struct Cli {
    /// Path to the MCP server configuration file.
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Per-request timeout in seconds.
    #[arg(long, global = true, default_value_t = 60, value_name = "SECONDS")]
    pub timeout: u64,

    /// Pretty-print JSON output.
    #[arg(long, global = true)]
    pub pretty: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List configured servers and their tools as JSON.
    List {
        /// Limit the listing to one configured server.
        server: Option<String>,
    },
    /// Show one tool's MCP definition as JSON.
    Describe {
        /// Configured server name.
        server: String,
        /// Tool name advertised by the server.
        tool: String,
    },
    /// Call a tool and print its MCP result as JSON.
    Call {
        /// Configured server name.
        server: String,
        /// Tool name advertised by the server.
        tool: String,
        /// Tool arguments as a JSON object.
        #[arg(long, conflicts_with = "args_file")]
        args: Option<String>,
        /// Read tool arguments as JSON from a file, or "-" for stdin.
        #[arg(long, conflicts_with = "args", value_name = "PATH")]
        args_file: Option<PathBuf>,
    },
}
