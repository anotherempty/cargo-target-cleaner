use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Error, FileOperation};

pub(crate) struct CargoShim;

impl CargoShim {
    #[cfg(unix)]
    pub(crate) const NAME: &str = "cargo";
    #[cfg(windows)]
    pub(crate) const NAME: &str = "cargo.exe";
    // A worker can be launched through the same executable as the shim.
    const WORKER: &str = "CARGO_TARGET_CLEANER_WORKER";
    const ACTIVE: &str = "CARGO_TARGET_CLEANER_ACTIVE";
    const ENABLED: &str = "1";

    pub(crate) fn active() -> bool {
        env::var_os(Self::ACTIVE).is_some_and(|value| value == Self::ENABLED)
    }

    pub(crate) fn invoked() -> bool {
        env::var_os(Self::WORKER).is_none()
            && env::args_os().next().is_some_and(|arg| {
                Path::new(&arg).file_name().is_some_and(|name| {
                    #[cfg(windows)]
                    {
                        name.eq_ignore_ascii_case(Self::NAME) || name.eq_ignore_ascii_case("cargo")
                    }
                    #[cfg(unix)]
                    {
                        name == Self::NAME
                    }
                })
            })
    }

    pub(crate) fn worker() -> Result<Command, Error> {
        let mut command = Command::new(env::current_exe().map_err(Error::Supervisor)?);
        command.env(Self::WORKER, Self::ENABLED);
        Ok(command)
    }

    pub(crate) fn directory() -> Result<PathBuf, Error> {
        Ok(crate::cleanup::Config::state_directory()?.join("bin"))
    }

    pub(crate) fn cleaner_path() -> Result<PathBuf, Error> {
        env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(Error::CurrentExecutable)
    }

    // Keep proxy names intact. Resolving a rustup or mise symlink would change
    // which tool the proxy dispatches to. Anchor relative entries before clean
    // changes the working directory to the isolated workspace.
    pub(crate) fn cargo() -> Result<Command, Error> {
        let path = env::var_os("PATH").ok_or(Error::MissingCargo)?;
        let executable = env::current_exe().map_err(Error::CurrentExecutable)?;
        #[cfg(unix)]
        let current = fs::metadata(&executable).map_err(Error::CurrentExecutable)?;
        let mut excluded = Vec::new();
        for directory in env::split_paths(&path) {
            let candidate = directory.join(Self::NAME);
            let metadata = match fs::metadata(&candidate) {
                Ok(metadata) => metadata,
                Err(error) if Self::skip_candidate(&error) => continue,
                Err(source) => return Err(Error::file(FileOperation::Inspect, &candidate, source)),
            };
            if !metadata.is_file() {
                continue;
            }
            #[cfg(unix)]
            let is_shim = {
                use std::os::unix::fs::MetadataExt;
                metadata.dev() == current.dev() && metadata.ino() == current.ino()
            };
            #[cfg(windows)]
            let is_shim = same_file::is_same_file(&candidate, &executable)
                .map_err(|source| Error::file(FileOperation::Inspect, &candidate, source))?;
            if is_shim {
                excluded.push(directory);
                continue;
            }
            #[cfg(unix)]
            if !Self::executable(&candidate)? {
                continue;
            }
            let cargo = std::path::absolute(&candidate)
                .map_err(|source| Error::file(FileOperation::Resolve, &candidate, source))?;
            // Filter repeated shim entries without inspecting later candidates.
            let mut command = Command::new(cargo);
            if !excluded.is_empty() {
                let forwarded = env::split_paths(&path).filter(|dir| !excluded.contains(dir));
                command.env(
                    "PATH",
                    env::join_paths(forwarded).map_err(Error::CargoPath)?,
                );
            }
            // A shell launched during a build can reinsert the shim on PATH.
            command
                .env_remove(Self::WORKER)
                .env(Self::ACTIVE, Self::ENABLED);
            return Ok(command);
        }
        Err(Error::MissingCargo)
    }

    fn skip_candidate(error: &io::Error) -> bool {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::NotADirectory
                | io::ErrorKind::PermissionDenied
        )
    }

    #[cfg(unix)]
    fn executable(path: &Path) -> Result<bool, Error> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let name = CString::new(path.as_os_str().as_bytes())
            .map_err(|source| Error::file(FileOperation::Inspect, path, source.into()))?;
        // SAFETY: name is a live NUL-terminated pathname for the duration of access.
        if unsafe { libc::access(name.as_ptr(), libc::X_OK) } == 0 {
            return Ok(true);
        }
        let source = io::Error::last_os_error();
        if Self::skip_candidate(&source) {
            return Ok(false);
        }
        Err(Error::file(FileOperation::Inspect, path, source))
    }
}
