use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::CleanTarget;
use super::filesystem::FilesystemId;
use super::lock::CleanupLock;
use super::supervisor::Cancellation;

use crate::error::{Error, FileOperation};
use crate::shim::CargoShim;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registry {
    filesystems: BTreeMap<FilesystemId, Vec<Project>>,
}

impl Registry {
    const HOME_ENV: &str = "HOME";
    const FILE_NAME: &str = "projects.toml";
    const LOCK_FILE_NAME: &str = "projects.lock";

    pub(super) fn register(workspace: &Path, target: &Path) -> Result<Self, Error> {
        tracing::info!(target: crate::diagnostics::Diagnostics::PROGRESS_TARGET, workspace = %workspace.display(), "cargo-target-cleaner: updating project registry");
        let mut registry = Self::load()?;
        if let Some(current) = Project::resolve(workspace, target)? {
            registry.insert(current)?;
        }
        Ok(registry)
    }

    pub(super) fn directory() -> Result<PathBuf, Error> {
        let home = std::env::var_os(Self::HOME_ENV)
            .filter(|home| !home.is_empty())
            .ok_or(Error::MissingRegistryHome)?;
        Ok(PathBuf::from(home).join(super::STATE_DIRECTORY_NAME))
    }

    pub(super) fn load() -> Result<Self, Error> {
        Ok(Self::read(&Self::directory()?.join(Self::FILE_NAME))?.refresh())
    }

    pub(super) fn load_nested(parent: &Project) -> Result<Self, Error> {
        let mut registry = Self::read(&Self::directory()?.join(Self::FILE_NAME))?;
        // A local clean should not probe unrelated workspaces or mounted disks.
        for projects in registry.filesystems.values_mut() {
            projects.retain(|project| project.is_nested_in(parent));
        }
        Ok(registry.refresh())
    }

    pub(super) fn into_projects(self) -> impl Iterator<Item = (FilesystemId, Project)> {
        self.filesystems
            .into_iter()
            .flat_map(|(id, projects)| projects.into_iter().map(move |project| (id, project)))
    }

    pub(super) fn contains(&self, filesystem: FilesystemId, project: &Project) -> bool {
        self.filesystems
            .get(&filesystem)
            .is_some_and(|group| group.contains(project))
    }

    pub(super) fn nested_in<'a>(
        &'a self,
        parent: &'a Project,
    ) -> impl Iterator<Item = &'a Project> {
        self.filesystems
            .values()
            .flatten()
            .filter(move |project| project.is_nested_in(parent))
    }

    // Cargo removes the entire tree. A parent's tag cannot authorize deleting
    // a separately registered target with a missing tag or changed identity.
    pub(super) fn validate_nested(
        &self,
        parent: &Project,
        filesystem: FilesystemId,
        cancellation: &Cancellation,
    ) -> Result<(), Error> {
        for nested in self.nested_in(parent) {
            cancellation.check()?;
            nested.validate_cleanup(filesystem, CleanTarget::Tagged, cancellation)?;
        }
        Ok(())
    }

    fn read(path: &Path) -> Result<Self, Error> {
        match fs::read_to_string(path) {
            Ok(contents) => toml::from_str(&contents).map_err(|source| Error::RegistryRead {
                path: path.to_owned(),
                source,
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(Error::file(FileOperation::Read, path, source)),
        }
    }

    fn refresh(self) -> Self {
        let mut refreshed = Self::default();
        for (filesystem, projects) in self.filesystems {
            for project in projects {
                match project.revalidate() {
                    Ok(Some(current)) => refreshed.insert_at(current, project),
                    Ok(None) => {}
                    Err(error) => {
                        project.warn_inaccessible(&error);
                        refreshed.insert_at(filesystem, project);
                    }
                }
            }
        }
        refreshed
    }

    pub(super) fn len(&self) -> usize {
        self.filesystems.values().map(Vec::len).sum()
    }

    pub(super) fn persist(self, _cleanup_lock: &CleanupLock) -> Result<usize, Error> {
        let directory = Self::directory()?;
        fs::create_dir_all(&directory)
            .map_err(|source| Error::file(FileOperation::Create, &directory, source))?;
        let path = directory.join(Self::FILE_NAME);
        // A separate lock stays valid across atomic replacement of the registry.
        let lock_path = directory.join(Self::LOCK_FILE_NAME);
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| Error::file(FileOperation::Create, &lock_path, source))?;
        tracing::info!(target: crate::diagnostics::Diagnostics::PROGRESS_TARGET, "cargo-target-cleaner: acquiring project registry lock");
        fs2::FileExt::lock_exclusive(&lock)
            .map_err(|source| Error::file(FileOperation::Lock, &lock_path, source))?;
        // Merge registrations committed by other wrappers while cleanup ran.
        let mut registry = Self::read(&path)?;
        for (filesystem, projects) in self.filesystems {
            for project in projects {
                registry.insert_at(filesystem, project);
            }
        }
        let registry = registry.refresh();
        let mut temporary = tempfile::NamedTempFile::new_in(&directory)
            .map_err(|source| Error::file(FileOperation::Create, &path, source))?;
        let contents =
            toml::to_string_pretty(&registry).map_err(|source| Error::RegistryWrite {
                path: path.clone(),
                source,
            })?;
        temporary
            .write_all(contents.as_bytes())
            .map_err(|source| Error::file(FileOperation::Write, &path, source))?;
        temporary
            .as_file()
            .sync_all()
            .map_err(|source| Error::file(FileOperation::Write, &path, source))?;
        temporary
            .persist(&path)
            .map_err(|error| Error::file(FileOperation::Write, &path, error.error))?;
        // Dropping the file releases the lock, including on any error above.
        drop(lock);
        tracing::info!(target: crate::diagnostics::Diagnostics::PROGRESS_TARGET,
            projects = registry.len(),
            "cargo-target-cleaner: project registry updated"
        );
        Ok(registry.len())
    }

    pub(super) fn insert(&mut self, project: Project) -> Result<(), Error> {
        let filesystem = FilesystemId::resolve(&project.target)?;
        self.insert_at(filesystem, project);
        Ok(())
    }

    fn insert_at(&mut self, filesystem: FilesystemId, project: Project) {
        for projects in self.filesystems.values_mut() {
            projects.retain(|existing| existing.target != project.target);
        }
        self.filesystems
            .entry(filesystem)
            .or_default()
            .push(project);
    }

    pub(super) fn heaviest(
        &self,
        filesystem: FilesystemId,
        cancellation: &Cancellation,
    ) -> Result<Option<&Project>, Error> {
        let projects = self
            .filesystems
            .get(&filesystem)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let started = std::time::Instant::now();
        tracing::info!(target: crate::diagnostics::Diagnostics::PROGRESS_TARGET,
            projects = projects.len(),
            "cargo-target-cleaner: scanning registered targets for the largest"
        );
        let cleaner = CargoShim::cleaner_path()?;
        let mut largest = None;
        for project in projects {
            cancellation.check()?;
            if project.contains_cleaner(&cleaner) {
                continue;
            }
            let size = match self
                .validate_nested(project, filesystem, cancellation)
                .and_then(|()| project.automatic_size(filesystem))
            {
                Ok(Some(size)) => size,
                Ok(None) => continue,
                Err(Error::CleanupCancelled) => return Err(Error::CleanupCancelled),
                Err(error) => {
                    project.warn_inaccessible(&error);
                    continue;
                }
            };
            tracing::info!(target: crate::diagnostics::Diagnostics::PROGRESS_TARGET, target = %project.target.display(), size_bytes = size, "cargo-target-cleaner: measured registered target");
            if largest.is_none_or(|(_, largest_size)| size > largest_size) {
                largest = Some((project, size));
            }
        }
        if let Some((project, size)) = largest {
            tracing::info!(target: crate::diagnostics::Diagnostics::PROGRESS_TARGET, target = %project.target.display(), size_bytes = size, elapsed_seconds = started.elapsed().as_secs_f64(), "cargo-target-cleaner: selected largest target");
        } else {
            tracing::info!(target: crate::diagnostics::Diagnostics::PROGRESS_TARGET,
                "cargo-target-cleaner: no eligible registered targets; skipping free-space cleanup"
            );
        }
        Ok(largest.map(|(project, _)| project))
    }
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "ProjectFields")]
pub(super) struct Project {
    workspace: PathBuf,
    target: PathBuf,
}

impl TryFrom<ProjectFields> for Project {
    type Error = ProjectPathError;

    fn try_from(fields: ProjectFields) -> Result<Self, Self::Error> {
        if !fields.workspace.is_absolute() {
            return Err(ProjectPathError::Workspace);
        }
        if !fields.target.is_absolute() {
            return Err(ProjectPathError::Target);
        }
        Ok(Self {
            workspace: fields.workspace,
            target: fields.target,
        })
    }
}

impl Project {
    pub(super) const MANIFEST_FILE_NAME: &str = "Cargo.toml";
    pub(super) const DEFAULT_TARGET: &str = "target";
    pub(super) const RUSTC_INFO: &str = ".rustc_info.json";
    pub(super) const GIT_MARKER: &str = ".git";
    const CACHE_TAG: &str = "CACHEDIR.TAG";
    const CACHE_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
    const CACHE_COMMENT: &[u8] =
        b"\n# This file is a cache directory tag created by cargo-target-cleaner.\n";
    const BUILD_PROFILES: [&str; 2] = ["debug", "release"];
    // Cargo writes a short text marker. Never buffer an arbitrary artifact.
    const MAX_TAG_BYTES: u64 = 4096;

    pub(super) fn file_type(path: &Path) -> Result<Option<fs::FileType>, Error> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Some(metadata.file_type())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(Error::file(FileOperation::Inspect, path, source)),
        }
    }

    // A pre-existing target may contain workspace members alongside artifacts.
    // Inspect directory entries without following symlinks or running Cargo.
    fn check_for_projects(&self, cancellation: &Cancellation) -> Result<(), Error> {
        tracing::info!(
            "Checking untagged target {:?} for project files",
            self.target
        );
        let mut pending = vec![self.target.clone()];
        while let Some(directory) = pending.pop() {
            cancellation.check()?;
            let read_error = |source| Error::file(FileOperation::Read, &directory, source);
            for entry in fs::read_dir(&directory).map_err(read_error)? {
                let entry = entry.map_err(read_error)?;
                let name = entry.file_name();
                if name.eq_ignore_ascii_case(OsStr::new(Self::MANIFEST_FILE_NAME))
                    || name.eq_ignore_ascii_case(OsStr::new(Self::GIT_MARKER))
                {
                    return Err(Error::ProjectInTarget(entry.path()));
                }
                if entry.file_type().map_err(read_error)?.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        Ok(())
    }

    // The cache tag alone is not a build artifact. Zero-byte files still count.
    pub(super) fn is_empty(&self) -> Result<bool, Error> {
        let path = self.target();
        let read_error = |source| Error::file(FileOperation::Read, path, source);
        for entry in fs::read_dir(path).map_err(read_error)? {
            let entry = entry.map_err(read_error)?;
            if entry.file_name() != Self::CACHE_TAG
                || !entry.file_type().map_err(read_error)?.is_file()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn manual_mode(&self, cancellation: &Cancellation) -> Result<CleanTarget, Error> {
        if Self::cache_tag(&self.target)?.is_some() {
            return Ok(CleanTarget::Tagged);
        }
        self.verify_untagged(cancellation)?;
        Ok(CleanTarget::UntaggedWorkspace)
    }

    // Only the confirmed manual recovery path can proceed without a tag.
    fn verify_untagged(&self, cancellation: &Cancellation) -> Result<(), Error> {
        if self.target != self.workspace.join(Self::DEFAULT_TARGET)
            || !Self::file_type(&self.target)?.is_some_and(|kind| kind.is_dir())
        {
            return Err(Error::InvalidCacheTag(self.target.clone()));
        }
        self.check_for_projects(cancellation)?;
        if !Self::file_type(&self.target.join(Self::RUSTC_INFO))?.is_some_and(|kind| kind.is_file())
        {
            return Err(Error::InvalidCacheTag(self.target.clone()));
        }
        for profile in Self::BUILD_PROFILES {
            let directory = self.target.join(profile);
            if Self::file_type(&directory)?.is_some_and(|kind| kind.is_dir())
                && Self::file_type(&directory.join(".fingerprint"))?
                    .is_some_and(|kind| kind.is_dir())
                && Self::file_type(&directory.join(".cargo-lock"))?
                    .is_some_and(|kind| kind.is_file())
            {
                return Ok(());
            }
        }
        Err(Error::InvalidCacheTag(self.target.clone()))
    }

    // Reject malformed and non-regular markers, including dangling symlinks.
    // Only a missing marker can qualify for untagged recovery.
    fn cache_tag(target: &Path) -> Result<Option<Vec<u8>>, Error> {
        let path = target.join(Self::CACHE_TAG);
        let Some(kind) = Self::file_type(&path)? else {
            return Ok(None);
        };
        if !kind.is_file() {
            return Err(Error::InvalidCacheTag(target.to_owned()));
        }
        let mut contents = Vec::new();
        fs::File::open(&path)
            .and_then(|file| {
                file.take(Self::MAX_TAG_BYTES + 1)
                    .read_to_end(&mut contents)
            })
            .map_err(|source| Error::file(FileOperation::Read, &path, source))?;
        if contents.len() as u64 > Self::MAX_TAG_BYTES
            || !contents
                .strip_prefix(Self::CACHE_SIGNATURE)
                .is_some_and(|rest| {
                    rest.is_empty() || rest.starts_with(b"\n") || rest.starts_with(b"\r\n")
                })
        {
            return Err(Error::InvalidCacheTag(target.to_owned()));
        }
        Ok(Some(contents))
    }

    pub(super) fn has_cargo_tag(target: &Path) -> Result<bool, Error> {
        const CARGO_COMMENT: &[u8] = b"cache directory tag created by cargo";
        Ok(Self::cache_tag(target)?.is_some_and(|tag| {
            tag.windows(CARGO_COMMENT.len())
                .any(|part| part == CARGO_COMMENT)
        }))
    }

    fn automatic_size(&self, filesystem: FilesystemId) -> Result<Option<u64>, Error> {
        if self.revalidate()? != Some(filesystem) || Self::cache_tag(&self.target)?.is_none() {
            return Ok(None);
        }
        self.measured_size().map(Some)
    }

    pub(super) fn validate_cleanup(
        &self,
        filesystem: FilesystemId,
        mode: CleanTarget,
        cancellation: &Cancellation,
    ) -> Result<Option<Vec<u8>>, Error> {
        if self.revalidate()? != Some(filesystem) {
            return Err(Error::RegistrationChanged(self.target.clone()));
        }
        match (mode, Self::cache_tag(&self.target)?) {
            (CleanTarget::Tagged, Some(tag)) => Ok(Some(tag)),
            (CleanTarget::UntaggedWorkspace, None) => {
                self.verify_untagged(cancellation)?;
                Ok(None)
            }
            _ => Err(Error::InvalidCacheTag(self.target.clone())),
        }
    }

    pub(super) fn restore_target(&self, tag: Option<&[u8]>, cleaned: bool) -> Result<(), Error> {
        match fs::create_dir(&self.target) {
            Ok(()) => {}
            // Never install a marker into an existing or partially cleaned target.
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists && self.target.is_dir() =>
            {
                return Ok(());
            }
            Err(source) => return Err(Error::file(FileOperation::Create, &self.target, source)),
        }
        if cleaned || tag.is_some() {
            let path = self.target.join(Self::CACHE_TAG);
            fs::File::create_new(&path)
                .and_then(|mut file| match tag {
                    Some(contents) => file.write_all(contents),
                    None => {
                        file.write_all(Self::CACHE_SIGNATURE)?;
                        file.write_all(Self::CACHE_COMMENT)
                    }
                })
                .map_err(|source| Error::file(FileOperation::Write, &path, source))?;
        }
        Ok(())
    }

    pub(super) fn warn_inaccessible(&self, error: &Error) {
        tracing::warn!(workspace = %self.workspace.display(), target = %self.target.display(),
            "cargo-target-cleaner: skipping inaccessible registered project: {error}");
    }

    // Registration stores canonical destinations, including intentional symlinks.
    // Never adopt a new destination when refreshing an existing registration.
    pub(super) fn revalidate(&self) -> Result<Option<FilesystemId>, Error> {
        if Self::resolve(&self.workspace, &self.target)?.as_ref() != Some(self) {
            return Ok(None);
        }
        FilesystemId::resolve(&self.target).map(Some)
    }

    pub(super) fn eligible_size(&self, filesystem: FilesystemId) -> Result<Option<u64>, Error> {
        if self.revalidate()? != Some(filesystem) {
            return Ok(None);
        }
        self.measured_size().map(Some)
    }

    fn measured_size(&self) -> Result<u64, Error> {
        tracing::info!(target: crate::diagnostics::Diagnostics::PROGRESS_TARGET, target = %self.target.display(), "cargo-target-cleaner: measuring registered target");
        Self::target_size(&self.target, None)
    }

    pub(super) fn resolve(workspace: &Path, target: &Path) -> Result<Option<Self>, Error> {
        // Stored paths must be absolute; relative entries must never select a
        // target according to a later caller's working directory.
        if !workspace.is_absolute() || !target.is_absolute() {
            return Ok(None);
        }
        for (path, directory) in [
            (workspace.join(Self::MANIFEST_FILE_NAME), false),
            (target.to_owned(), true),
        ] {
            match fs::metadata(&path) {
                Ok(metadata)
                    if metadata.is_dir() == directory && (directory || metadata.is_file()) => {}
                Ok(_) => return Ok(None),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(Error::file(FileOperation::Inspect, &path, error)),
            }
        }
        let workspace = workspace
            .canonicalize()
            .map_err(|source| Error::file(FileOperation::Resolve, workspace, source))?;
        let target = target
            .canonicalize()
            .map_err(|source| Error::file(FileOperation::Resolve, target, source))?;
        Ok(Some(Self { workspace, target }))
    }

    pub(super) fn target(&self) -> &Path {
        &self.target
    }

    pub(super) fn contains_cleaner(&self, cleaner: &Path) -> bool {
        if cleaner.starts_with(&self.target) {
            tracing::warn!(target = %self.target.display(), "cargo-target-cleaner: skipping automatic cleanup of the target containing the running cleaner");
            return true;
        }
        false
    }

    fn is_nested_in(&self, parent: &Self) -> bool {
        self.target != parent.target && self.target.starts_with(&parent.target)
    }

    pub(super) fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub(super) fn is_current(&self, workspace: &Path, target: &Path) -> Result<bool, Error> {
        Ok(Self::resolve(workspace, target)?.as_ref() == Some(self))
    }

    pub(super) fn target_size(root: &Path, stop_after: Option<u64>) -> Result<u64, Error> {
        let root = match root.canonicalize() {
            Ok(root) => root,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(Error::file(FileOperation::Resolve, root, error)),
        };
        let tag = root.join(Self::CACHE_TAG);
        let mut pending = vec![root];
        let mut size = 0_u64;
        while let Some(path) = pending.pop() {
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(Error::file(FileOperation::Inspect, &path, error)),
            };
            if metadata.is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                for entry in fs::read_dir(&path)
                    .map_err(|error| Error::file(FileOperation::Read, &path, error))?
                {
                    pending.push(
                        entry
                            .map_err(|error| Error::file(FileOperation::Read, &path, error))?
                            .path(),
                    );
                }
            } else if metadata.is_file() && path != tag {
                size = size.saturating_add(metadata.len());
                if stop_after.is_some_and(|limit| size > limit) {
                    return Ok(size);
                }
            }
        }
        Ok(size)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectFields {
    workspace: PathBuf,
    target: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ProjectPathError {
    #[error("project workspace path must be absolute")]
    Workspace,
    #[error("project target path must be absolute")]
    Target,
}
