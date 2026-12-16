mod menu;

use std::collections::HashSet;
use std::io;
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

use super::filesystem::FilesystemId;
use super::lock::CleanupLock;
use super::registry::{Project, Registry};
use super::supervisor::{Cancellation, Supervisor};
use super::{CleanTarget, Cleanup, Invocation};
use crate::error::{Error, FileOperation};
use menu::Menu;
pub(crate) use menu::PathOptions;

#[derive(Clone, Copy, clap::ValueEnum)]
pub(crate) enum CleanMode {
    /// Clean every registered target across filesystems.
    All,
    /// Clean the largest registered target across filesystems.
    Largest,
    /// Clean the current Cargo workspace, even if unregistered.
    Current,
}

#[derive(Deserialize, Serialize)]
struct Target {
    project: Project,
    filesystem: FilesystemId,
    bytes: u64,
    mode: CleanTarget,
}

impl Target {
    // The cache tag alone is not a build artifact. Zero-byte files still count.
    fn is_empty(&self) -> Result<bool, Error> {
        let path = self.project.target();
        let read_error = |source| Error::file(FileOperation::Read, path, source);
        for entry in std::fs::read_dir(path).map_err(read_error)? {
            let entry = entry.map_err(read_error)?;
            if entry.file_name() != Project::CACHE_TAG
                || !entry.file_type().map_err(read_error)?.is_file()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn current() -> Result<Option<Self>, Error> {
        let workspace = Invocation::default().workspace(None)?;
        let Some(project) =
            Project::resolve(&workspace.workspace_root, &workspace.target_directory)?
        else {
            return Ok(None);
        };
        let filesystem = FilesystemId::resolve(project.target())?;
        let bytes = Menu::measuring(project.workspace(), 1, 1, || {
            Project::target_size(project.target(), None)
        })?;
        Ok(Some(Self {
            project,
            filesystem,
            bytes,
            mode: CleanTarget::Tagged,
        }))
    }

    fn revalidate(
        &self,
        registry: Option<&Registry>,
        cancellation: &Cancellation,
    ) -> Result<(), Error> {
        if let Some(registry) = registry {
            if registry.contains(self.filesystem, &self.project) {
                return Ok(());
            }
        } else {
            let workspace = Invocation::default().workspace(Some(cancellation))?;
            if self
                .project
                .is_current(&workspace.workspace_root, &workspace.target_directory)?
            {
                return Ok(());
            }
        }
        Err(Error::RegistrationChanged(self.project.target().to_owned()))
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
enum Source {
    Registry,
    Current,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Manual {
    source: Source,
    targets: Vec<Target>,
    failed_inspections: usize,
}

impl Manual {
    fn inspect_selected(&mut self) {
        let cancellation = Cancellation::default();
        self.targets
            .retain_mut(|target| match target.project.manual_mode(&cancellation) {
                Ok(mode) => {
                    target.mode = mode;
                    true
                }
                Err(error) => {
                    self.failed_inspections += 1;
                    tracing::error!("Skipping {:?}: {error}", target.project.target());
                    false
                }
            });
    }

    // A target's measured size already includes every nested target. Only
    // consider ancestors in this selection so a child can be cleaned alone.
    fn nested_indices<'a>(targets: impl Iterator<Item = &'a Target> + Clone) -> HashSet<usize> {
        let paths: HashSet<_> = targets
            .clone()
            .map(|target| target.project.target())
            .collect();
        targets
            .enumerate()
            .filter_map(|(index, target)| {
                target
                    .project
                    .target()
                    .ancestors()
                    .skip(1)
                    .any(|parent| paths.contains(parent))
                    .then_some(index)
            })
            .collect()
    }

    fn total_bytes<'a>(targets: impl Iterator<Item = &'a Target> + Clone) -> u64 {
        let nested = Self::nested_indices(targets.clone());
        targets
            .enumerate()
            .filter(|(index, _)| !nested.contains(index))
            .fold(0_u64, |sum, (_, target)| sum.saturating_add(target.bytes))
    }

    fn remove_nested(&mut self) {
        let nested = Self::nested_indices(self.targets.iter());
        if !nested.is_empty() {
            self.targets = self
                .targets
                .drain(..)
                .enumerate()
                .filter_map(|(index, target)| (!nested.contains(&index)).then_some(target))
                .collect();
        }
    }

    fn registered() -> Result<Self, Error> {
        let registry = Registry::load()?;
        let total = registry.len();
        let mut failed_inspections = 0;
        let mut targets = Vec::with_capacity(total);
        for (index, (filesystem, project)) in registry.into_projects().enumerate() {
            match Menu::measuring(project.workspace(), index + 1, total, || {
                project.eligible_size(filesystem)
            }) {
                Ok(Some(bytes)) => targets.push(Target {
                    project,
                    filesystem,
                    bytes,
                    mode: CleanTarget::Tagged,
                }),
                Ok(None) => {}
                Err(error @ Error::Output(_)) => return Err(error),
                Err(error) => {
                    failed_inspections += 1;
                    project.warn_inaccessible(&error);
                }
            }
        }
        targets.sort_unstable_by(|a, b| {
            b.bytes
                .cmp(&a.bytes)
                .then_with(|| a.project.target().cmp(b.project.target()))
        });
        Ok(Self {
            source: Source::Registry,
            targets,
            failed_inspections,
        })
    }

    fn status(&self) -> ExitCode {
        if self.failed_inspections == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }

    pub(crate) fn list(paths: PathOptions) -> Result<ExitCode, Error> {
        let listing = Self::registered()?;
        Menu::show(&listing.targets, paths)?;
        Ok(ExitCode::SUCCESS)
    }

    pub(crate) fn clean(mode: Option<CleanMode>, paths: PathOptions) -> Result<ExitCode, Error> {
        let mut selection = match mode {
            Some(CleanMode::Current) => Self {
                source: Source::Current,
                targets: Target::current()?.into_iter().collect(),
                failed_inspections: 0,
            },
            _ => Self::registered()?,
        };
        if selection.targets.is_empty() {
            if selection.failed_inspections != 0 {
                return Ok(ExitCode::FAILURE);
            }
            match selection.source {
                Source::Current => tracing::info!("No target directory exists for this workspace."),
                Source::Registry => Menu::show(&selection.targets, paths)?,
            }
            return Ok(ExitCode::SUCCESS);
        }
        selection.targets.retain(|target| {
            if target.bytes != 0 {
                return true;
            }
            match target.is_empty() {
                Ok(empty) => !empty,
                Err(error) => {
                    selection.failed_inspections += 1;
                    target.project.warn_inaccessible(&error);
                    false
                }
            }
        });
        if selection.targets.is_empty() {
            if selection.failed_inspections == 0 {
                tracing::info!("No build artifacts to clean.");
            }
            return Ok(selection.status());
        }
        match mode {
            None => selection.targets = Menu::choose(selection.targets, paths)?,
            Some(CleanMode::Largest) => selection.targets.truncate(1),
            Some(CleanMode::All | CleanMode::Current) => {}
        }
        selection.inspect_selected();
        selection.remove_nested();
        if selection.targets.is_empty() && selection.failed_inspections != 0 {
            return Ok(ExitCode::FAILURE);
        }
        if selection.targets.is_empty() || !Menu::confirm(&selection.targets, paths)? {
            tracing::info!("Cleanup cancelled.");
            return Ok(selection.status());
        }
        let mut request = serde_json::to_vec(&selection).map_err(Error::SelectionTransfer)?;
        request.push(b'\n');
        Supervisor::manual(&request)
    }

    pub(crate) fn worker() -> Result<ExitCode, Error> {
        let mut request = String::new();
        io::stdin().read_line(&mut request).map_err(Error::Input)?;
        if !request.ends_with('\n') {
            return Err(Error::CleanupCancelled);
        }
        let selection: Self = serde_json::from_str(&request).map_err(Error::SelectionTransfer)?;
        let cleanup = Cleanup {
            cancellation: Cancellation::monitor_parent()?,
        };
        let _lock = CleanupLock::try_acquire()?.ok_or(Error::CleanupBusy)?;
        let registry = match selection.source {
            Source::Registry => Some(Registry::load()?),
            Source::Current => None,
        };
        let mut cleaned = 0;
        let mut failed = selection.failed_inspections;
        for target in selection.targets {
            cleanup.cancellation.check()?;
            let result = target
                .revalidate(registry.as_ref(), &cleanup.cancellation)
                .and_then(|()| {
                    cleanup.clean_project(&target.project, target.filesystem, target.mode)
                });
            match result {
                Ok(()) => cleaned += 1,
                Err(Error::CleanupCancelled) => return Err(Error::CleanupCancelled),
                Err(error) => {
                    failed = failed.saturating_add(1);
                    tracing::error!("Failed to clean {:?}: {error}", target.project.target());
                }
            }
        }
        tracing::info!("Cleanup complete. Cleaned {cleaned}, failed {failed}.");
        Ok(if failed == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }
}
