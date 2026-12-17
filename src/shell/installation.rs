use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::cleanup::Config;
use crate::error::{Error, FileOperation};
use crate::shim::CargoShim;

// A second link outside PATH records the installation independently of the
// currently running cleaner. A Unix link can be compared even if its target
// disappeared. A Windows hard link keeps the original file identity alive.
pub(super) struct Installation {
    shim: PathBuf,
    owner: PathBuf,
}

impl Installation {
    const OWNER: &str = "shim-owner";

    pub(super) fn locate() -> Result<Self, Error> {
        Ok(Self {
            shim: CargoShim::directory()?.join(CargoShim::NAME),
            owner: Config::state_directory()?.join(Self::OWNER),
        })
    }

    fn exists(path: &Path) -> Result<bool, Error> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                #[cfg(unix)]
                let valid = metadata.is_symlink();
                #[cfg(windows)]
                let valid = metadata.is_file();
                if !valid {
                    return Err(Error::ShimConflict(path.to_owned()));
                }
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(Error::file(FileOperation::Inspect, path, source)),
        }
    }

    #[cfg(unix)]
    fn target(path: &Path) -> Result<PathBuf, Error> {
        fs::read_link(path).map_err(|source| Error::file(FileOperation::Read, path, source))
    }

    fn points_to(link: &Path, executable: &Path) -> Result<bool, Error> {
        #[cfg(unix)]
        {
            Ok(Self::target(link)? == executable)
        }
        #[cfg(windows)]
        {
            same_file::is_same_file(link, executable)
                .map_err(|source| Error::file(FileOperation::Inspect, link, source))
        }
    }

    // Reject a replaced cargo before making any changes to the profiles.
    pub(super) fn verify(&self) -> Result<(), Error> {
        let recorded = Self::exists(&self.owner)?;
        if !Self::exists(&self.shim)? {
            if recorded
                && !Self::points_to(
                    &self.owner,
                    &env::current_exe().map_err(Error::CurrentExecutable)?,
                )?
            {
                return Err(Error::ShimConflict(self.owner.clone()));
            }
            return Ok(());
        }
        let owned = if recorded {
            #[cfg(unix)]
            let target = Self::target(&self.owner)?;
            #[cfg(windows)]
            let target = &self.owner;
            Self::points_to(&self.shim, target.as_path())?
        } else {
            Self::points_to(
                &self.shim,
                &env::current_exe().map_err(Error::CurrentExecutable)?,
            )?
        };
        if !owned {
            return Err(Error::ShimConflict(self.shim.clone()));
        }
        Ok(())
    }

    fn link(executable: &Path, path: &Path) -> Result<(), Error> {
        #[cfg(unix)]
        let result = std::os::unix::fs::symlink(executable, path);
        #[cfg(windows)]
        let result = fs::hard_link(executable, path);
        result.map_err(|source| Error::file(FileOperation::Create, path, source))
    }

    pub(super) fn install(&self) -> Result<(), Error> {
        self.verify()?;
        let directory = CargoShim::directory()?;
        fs::create_dir_all(&directory)
            .map_err(|source| Error::file(FileOperation::Create, &directory, source))?;
        let executable = env::current_exe().map_err(Error::CurrentExecutable)?;
        let installed = Self::exists(&self.shim)?;
        let recorded = Self::exists(&self.owner)?;
        if !installed || Self::points_to(&self.shim, &executable)? {
            if !installed {
                Self::link(&executable, &self.shim)?;
            }
            if !recorded {
                Self::link(&executable, &self.owner)?;
            }
            return Ok(());
        }

        // Stage both new links before replacing either live link. Retain the
        // old link for rollback if publishing the new ownership record fails.
        let staging = tempfile::tempdir_in(&directory)
            .map_err(|source| Error::file(FileOperation::Create, &directory, source))?;
        let shim = staging.path().join(CargoShim::NAME);
        let owner = staging.path().join(Self::OWNER);
        Self::link(&executable, &shim)?;
        Self::link(&executable, &owner)?;
        let old = staging.path().join("previous");
        #[cfg(unix)]
        let target = Self::target(&self.shim)?;
        #[cfg(windows)]
        let target = &self.shim;
        Self::link(target.as_path(), &old)?;
        Self::replace(&shim, &self.shim)?;
        if let Err(error) = Self::replace(&owner, &self.owner) {
            Self::replace(&old, &self.shim)?;
            return Err(error);
        }
        Ok(())
    }

    fn replace(source: &Path, destination: &Path) -> Result<(), Error> {
        fs::rename(source, destination)
            .map_err(|source| Error::file(FileOperation::Write, destination, source))
    }

    pub(super) fn remove(&self) -> Result<(), Error> {
        self.verify()?;
        for path in [&self.shim, &self.owner] {
            if Self::exists(path)? {
                fs::remove_file(path)
                    .map_err(|source| Error::file(FileOperation::Remove, path, source))?;
            }
        }
        Ok(())
    }
}
