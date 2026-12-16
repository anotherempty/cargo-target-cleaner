use std::fs;
use std::io;
use std::path::Path;

use super::ShellKind;
use crate::error::{Error, FileOperation};

pub(super) struct PreviousWrapper;

impl PreviousWrapper {
    const POWERSHELL_FILE: &str = "cargo-target-cleaner.ps1";
    const POWERSHELL_SCRIPT: &str = r#"if ($MyInvocation.ExpectingInput) {
    $input | & (Get-Command cargo-target-cleaner -CommandType Application -TotalCount 1 -ErrorAction Stop) exec -- @args
} else {
    & (Get-Command cargo-target-cleaner -CommandType Application -TotalCount 1 -ErrorAction Stop) exec -- @args
}
exit $LASTEXITCODE
"#;

    // These are the exact profile entries installed before the PATH shim.
    pub(super) fn script(shell: ShellKind) -> &'static str {
        match shell {
            ShellKind::Bash | ShellKind::Zsh => {
                "cargo() {\n    command cargo-target-cleaner exec -- \"$@\"\n}\n"
            }
            ShellKind::Cmd => {
                "if not os.setalias('cargo', 'cargo-target-cleaner exec -- $*') then\n    error('cargo-target-cleaner: cannot set cargo alias')\nend\n"
            }
            ShellKind::Elvish => "fn cargo {|@args| e:cargo-target-cleaner exec -- $@args }\n",
            ShellKind::Fish => {
                "function cargo --wraps cargo\n    command cargo-target-cleaner exec -- $argv\nend\n"
            }
            ShellKind::Ion => "alias cargo = \"cargo-target-cleaner exec --\"\n",
            ShellKind::Nu => {
                "def --wrapped cargo [...args] {\n    ^cargo-target-cleaner exec -- ...$args\n}\n"
            }
            ShellKind::PowerShell => {
                "Set-Alias -Name cargo -Value (Join-Path $PSScriptRoot 'cargo-target-cleaner.ps1') -Scope Global\n"
            }
            ShellKind::Tcsh => "alias cargo 'cargo-target-cleaner exec --'\n",
            ShellKind::Xonsh => "aliases['cargo'] = ['cargo-target-cleaner', 'exec', '--']\n",
        }
    }

    // Only retire the helper after replacing the alias in the profile.
    // A user-edited script or symlink belongs to the user.
    pub(super) fn remove_powershell_helper(profile: &Path, contents: &str) -> Result<(), Error> {
        if contents
            .to_ascii_lowercase()
            .contains(Self::POWERSHELL_FILE)
        {
            return Ok(());
        }
        let path = profile.with_file_name(Self::POWERSHELL_FILE);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.is_file() => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => return Err(Error::file(FileOperation::Inspect, &path, source)),
        }
        let bytes =
            fs::read(&path).map_err(|source| Error::file(FileOperation::Read, &path, source))?;
        if let Ok(contents) = std::str::from_utf8(&bytes)
            && contents.lines().eq(Self::POWERSHELL_SCRIPT.lines())
        {
            fs::remove_file(&path)
                .map_err(|source| Error::file(FileOperation::Remove, &path, source))?;
        }
        Ok(())
    }
}
