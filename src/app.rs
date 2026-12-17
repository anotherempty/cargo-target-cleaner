use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand};

use crate::cleanup::{CleanMode, Manual, PathOptions};
use crate::error::Error;
use crate::shell::ShellKind;
use crate::shim::CargoShim;

#[derive(Parser)]
#[command(
    name = "cargo-target-cleaner",
    version,
    about = "Inspect and clean Cargo targets manually or before builds"
)]
pub struct App {
    #[command(subcommand)]
    command: Option<CliCommand>,
}

impl App {
    pub fn run() -> ExitCode {
        let app = if CargoShim::invoked() {
            Self {
                command: Some(CliCommand::Exec {
                    args: std::env::args_os().skip(1).collect(),
                }),
            }
        } else {
            Self::parse()
        };
        let _guard = if app.command.is_some() {
            tracing::subscriber::set_default(crate::diagnostics::Diagnostics::subscriber(false))
        } else {
            tracing::subscriber::set_default(crate::diagnostics::Diagnostics::stderr())
        };
        match app.execute() {
            Ok(code) => code,
            Err(error) => {
                tracing::error!("cargo-target-cleaner: {error}");
                ExitCode::FAILURE
            }
        }
    }

    fn execute(self) -> Result<ExitCode, Error> {
        match self.command {
            Some(CliCommand::Init { shell }) => Self::print(&ShellKind::setup(shell)?),
            Some(CliCommand::Uninstall { shell }) => Self::print(&ShellKind::remove(shell)?),
            Some(CliCommand::List(paths)) => Manual::list(paths),
            Some(CliCommand::Clean { mode, paths }) => Manual::clean(mode, paths),
            Some(CliCommand::ManualWorker) => Manual::worker(),
            Some(CliCommand::Scan { root }) => {
                crate::cleanup::Scan::run(&root)?;
                Ok(ExitCode::SUCCESS)
            }
            Some(CliCommand::Exec { args }) => Self::forward(&args),
            Some(CliCommand::CleanupWorker { args }) => {
                match crate::cleanup::Cleanup::worker(&args) {
                    Ok(()) => {}
                    Err(error @ Error::CleanupCancelled) => {
                        tracing::warn!("cargo-target-cleaner: {error}")
                    }
                    Err(error) => tracing::warn!(
                        "cargo-target-cleaner: {error}; continuing with requested Cargo command"
                    ),
                }
                Ok(ExitCode::SUCCESS)
            }
            None => {
                Self::command().print_help().map_err(Error::Help)?;
                Ok(ExitCode::SUCCESS)
            }
        }
    }

    fn print(text: &str) -> Result<ExitCode, Error> {
        io::stdout()
            .lock()
            .write_all(text.as_bytes())
            .map_err(Error::Output)?;
        Ok(ExitCode::SUCCESS)
    }

    fn forward(args: &[OsString]) -> Result<ExitCode, Error> {
        // Resolve the shim's identity while its executable is still in place.
        let mut command = CargoShim::cargo()?;
        command.args(args);
        if !CargoShim::active()
            && let Err(error) = crate::cleanup::Cleanup::before_command(args)
        {
            tracing::warn!(
                "cargo-target-cleaner: {error}; continuing with requested Cargo command"
            );
        }

        // Replacing this process preserves Cargo's signals, status and streams.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            Err(Error::Forward(command.exec()))
        }

        #[cfg(not(unix))]
        {
            let status = command.status().map_err(Error::Forward)?;
            let code = status.code().ok_or(Error::MissingExitCode)?;
            std::process::exit(code);
        }
    }
}

#[derive(Subcommand)]
enum CliCommand {
    #[command(hide = true)]
    ManualWorker,
    #[command(hide = true)]
    CleanupWorker {
        #[arg(last = true)]
        args: Vec<OsString>,
    },
    /// Install the Cargo shim and configure the selected shell's PATH.
    /// Defaults to the login shell.
    Init {
        #[arg(value_enum)]
        shell: Option<ShellKind>,
    },
    /// Remove PATH setup for one shell or all configured shells and remove the last shim.
    Uninstall {
        #[arg(value_enum)]
        shell: Option<ShellKind>,
    },
    /// Register existing Cargo build directories under a directory or the entire disk.
    Scan {
        #[arg(default_value = std::path::MAIN_SEPARATOR_STR)]
        root: PathBuf,
    },
    /// List registered Cargo targets by size, largest first.
    List(PathOptions),
    /// Select targets interactively or choose a mode. Always ask before cleaning.
    Clean {
        #[arg(value_enum)]
        mode: Option<CleanMode>,
        #[command(flatten)]
        paths: PathOptions,
    },
    /// Run Cargo, checking cleanup thresholds before build commands.
    Exec {
        #[arg(last = true, value_name = "CARGO_ARGS")]
        args: Vec<OsString>,
    },
}
