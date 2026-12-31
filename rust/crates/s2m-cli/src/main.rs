//! Entry point for the `session2memory` binary.

use std::process::ExitCode;

use clap::Parser;
use s2m_cli::cli::Cli;
use s2m_cli::commands::dispatch;
use s2m_core::envfile::load_env_file_into_process;

fn main() -> ExitCode {
    if let Some(note) = load_env_file_into_process() {
        eprintln!("{note}");
    }
    let cli = Cli::parse();
    match dispatch(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if !err.message.is_empty() {
                if err.stdout {
                    println!("{}", err.message);
                } else {
                    eprintln!("{}", err.message);
                }
            }
            let code = u8::try_from(err.code.clamp(0, 255)).unwrap_or(1);
            ExitCode::from(code)
        }
    }
}
