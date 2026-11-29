//! The Ferux build tool. Run it with `cargo xtask <command>`.
//!
//! It has no commands yet.

#![forbid(unsafe_code)]

use std::process::ExitCode;

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        None | Some("help" | "-h" | "--help") => {
            println!("Usage: cargo xtask <command>");
            println!();
            println!("There are no commands yet.");
            ExitCode::SUCCESS
        }
        Some(command) => {
            eprintln!("error: unknown command `{command}`");
            ExitCode::FAILURE
        }
    }
}
