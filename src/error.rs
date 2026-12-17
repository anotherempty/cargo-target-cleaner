use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to {operation} {}: {source}", path.display())]
    File {
        operation: FileOperation,
        path: PathBuf,
        source: io::Error,
    },
    #[error("expected an absolute shell profile path, got {}", .0.display())]
    RelativeProfile(PathBuf),
    #[error("invalid shell profile data for {}: {source}", path.display())]
    ShellProfiles {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("cannot locate the cleaner executable: {0}")]
    CurrentExecutable(#[source] io::Error),
    #[error("refusing to replace or remove an unrelated executable at {}", .0.display())]
    ShimConflict(PathBuf),
    #[error("no Cargo executable found on PATH outside the cleaner shim")]
    MissingCargo,
    #[error("cannot construct Cargo search path: {0}")]
    CargoPath(#[source] std::env::JoinPathsError),
    #[error("read current directory: {0}")]
    CurrentDirectory(#[source] io::Error),
    #[error("failed to write output: {0}")]
    Output(#[source] io::Error),
    #[error("failed to read selection: {0}")]
    Input(#[source] io::Error),
    #[error("enter target numbers from 1 to {count}, separated by commas or spaces")]
    InvalidSelection { count: usize },
    #[error("another cleanup is running, try again after it finishes")]
    CleanupBusy,
    #[error("failed to transfer the confirmed selection: {0}")]
    SelectionTransfer(#[source] serde_json::Error),
    #[error("failed to write help: {0}")]
    Help(#[source] io::Error),
    #[error("failed to execute cargo: {0}")]
    Forward(#[source] io::Error),
    #[error("failed to execute cargo {operation}: {source}")]
    Execute {
        operation: CargoOperation,
        source: io::Error,
    },
    #[error("cleanup supervisor: {0}")]
    Supervisor(#[source] io::Error),
    #[error("cleanup supervisor failed ({0})")]
    SupervisorFailed(ExitStatus),
    #[error("cleanup cancelled because its wrapper exited")]
    CleanupCancelled,
    #[error("failed to establish cleanup process supervision: {0}")]
    ProcessSupervision(#[source] io::Error),
    #[error("cargo clean failed ({0})")]
    CleanFailed(ExitStatus),
    #[error("skipping cleanup because the registered workspace or target changed for {}", .0.display())]
    RegistrationChanged(PathBuf),
    #[error("refusing to clean an untagged target containing project files at {}", .0.display())]
    ProjectInTarget(PathBuf),
    #[error("missing or invalid CACHEDIR.TAG in {}", .0.display())]
    InvalidCacheTag(PathBuf),
    #[error("cannot safely use {} as a literal Cargo build directory", .0.display())]
    InvalidBuildDirectory(PathBuf),
    #[error("cargo {operation} exceeded its timeout of {timeout:?} and was terminated")]
    CargoTimeout {
        operation: CargoOperation,
        timeout: std::time::Duration,
    },
    #[error("failed to wait for cargo {operation}: {source}")]
    CargoWait {
        operation: CargoOperation,
        source: io::Error,
    },
    #[error("failed to capture cargo metadata output: {0}")]
    MetadataOutput(#[source] io::Error),
    #[error("cargo metadata failed ({status}): {}", String::from_utf8_lossy(stderr).trim())]
    MetadataFailed { status: ExitStatus, stderr: Vec<u8> },
    #[error("parse cargo metadata: {0}")]
    Metadata(#[source] serde_json::Error),
    #[error("invalid {}: {source}", path.display())]
    Config {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("{}: {source}", path.display())]
    Policy {
        path: PathBuf,
        source: crate::cleanup::PolicyError,
    },
    #[error("project registry {}: {source}", path.display())]
    RegistryRead {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("cannot register a non-UTF-8 path in TOML: {}", .0.display())]
    RegistryPathEncoding(PathBuf),
    #[error("serialize project registry {}: {source}", path.display())]
    RegistryWrite {
        path: PathBuf,
        source: toml::ser::Error,
    },
    #[error("cannot locate log file: HOME is not set")]
    MissingLogHome,
    #[error("cannot locate cleanup lock: HOME is not set")]
    MissingCleanupHome,
    #[error("cannot locate project registry: HOME is not set")]
    MissingRegistryHome,
    #[error("cannot locate global config: HOME is not set")]
    MissingHome,
    #[error("cannot detect a supported shell from {}, specify one explicitly", .0.display())]
    UnknownShell(PathBuf),
    #[error("cannot locate Clink profile: set CLINK_PROFILE or LOCALAPPDATA")]
    MissingClinkDirectory,
    #[error("failed to locate PowerShell profile using pwsh: {0}")]
    PowerShellProfile(#[source] io::Error),
    #[error(
        "PowerShell profile lookup failed ({status}): {}",
        String::from_utf8_lossy(stderr)
    )]
    PowerShellProfileFailed { status: ExitStatus, stderr: Vec<u8> },
    #[error("PowerShell profile path is not UTF-8: {0}")]
    ProfileEncoding(#[source] std::string::FromUtf8Error),
    #[error("PowerShell returned an empty profile path")]
    EmptyPowerShellProfile,
    #[cfg(not(unix))]
    #[error("cargo exited without an exit code")]
    MissingExitCode,
}

impl Error {
    pub fn file(operation: FileOperation, path: &std::path::Path, source: io::Error) -> Self {
        Self::File {
            operation,
            path: path.to_owned(),
            source,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum FileOperation {
    Read,
    Write,
    Create,
    Remove,
    Resolve,
    Inspect,
    FreeSpace,
    Lock,
}

impl fmt::Display for FileOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Create => "create",
            Self::Remove => "remove",
            Self::Resolve => "resolve",
            Self::Inspect => "inspect",
            Self::FreeSpace => "read free disk space at",
            Self::Lock => "lock",
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub enum CargoOperation {
    Clean,
    Metadata,
}

impl fmt::Display for CargoOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.argument())
    }
}

impl CargoOperation {
    pub fn argument(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Metadata => "metadata",
        }
    }
}
