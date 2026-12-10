//! `archee`: the Archee Studio command line: sign in, and serve a folder to the agent.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "this crate is the executable boundary"
)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "a test asserts by panicking, also in its helpers and async tests"
    )
)]

mod api;
mod cli;
mod connect;
mod journal;
mod login_poll;
mod models;
mod operations;
mod output;
mod paths;
mod platform;
mod rfc3339;
mod state;
mod toolchain;
mod update;
mod users;
mod worker;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::{Cli, Command, OutpostAction};
use crate::output::{CliError, EXIT_USAGE, emit_error};

async fn dispatch(cli: &Cli) -> Result<(), CliError> {
    let Some(command) = &cli.command else {
        return users::home(cli);
    };
    if std::env::var_os(operations::ON_COMPUTER_ENV).is_some() {
        return Err(CliError::new(
            "on_computer",
            "`archee` is not available to commands Archee runs on this computer",
        )
        .exit(EXIT_USAGE));
    }
    users::dispatch(cli, command).await
}

const SKILL: &str = "Archee CLI for agents\n\nSign in once with `archee login`, then serve one folder with `archee connect FOLDER`. Use `archee whoami` to check the account and `archee logout` to remove the saved sign-in. Secrets come only from ARCHEE_TOKEN and ARCHEE_URL, never command-line flags. The client never runs the agent; valuable permissions are enforced by the server.\n";

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.skill {
        print!("{SKILL}");
        return ExitCode::SUCCESS;
    }
    // Bare `archee` prints a read-only view; it never needs the async runtime.
    if cli.command.is_none() {
        return match users::home(&cli) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                emit_error(cli.output_format(), &error);
                ExitCode::from(error.exit)
            }
        };
    }
    // `connect` serves for the session's life and spawns heartbeat tasks, so it keeps the
    // multi-thread runtime; every other command is a short sequential exchange.
    let mut builder = if matches!(
        &cli.command,
        Some(
            Command::Connect { .. }
                | Command::Outpost {
                    action: OutpostAction::Serve { .. }
                }
        )
    ) {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    let runtime = match builder.enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            emit_error(
                cli.output_format(),
                &CliError::io("could not start", &error),
            );
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(dispatch(&cli)) {
        Ok(()) => {
            // Detached readers must not hold the process open.
            runtime.shutdown_background();
            ExitCode::SUCCESS
        }
        Err(error) => {
            emit_error(cli.output_format(), &error);
            runtime.shutdown_background();
            ExitCode::from(error.exit)
        }
    }
}
