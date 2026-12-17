use std::path::Path;

use super::filesystem::FilesystemId;
use super::registry::Registry;
use super::{ByteLimit, CleanTarget, Cleanup, PolicyError, Threshold, Workspace};
use crate::error::{Error, FileOperation};
use serde::Deserialize;

pub(super) struct FreeSpacePolicy {
    limit: ByteLimit,
    selection: Selection,
}

impl FreeSpacePolicy {
    fn new(limit: ByteLimit, across_projects: bool) -> Self {
        Self {
            limit,
            selection: if across_projects {
                Selection::AcrossProjects
            } else {
                Selection::Current
            },
        }
    }

    pub(super) fn apply(
        &self,
        cleanup: &Cleanup,
        workspace: &Workspace,
        target: &Path,
    ) -> Result<Option<Registry>, Error> {
        let registry = match self.selection {
            Selection::AcrossProjects => {
                Some(Registry::register(&workspace.workspace_root, target)?)
            }
            Selection::Current => None,
        };
        let filesystem_path = FilesystemId::existing_path(target)?;
        let filesystem = FilesystemId::resolve(&filesystem_path)?;
        let available = fs2::available_space(&filesystem_path)
            .map_err(|source| Error::file(FileOperation::FreeSpace, &filesystem_path, source))?;
        tracing::info!(target: crate::diagnostics::Diagnostics::PROGRESS_TARGET,
            target = %target.display(),
            available_bytes = available,
            minimum_bytes = self.limit.get(),
            "cargo-target-cleaner: checked free disk space"
        );
        if available >= self.limit.get() {
            tracing::info!(target: crate::diagnostics::Diagnostics::PROGRESS_TARGET, "cargo-target-cleaner: free space is sufficient; skipping free-space cleanup");
            return Ok(registry);
        }
        tracing::info!(target: crate::diagnostics::Diagnostics::PROGRESS_TARGET, "cargo-target-cleaner: free space is below minimum; selecting a target to clean");
        match &registry {
            None => cleanup.clean_current(workspace, target, None)?,
            Some(registry) => {
                if let Some(project) = registry.heaviest(filesystem, &cleanup.cancellation)? {
                    cleanup.clean_project(
                        project,
                        filesystem,
                        CleanTarget::Tagged,
                        Some(registry),
                    )?;
                }
            }
        }
        Ok(registry)
    }
}

#[derive(Clone, Copy)]
enum Selection {
    Current,
    AcrossProjects,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FreeSpaceConfig {
    min_free_space_gib: u64,
    across_projects: bool,
}

impl FreeSpaceConfig {
    pub(super) fn into_policy(self) -> Result<FreeSpacePolicy, PolicyError> {
        let limit = ByteLimit::from_gib(self.min_free_space_gib, Threshold::MinFree)?;
        Ok(FreeSpacePolicy::new(limit, self.across_projects))
    }
}
