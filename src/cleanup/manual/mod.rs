mod menu;

use std::collections::{BTreeSet, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

use super::filesystem::FilesystemId;
use super::lock::CleanupLock;
use super::registry::{Project, Registry};
use super::supervisor::{Cancellation, Supervisor};
use super::{CleanTarget, Cleanup, Invocation};
use crate::error::Error;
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

    fn is_nested_in(&self, paths: &HashSet<&Path>) -> bool {
        self.project
            .target()
            .ancestors()
            .skip(1)
            .any(|parent| paths.contains(parent))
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
    nested: Vec<Target>,
    failed_inspections: Vec<PathBuf>,
}

impl Manual {
    fn nested_indices(&self, selected: &BTreeSet<usize>) -> HashSet<usize> {
        let paths = selected
            .iter()
            .filter_map(|&index| self.targets.get(index))
            .map(|target| target.project.target())
            .collect();
        self.targets
            .iter()
            .enumerate()
            .filter(|(_, target)| target.is_nested_in(&paths))
            .map(|(index, _)| index)
            .collect()
    }

    fn inspect_selected(&mut self, mut selected: BTreeSet<usize>) {
        // A recursive clean also removes unselected descendants.
        let nested = self.nested_indices(&selected);
        let cancellation = Cancellation::default();
        for (index, target) in self.targets.iter_mut().enumerate() {
            if !selected.contains(&index) && !nested.contains(&index) {
                continue;
            }
            match target.project.manual_mode(&cancellation) {
                Ok(mode) => target.mode = mode,
                Err(error) => {
                    selected.remove(&index);
                    self.failed_inspections
                        .push(target.project.target().to_owned());
                    tracing::error!("Skipping {:?}: {error}", target.project.target());
                }
            }
        }

        // Exclude every ancestor of a rejected target before collapsing the
        // remaining selection. A valid sibling can still be cleaned on its own.
        selected.retain(|&index| {
            let Some(target) = self.targets.get(index) else {
                return false;
            };
            let path = target.project.target();
            if let Some(child) = self
                .failed_inspections
                .iter()
                .find(|child| child.starts_with(path))
            {
                tracing::error!(
                    "Skipping {path:?} because nested target {child:?} failed inspection"
                );
                return false;
            }
            true
        });
        let nested = self.nested_indices(&selected);
        for (index, target) in std::mem::take(&mut self.targets).into_iter().enumerate() {
            if nested.contains(&index) {
                self.nested.push(target);
            } else if selected.contains(&index) {
                self.targets.push(target);
            }
        }
    }

    fn total_bytes<'a>(targets: impl Iterator<Item = &'a Target> + Clone) -> u64 {
        let paths = targets
            .clone()
            .map(|target| target.project.target())
            .collect();
        targets
            .filter(|target| !target.is_nested_in(&paths))
            .fold(0_u64, |sum, target| sum.saturating_add(target.bytes))
    }

    fn registered() -> Result<Self, Error> {
        let registry = Registry::load()?;
        let total = registry.len();
        let mut failed_inspections = Vec::new();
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
                    failed_inspections.push(project.target().to_owned());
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
            nested: Vec::new(),
            failed_inspections,
        })
    }

    fn status(&self) -> ExitCode {
        if self.failed_inspections.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }

    pub(crate) fn list(paths: PathOptions) -> Result<ExitCode, Error> {
        let listing = Self::registered()?;
        if listing.targets.is_empty() && !listing.failed_inspections.is_empty() {
            tracing::error!("Could not measure any registered target.");
        } else {
            Menu::show(&listing.targets, paths)?;
        }
        Ok(listing.status())
    }

    pub(crate) fn clean(mode: Option<CleanMode>, paths: PathOptions) -> Result<ExitCode, Error> {
        let mut selection = match mode {
            Some(CleanMode::Current) => Self {
                source: Source::Current,
                targets: Target::current()?.into_iter().collect(),
                nested: Vec::new(),
                failed_inspections: Vec::new(),
            },
            _ => Self::registered()?,
        };
        if selection.targets.is_empty() {
            if !selection.failed_inspections.is_empty() {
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
            match target.project.is_empty() {
                Ok(empty) => !empty,
                Err(error) => {
                    selection
                        .failed_inspections
                        .push(target.project.target().to_owned());
                    target.project.warn_inaccessible(&error);
                    false
                }
            }
        });
        if selection.targets.is_empty() {
            if selection.failed_inspections.is_empty() {
                tracing::info!("No build artifacts to clean.");
            }
            return Ok(selection.status());
        }
        let selected = match mode {
            None => Menu::choose(&selection.targets, paths)?,
            Some(CleanMode::Largest) => BTreeSet::from([0]),
            Some(CleanMode::All | CleanMode::Current) => (0..selection.targets.len()).collect(),
        };
        selection.inspect_selected(selected);
        if selection.targets.is_empty() && !selection.failed_inspections.is_empty() {
            return Ok(ExitCode::FAILURE);
        }
        if selection.targets.is_empty()
            || !Menu::confirm(&selection.targets, &selection.nested, paths)?
        {
            tracing::info!("Cleanup cancelled.");
            return Ok(selection.status());
        }
        let mut request = serde_json::to_vec(&selection).map_err(Error::SelectionTransfer)?;
        request.push(b'\n');
        Supervisor::manual(&request)
    }

    fn clean_target(
        &self,
        target: &Target,
        registry: Option<&Registry>,
        cleanup: &Cleanup,
    ) -> Result<(), Error> {
        target.revalidate(registry, &cleanup.cancellation)?;
        if let Some(registry) = registry {
            for child in &self.nested {
                if child.project.target().starts_with(target.project.target()) {
                    child.revalidate(Some(registry), &cleanup.cancellation)?;
                    child.project.validate_cleanup(
                        child.filesystem,
                        child.mode,
                        &cleanup.cancellation,
                    )?;
                }
            }
            // A scan can register new descendants while the prompt is open.
            // Empty targets were omitted from the preview and may have since been rebuilt.
            for project in registry.nested_in(&target.project) {
                if !self.nested.iter().any(|child| child.project == *project)
                    && !project.is_empty()?
                {
                    return Err(Error::RegistrationChanged(project.target().to_owned()));
                }
            }
        }
        cleanup.clean_project(&target.project, target.filesystem, target.mode, None)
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
        let mut failed = selection.failed_inspections.len();
        for target in &selection.targets {
            cleanup.cancellation.check()?;
            match selection.clean_target(target, registry.as_ref(), &cleanup) {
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
