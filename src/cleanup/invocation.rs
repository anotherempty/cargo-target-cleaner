use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use clap::{Arg, ArgAction, Args, ColorChoice, FromArgMatches, ValueEnum, arg, value_parser};
use serde::Deserialize;

use super::Cleanup;
use super::process::ProcessTree;
use super::supervisor::Cancellation;
use crate::error::{CargoOperation, Error};
use crate::shim::CargoShim;

// Parse only to decide whether cleanup is safe. Cargo receives the original
// argument vector, including unknown options and all program arguments.
#[derive(Default)]
pub(super) struct Invocation<'a> {
    toolchain: Option<&'a OsStr>,
    manifest: Option<PathBuf>,
    target: Option<PathBuf>,
    global: SharedOptions,
    local: SharedOptions,
}

impl<'a> Invocation<'a> {
    const METADATA_FORMAT: &'static str = "--format-version=1";
    const MANIFEST: &'static str = "manifest-path";
    const TARGET: &'static str = "target-dir";

    pub(super) fn parse(args: &'a [OsString]) -> Option<Self> {
        let (toolchain, args) = match args.split_first() {
            Some((first, rest)) if first.as_encoded_bytes().starts_with(b"+") => {
                (Some(first.as_os_str()), rest)
            }
            _ => (None, args),
        };
        // A command following the separator isn't a Cargo build command.
        let separator = args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(args.len());
        let (cargo_args, trailing) = args.split_at(separator);
        // Keep options on either side of the subcommand separate so repeated
        // configuration overrides reach metadata in Cargo's original order.
        let mut root = SharedOptions::parser()
            .allow_external_subcommands(true)
            .try_get_matches_from(cargo_args)
            .ok()?;
        let (name, mut tail) = root.remove_subcommand()?;
        let command = BuildCommand::from_str(&name, false).ok()?;
        let args = tail
            .try_remove_many::<OsString>("")
            .ok()?
            .into_iter()
            .flatten()
            .chain(trailing.iter().cloned());
        // Clippy handles its own informational flags even after the separator.
        if matches!(command, BuildCommand::Clippy)
            && trailing.iter().any(|arg| {
                matches!(
                    arg.to_str(),
                    Some("-h" | "--help" | "-V" | "--version" | "--explain")
                )
            })
        {
            return None;
        }
        let mut options = command.parser().try_get_matches_from(args).ok()?;
        let global = SharedOptions::from_arg_matches_mut(&mut root).ok()?;
        let local = SharedOptions::from_arg_matches_mut(&mut options).ok()?;
        if (global.quiet || local.quiet) && (global.verbose > 0 || local.verbose > 0)
            || global
                .unstable
                .iter()
                .chain(&local.unstable)
                .any(|flag| flag == "help")
        {
            return None;
        }
        Some(Self {
            toolchain,
            manifest: options.try_remove_one(Self::MANIFEST).ok()?,
            target: options.try_remove_one(Self::TARGET).ok()?,
            global,
            local,
        })
    }

    pub(super) fn manifest_directory(&self, cwd: &Path) -> Option<PathBuf> {
        // Cargo collapses parent components before the filesystem follows
        // symlinks. Keep the original argument intact for metadata and Cargo.
        let parent = self.manifest.as_deref()?.parent()?;
        let mut directory = PathBuf::new();
        for component in cwd.join(parent).components() {
            match component {
                Component::ParentDir => {
                    directory.pop();
                }
                Component::CurDir => {}
                other => directory.push(other),
            }
        }
        Some(directory)
    }

    pub(super) fn target_override(&self, cwd: &Path) -> Option<PathBuf> {
        self.target.as_ref().map(|path| cwd.join(path))
    }

    pub(super) fn workspace(
        &self,
        cancellation: Option<&Cancellation>,
    ) -> Result<Workspace, Error> {
        let mut command = CargoShim::cargo()?;
        if let Some(toolchain) = &self.toolchain {
            command.arg(toolchain);
        }
        command.arg(CargoOperation::Metadata.argument());
        self.global.apply(&mut command);
        self.local.apply(&mut command);
        if let Some(manifest) = &self.manifest {
            command.arg("--manifest-path").arg(manifest);
        }
        command.args(["--no-deps", Self::METADATA_FORMAT]);
        let output = match cancellation {
            Some(cancellation) => {
                ProcessTree::metadata(command, Cleanup::CARGO_TIMEOUT, cancellation)?
            }
            // Initial interactive preview runs in the foreground without a worker or lock.
            None => command.output().map_err(|source| Error::Execute {
                operation: CargoOperation::Metadata,
                source,
            })?,
        };
        if !output.status.success() {
            return Err(Error::MetadataFailed {
                status: output.status,
                stderr: output.stderr,
            });
        }
        serde_json::from_slice(&output.stdout).map_err(Error::Metadata)
    }
}

#[derive(Deserialize)]
pub(super) struct Workspace {
    pub(super) workspace_root: PathBuf,
    pub(super) target_directory: PathBuf,
}

#[derive(Default, Args)]
struct SharedOptions {
    #[arg(long, short, action = ArgAction::Count)]
    verbose: u8,
    #[arg(long, short)]
    quiet: bool,
    #[arg(long)]
    locked: bool,
    #[arg(long)]
    offline: bool,
    #[arg(long)]
    frozen: bool,
    #[arg(long, value_enum)]
    color: Option<ColorChoice>,
    #[arg(long)]
    config: Vec<OsString>,
    #[arg(short = 'Z')]
    unstable: Vec<OsString>,
}

impl SharedOptions {
    fn parser() -> clap::Command {
        Self::augment_args(clap::Command::new("cargo").no_binary_name(true))
    }

    fn apply(&self, command: &mut Command) {
        for value in &self.config {
            command.arg("--config").arg(value);
        }
        for value in &self.unstable {
            command.arg("-Z").arg(value);
        }
        if let Some(color) = &self.color {
            command.arg("--color").arg(color.to_string());
        }
        for (enabled, flag) in [
            (self.locked, "--locked"),
            (self.offline, "--offline"),
            (self.frozen, "--frozen"),
        ] {
            if enabled {
                command.arg(flag);
            }
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum BuildCommand {
    #[value(alias = "b")]
    Build,
    #[value(alias = "c")]
    Check,
    #[value(alias = "t")]
    Test,
    #[value(alias = "r")]
    Run,
    Bench,
    #[value(alias = "d")]
    Doc,
    Clippy,
    Rustc,
    Rustdoc,
}

impl BuildCommand {
    fn validate_jobs(value: &str) -> Result<(), std::num::ParseIntError> {
        if value != "default" {
            value.parse::<std::num::NonZeroI32>()?;
        }
        Ok(())
    }

    fn parser(self) -> clap::Command {
        use BuildCommand::*;
        let mut command = SharedOptions::parser()
            .arg(
                Arg::new(Invocation::MANIFEST)
                    .long(Invocation::MANIFEST)
                    .short('m')
                    .value_parser(value_parser!(PathBuf)),
            )
            .arg(
                Arg::new(Invocation::TARGET)
                    .long(Invocation::TARGET)
                    .value_parser(value_parser!(PathBuf)),
            )
            .args([
                arg!(-F --features <FEATURES> ...),
                arg!(--"all-features"),
                arg!(--"no-default-features"),
                arg!(--"ignore-rust-version"),
                arg!(--bin <NAME> ...),
                arg!(--example <NAME> ...),
                arg!(--target <TRIPLE> ...),
                arg!(--profile <NAME>),
                arg!(--"message-format" <FORMAT> ...)
                    .value_delimiter(',')
                    .value_parser([
                        "human",
                        "short",
                        "json",
                        "json-diagnostic-short",
                        "json-diagnostic-rendered-ansi",
                        "json-render-diagnostics",
                    ]),
                arg!(--timings),
                arg!(-j --jobs <COUNT>)
                    .allow_negative_numbers(true)
                    .value_parser(Self::validate_jobs),
            ]);
        if !matches!(self, Bench) {
            command = command.arg(arg!(--release).short('r').conflicts_with("profile"));
        }
        if !matches!(self, Bench | Test) {
            command = command.arg(arg!(--"keep-going"));
        }
        if matches!(self, Run | Rustc | Rustdoc) {
            command = command.arg(arg!(-p --package <SPEC>));
        } else {
            command = command.args([
                arg!(-p --package <SPEC> ...),
                arg!(--workspace).alias("all"),
                arg!(--exclude <SPEC> ...).requires("workspace"),
            ]);
        }
        if !matches!(self, Run) {
            command = command.args([arg!(--lib), arg!(--bins), arg!(--examples)]);
        }
        if !matches!(self, Run | Doc) {
            command = command.args([
                arg!(--tests),
                arg!(--test <NAME> ...),
                arg!(--benches),
                arg!(--bench <NAME> ...),
                arg!(--"all-targets"),
            ]);
        }
        if matches!(self, Build | Check | Test | Clippy | Rustc) {
            command = command.arg(arg!(--"future-incompat-report"));
        }
        match self {
            Run | Rustc | Rustdoc => {
                // Once the first positional argument is seen, even option-like
                // tokens belong to the child program, compiler or rustdoc.
                command = command.arg(
                    Arg::new("args")
                        .trailing_var_arg(true)
                        .num_args(0..)
                        .value_parser(value_parser!(OsString)),
                );
                match self {
                    Rustc => command.arg(arg!(--"crate-type" <TYPE>)),
                    Rustdoc => command.arg(arg!(--open)),
                    _ => command,
                }
            }
            Test | Bench => {
                if matches!(self, Test) {
                    command = command.arg(arg!(--doc).conflicts_with_all([
                        "lib",
                        "bins",
                        "bin",
                        "examples",
                        "example",
                        "tests",
                        "test",
                        "benches",
                        "bench",
                        "all-targets",
                        "no-run",
                    ]));
                }
                command.args([
                    arg!(--"no-run"),
                    arg!(--"no-fail-fast"),
                    arg!([FILTER]),
                    Self::passthrough(),
                ])
            }
            Doc => command.args([
                arg!(--open),
                arg!(--"no-deps"),
                arg!(--"document-private-items"),
            ]),
            Clippy => command.args([
                arg!(--"no-deps"),
                arg!(--fix),
                arg!(--"allow-dirty"),
                arg!(--"allow-staged"),
                Self::passthrough(),
            ]),
            Build | Check => command,
        }
    }

    fn passthrough() -> Arg {
        Arg::new("args")
            .last(true)
            .num_args(0..)
            .value_parser(value_parser!(OsString))
    }
}
