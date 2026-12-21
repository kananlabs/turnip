use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    let cli = turnip_mcp::cli::Cli::parse();
    match turnip_mcp::run(cli) {
        Ok(code) => ExitCode::from(code as u8),
        Err(error) => {
            eprintln!("turnip-mcp: {error}");
            ExitCode::from(1)
        }
    }
}
