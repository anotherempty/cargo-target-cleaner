use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use super::registry::{Project, Registry};
use crate::error::{Error, FileOperation};

#[derive(Default)]
pub(crate) struct Scan {
    pending: Vec<PathBuf>,
    discovered: Registry,
    build_directories: HashSet<PathBuf>,
    skipped: usize,
}

impl Scan {
    const DEFAULT_TARGET: &str = "target";
    const CARGO_DIRECTORY: &str = ".cargo";

    pub(crate) fn run(root: &Path) -> Result<(), Error> {
        let root = root
            .canonicalize()
            .map_err(|source| Error::file(FileOperation::Resolve, root, source))?;
        tracing::info!("Scanning {} for Cargo build directories", root.display());
        let mut scan = Self::default();
        // An unreadable starting directory is a failed scan. Descendant errors
        // are expected during disk scans and should not discard other results.
        scan.visit(&root)?;
        while let Some(directory) = scan.pending.pop() {
            if scan.build_directories.remove(&directory) {
                continue;
            }
            if let Err(error) = scan.visit(&directory) {
                scan.skip(error);
            }
        }

        // Merge under the registry lock only after traversal. Builds can keep
        // registering projects while a long scan is running.
        let found = scan.discovered.len();
        let registered = scan.discovered.persist()?;
        tracing::info!(
            "Scan complete. Targets found = {found}, total registered = {registered}, errors skipped = {}",
            scan.skipped
        );
        Ok(())
    }

    fn skip(&mut self, error: Error) {
        // A whole disk can contain thousands of private directories.
        if self.skipped == 0 {
            tracing::warn!("Skipping scan entry. Further errors will be counted. {error}");
        }
        self.skipped += 1;
    }

    fn visit(&mut self, directory: &Path) -> Result<(), Error> {
        let entries = fs::read_dir(directory)
            .map_err(|source| Error::file(FileOperation::Read, directory, source))?;
        let mut manifest = false;
        for entry in entries {
            let (kind, entry) = match entry.and_then(|entry| Ok((entry.file_type()?, entry))) {
                Ok(pair) => pair,
                Err(source) => {
                    self.skip(Error::file(FileOperation::Inspect, directory, source));
                    continue;
                }
            };
            if kind.is_file() {
                manifest |= entry.file_name() == Project::MANIFEST_FILE_NAME;
            } else if kind.is_dir() {
                let path = entry.path();
                if Self::excluded(&path) {
                    continue;
                }
                self.pending.push(path);
            }
        }
        if manifest && let Err(error) = self.discover(directory) {
            self.skip(error);
        }
        Ok(())
    }

    fn excluded(path: &Path) -> bool {
        #[cfg(unix)]
        if matches!(path.to_str(), Some("/dev" | "/proc" | "/sys")) {
            return true;
        }
        path.ends_with(".git") || path.ends_with(".cargo/registry") || path.ends_with(".cargo/git")
    }

    fn discover(&mut self, directory: &Path) -> Result<(), Error> {
        // Do not execute Cargo or project-specific toolchains in arbitrary
        // directories discovered on disk.
        let relative = CargoConfig::target(directory)?;
        let mut target = directory.to_owned();
        for component in relative.components() {
            match component {
                Component::CurDir => continue,
                Component::Normal(name) => target.push(name),
                _ => return Ok(()),
            }
            if !Self::file_type(&target)?.is_some_and(|kind| kind.is_dir()) {
                return Ok(());
            }
        }
        if target == directory
            || !Self::is_build_directory(&target)?
            || !Self::is_manifest(&directory.join(Project::MANIFEST_FILE_NAME))?
        {
            return Ok(());
        }
        if target.to_str().is_none() {
            return Err(Error::RegistryPathEncoding(target));
        }
        if let Some(project) = Project::resolve(directory, &target)?
            && project.target() == target
        {
            self.discovered.insert(project)?;
            self.build_directories.insert(target);
        }
        Ok(())
    }

    fn file_type(path: &Path) -> Result<Option<fs::FileType>, Error> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Some(metadata.file_type())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(Error::file(FileOperation::Inspect, path, source)),
        }
    }

    fn is_build_directory(target: &Path) -> Result<bool, Error> {
        if Self::file_type(&target.join(".rustc_info.json"))?.is_some_and(|kind| kind.is_file()) {
            return Ok(true);
        }
        let tag = target.join(Project::CACHE_TAG);
        if !Self::file_type(&tag)?.is_some_and(|kind| kind.is_file()) {
            return Ok(false);
        }
        let contents = fs::read_to_string(&tag)
            .map_err(|source| Error::file(FileOperation::Read, &tag, source))?;
        Ok(contents.contains("cache directory tag created by cargo"))
    }

    fn is_manifest(path: &Path) -> Result<bool, Error> {
        let contents = fs::read_to_string(path)
            .map_err(|source| Error::file(FileOperation::Read, path, source))?;
        let manifest: toml::Table = toml::from_str(&contents).map_err(|source| Error::Config {
            path: path.to_owned(),
            source,
        })?;
        Ok(manifest.get("workspace").is_some_and(toml::Value::is_table)
            || manifest
                .get("package")
                .and_then(|package| package.get("name"))
                .is_some_and(toml::Value::is_str))
    }
}

#[derive(Default, Deserialize)]
struct BuildConfig {
    #[serde(rename = "target-dir")]
    target: Option<PathBuf>,
}

#[derive(Deserialize)]
struct CargoConfig {
    #[serde(default)]
    build: BuildConfig,
}

impl CargoConfig {
    fn target(directory: &Path) -> Result<PathBuf, Error> {
        let config = directory.join(Scan::CARGO_DIRECTORY);
        if !Scan::file_type(&config)?.is_some_and(|kind| kind.is_dir()) {
            return Ok(PathBuf::from(Scan::DEFAULT_TARGET));
        }
        for name in ["config", "config.toml"] {
            let path = config.join(name);
            if !Scan::file_type(&path)?.is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let contents = fs::read_to_string(&path)
                .map_err(|source| Error::file(FileOperation::Read, &path, source))?;
            let config: Self =
                toml::from_str(&contents).map_err(|source| Error::Config { path, source })?;
            if let Some(target) = config.build.target {
                return Ok(target);
            }
            break;
        }
        Ok(PathBuf::from(Scan::DEFAULT_TARGET))
    }
}
