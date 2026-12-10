//! The command surface. Parsing only: see `users`, `connect` and `worker` for what runs.

use clap::{Parser, Subcommand};

use crate::output::OutputFormat;

/// The product name users see in help and errors.
pub(crate) const PRODUCT_NAME: &str = "Archee Studio";

#[derive(Debug, Parser)]
#[command(
    name = "archee",
    version,
    disable_help_subcommand = true,
    about = format!("{PRODUCT_NAME} from your terminal: sign in, and let Archee work in a folder on your computer."),
    after_help = "Examples:\n  archee login\n  archee connect .\n  archee whoami\n\nExit codes: 0 ok, 1 failed, 2 usage\nNext: archee connect FOLDER, or archee --skill for the agent guide"
)]
pub(crate) struct Cli {
    /// Machine-readable results and errors (connect status is printed as text).
    #[arg(long, global = true)]
    pub(crate) json: bool,
    /// Print the agent guide for this command line.
    #[arg(long, global = true)]
    pub(crate) skill: bool,
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

impl Cli {
    pub(crate) const fn output_format(&self) -> OutputFormat {
        if self.json {
            OutputFormat::Json
        } else {
            OutputFormat::Text
        }
    }
}

// The order here is the order `--help` shows.
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Sign in with a short code in your browser, or store ARCHEE_TOKEN.
    Login,
    /// Let Archee work in this folder on your computer, until you press Ctrl-C.
    Connect {
        /// The folder to serve.
        #[arg(default_value = ".")]
        folder: String,
        /// The name Archee shows; by default the host and folder.
        #[arg(long)]
        name: Option<String>,
    },
    /// Manage this computer's outpost and its CAD toolchain.
    Outpost {
        #[command(subcommand)]
        action: OutpostAction,
    },
    /// Show who is signed in.
    Whoami,
    /// Remove the saved sign-in and revoke it on the server.
    Logout,
    /// Install the latest release over this one.
    Update,
}

#[derive(Debug, Subcommand)]
pub(crate) enum OutpostAction {
    /// Serve this folder to Archee until you press Ctrl-C.
    Serve {
        /// The folder to serve.
        #[arg(default_value = ".")]
        folder: String,
        /// The name Archee shows; by default the host and folder.
        #[arg(long)]
        name: Option<String>,
    },
    /// Install the agentcad toolchain (CLI, Python package, jj) on this machine.
    Install,
    /// Check that the agentcad toolchain is installed and reachable.
    Doctor,
}
