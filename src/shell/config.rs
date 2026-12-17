use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::ShellKind;
use super::installation::Installation;
use crate::cleanup::Config;
use crate::error::{Error, FileOperation};

pub(super) struct ShellConfig {
    // Keep the sidecar locked even when the profiles file is replaced or deleted.
    _lock: fs::File,
    path: PathBuf,
    profiles: BTreeMap<ShellKind, BTreeSet<PathBuf>>,
}

impl ShellConfig {
    const FILE_NAME: &str = "shells.json";

    const LOCK_FILE_NAME: &str = "setup.lock";

    pub(super) fn lock_and_load() -> Result<Self, Error> {
        let directory = Config::state_directory()?;
        fs::create_dir_all(&directory)
            .map_err(|source| Error::file(FileOperation::Create, &directory, source))?;
        let lock_path = directory.join(Self::LOCK_FILE_NAME);
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| Error::file(FileOperation::Create, &lock_path, source))?;
        fs2::FileExt::lock_exclusive(&lock)
            .map_err(|source| Error::file(FileOperation::Lock, &lock_path, source))?;
        let path = directory.join(Self::FILE_NAME);
        let profiles: BTreeMap<ShellKind, BTreeSet<PathBuf>> = match fs::read(&path) {
            Ok(contents) => {
                serde_json::from_slice(&contents).map_err(|source| Error::ShellProfiles {
                    path: path.clone(),
                    source,
                })?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(source) => return Err(Error::file(FileOperation::Read, &path, source)),
        };
        if let Some(profile) = profiles.values().flatten().find(|path| !path.is_absolute()) {
            return Err(Error::RelativeProfile(profile.clone()));
        }
        Ok(Self {
            _lock: lock,
            path,
            profiles,
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    pub(super) fn install(&mut self, shell: ShellKind, paths: &[PathBuf]) -> Result<(), Error> {
        // Detect unreadable startup files before changing any of them.
        let mut edits = Vec::new();
        for path in paths {
            let mut contents = Self::read(path)?;
            if Self::find_block(&contents, shell.script()).is_none() {
                if !contents.is_empty() && !contents.ends_with('\n') {
                    contents.push('\n');
                }
                contents.push_str(shell.script());
                edits.push((path, contents));
            }
        }
        Installation::locate()?.install()?;
        // Remember the actual files even if ZDOTDIR or the login profile changes.
        // Save before editing so partial installs can also be removed.
        self.profiles
            .entry(shell)
            .or_default()
            .extend(paths.iter().cloned());
        self.save()?;
        for (path, contents) in edits {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|source| Error::file(FileOperation::Create, parent, source))?;
            }
            Self::write(path, &contents)?;
        }
        Ok(())
    }

    pub(super) fn remove(&mut self, shell: Option<ShellKind>) -> Result<(), Error> {
        let installation = Installation::locate()?;
        installation.verify()?;
        for (&kind, paths) in &self.profiles {
            if shell.is_none_or(|selected| selected == kind) {
                for path in paths {
                    let mut contents = Self::read(path)?;
                    if Self::remove_block(&mut contents, kind.script())
                        && (shell.is_none() || !self.shared_profile(kind, path)?)
                    {
                        Self::write(path, &contents)?;
                    }
                }
            }
        }
        self.profiles
            .retain(|kind, _| shell.is_some_and(|selected| selected != *kind));
        if self.is_empty() {
            installation.remove()?;
        }
        self.save()
    }

    fn shared_profile(&self, shell: ShellKind, path: &Path) -> Result<bool, Error> {
        for (&other, paths) in &self.profiles {
            if other == shell || other.script() != shell.script() {
                continue;
            }
            for candidate in paths {
                match same_file::is_same_file(path, candidate) {
                    Ok(true) => return Ok(true),
                    Ok(false) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(Error::file(FileOperation::Inspect, candidate, source));
                    }
                }
            }
        }
        Ok(false)
    }

    // Match whole lines, keeping comments, customized commands and surrounding
    // whitespace intact. Profiles can mix LF and CRLF or lack a final newline.
    fn find_block(contents: &str, script: &str) -> Option<std::ops::Range<usize>> {
        let mut expected = script.lines();
        let first = expected.next()?;
        let body = contents.strip_prefix('\u{feff}').unwrap_or(contents);
        let mut lines = body.split_inclusive('\n');
        let mut offset = contents.len() - body.len();
        while let Some(line) = lines.next() {
            let start = offset;
            offset += line.len();
            if line.trim_end_matches(['\r', '\n']) != first {
                continue;
            }
            let mut candidate = lines.clone();
            let mut end = offset;
            if expected.clone().all(|expected| {
                candidate.next().is_some_and(|actual| {
                    end += actual.len();
                    actual.trim_end_matches(['\r', '\n']) == expected
                })
            }) {
                return Some(start..end);
            }
        }
        None
    }

    fn remove_block(contents: &mut String, script: &str) -> bool {
        let mut removed = false;
        while let Some(range) = Self::find_block(contents, script) {
            contents.replace_range(range, "");
            removed = true;
        }
        removed
    }

    fn save(&self) -> Result<(), Error> {
        if self.is_empty() {
            return match fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(source) => Err(Error::file(FileOperation::Remove, &self.path, source)),
            };
        }
        let bytes =
            serde_json::to_vec_pretty(&self.profiles).map_err(|source| Error::ShellProfiles {
                path: self.path.clone(),
                source,
            })?;
        let write_error = |source| Error::file(FileOperation::Write, &self.path, source);
        let mut file =
            tempfile::NamedTempFile::new_in(Config::state_directory()?).map_err(write_error)?;
        file.write_all(&bytes).map_err(write_error)?;
        file.persist(&self.path)
            .map_err(|error| write_error(error.error))?;
        Ok(())
    }

    pub(super) fn config_home() -> Result<PathBuf, Error> {
        if let Some(path) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
            return Ok(PathBuf::from(path));
        }
        #[cfg(windows)]
        if let Some(path) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
            return Ok(PathBuf::from(path));
        }
        let home = std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .ok_or(Error::MissingHome)?;
        Ok(PathBuf::from(home).join(".config"))
    }

    fn read(path: &Path) -> Result<String, Error> {
        match fs::read_to_string(path) {
            Ok(contents) => Ok(contents),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            Err(source) => Err(Error::file(FileOperation::Read, path, source)),
        }
    }

    fn write(path: &Path, contents: &str) -> Result<(), Error> {
        fs::write(path, contents).map_err(|source| Error::file(FileOperation::Write, path, source))
    }
}
