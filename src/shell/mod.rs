mod config;
mod installation;
mod migration;

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::error::{Error, FileOperation};
use crate::shim::CargoShim;
use config::ShellConfig;

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ShellKind {
    Bash,
    Cmd,
    Elvish,
    Fish,
    Ion,
    Nu,
    #[value(name = "powershell", alias = "pwsh")]
    PowerShell,
    Tcsh,
    Xonsh,
    Zsh,
}

impl ShellKind {
    const POSIX: &str = r#"case "$PATH:" in
    "$HOME/.cargo-target-cleaner/bin:"*) ;;
    *) export PATH="$HOME/.cargo-target-cleaner/bin:$PATH" ;;
esac
"#;

    fn detect() -> Result<Self, Error> {
        let Some(shell) = env::var_os("SHELL").filter(|value| !value.is_empty()) else {
            return Ok(if cfg!(windows) {
                Self::PowerShell
            } else {
                Self::Bash
            });
        };
        let path = PathBuf::from(shell);
        path.file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| Self::from_str(name, true).ok())
            .ok_or(Error::UnknownShell(path))
    }

    pub(crate) fn setup(shell: Option<Self>) -> Result<String, Error> {
        let shell = match shell {
            Some(shell) => shell,
            None => Self::detect()?,
        };
        let mut config = ShellConfig::lock_and_load()?;
        crate::cleanup::Config::setup()?;
        let paths = shell.profiles()?;
        config.install(shell, &paths)?;
        Ok(format!(
            "Installed Cargo shim in {}. Updated {}. Start a new session to use the shim.\n",
            CargoShim::directory()?.display(),
            paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }

    pub(crate) fn remove(shell: Option<Self>) -> Result<String, Error> {
        let mut config = ShellConfig::lock_and_load()?;
        config.remove(shell)?;
        if config.is_empty() {
            Ok("Removed Cargo shim and PATH setup. Start a new session.\n".into())
        } else {
            Ok("Other shells still use the Cargo shim. Start a new session.\n".into())
        }
    }

    fn exists(path: &Path) -> Result<bool, Error> {
        path.try_exists()
            .map_err(|source| Error::file(FileOperation::Inspect, path, source))
    }

    fn script(self) -> &'static str {
        match self {
            Self::Bash | Self::Zsh => Self::POSIX,
            Self::Cmd => {
                r#"os.setenv("PATH", os.getenv("HOME") .. [[\.cargo-target-cleaner\bin;]] .. os.getenv("PATH"))
"#
            }
            Self::Elvish => "set paths = [~/.cargo-target-cleaner/bin $@paths]\n",
            Self::Fish => {
                r#"if test "$PATH[1]" != "$HOME/.cargo-target-cleaner/bin"
    set -gx PATH "$HOME/.cargo-target-cleaner/bin" $PATH
end
"#
            }
            Self::Ion => "export PATH = \"$HOME/.cargo-target-cleaner/bin:$PATH\"\n",
            Self::Nu => {
                "$env.PATH = ($env.PATH | prepend ($env.HOME | path join '.cargo-target-cleaner' 'bin'))\n"
            }
            Self::PowerShell => {
                "$env:PATH = (Join-Path $env:HOME '.cargo-target-cleaner/bin') + [IO.Path]::PathSeparator + $env:PATH\n"
            }
            Self::Tcsh => "set path = ( \"$HOME/.cargo-target-cleaner/bin\" $path:q )\n",
            Self::Xonsh => "$PATH.insert(0, $HOME + '/.cargo-target-cleaner/bin')\n",
        }
    }

    fn profiles(self) -> Result<Vec<PathBuf>, Error> {
        let home = env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .ok_or(Error::MissingHome)?;
        let paths = match self {
            Self::Bash => {
                // Login Bash reads only the first available profile. Never
                // create a higher priority file that would hide the user's own.
                let mut profile = home.join(".profile");
                for name in [".bash_profile", ".bash_login"] {
                    let path = home.join(name);
                    if Self::exists(&path)? {
                        profile = path;
                        break;
                    }
                }
                vec![home.join(".bashrc"), profile]
            }
            Self::Zsh => {
                let directory = env::var_os("ZDOTDIR")
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or(home);
                vec![directory.join(".zshenv"), directory.join(".zshrc")]
            }
            Self::Cmd => {
                let directory = env::var_os("CLINK_PROFILE")
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from)
                    .or_else(|| {
                        env::var_os("LOCALAPPDATA")
                            .filter(|dir| !dir.is_empty())
                            .map(|dir| PathBuf::from(dir).join("clink"))
                    })
                    .ok_or(Error::MissingClinkDirectory)?;
                vec![directory.join("cargo-target-cleaner.lua")]
            }
            Self::Elvish => vec![ShellConfig::config_home()?.join("elvish/rc.elv")],
            Self::Fish => {
                vec![ShellConfig::config_home()?.join("fish/conf.d/cargo-target-cleaner.fish")]
            }
            Self::Ion => vec![ShellConfig::config_home()?.join("ion/initrc")],
            Self::Nu => {
                let directory = ShellConfig::config_home()?;
                #[cfg(target_os = "macos")]
                let directory =
                    if env::var_os("XDG_CONFIG_HOME").is_none_or(|value| value.is_empty()) {
                        home.join("Library/Application Support")
                    } else {
                        directory
                    };
                vec![directory.join("nushell/config.nu")]
            }
            Self::PowerShell => vec![Self::powershell_profile()?],
            Self::Tcsh => {
                let path = home.join(".tcshrc");
                let fallback = home.join(".cshrc");
                vec![if Self::exists(&path)? || !Self::exists(&fallback)? {
                    path
                } else {
                    fallback
                }]
            }
            Self::Xonsh => vec![home.join(".xonshrc")],
        };
        paths
            .into_iter()
            .map(|path| {
                std::path::absolute(&path)
                    .map_err(|source| Error::file(FileOperation::Resolve, &path, source))
            })
            .collect()
    }

    fn powershell_profile() -> Result<PathBuf, Error> {
        let output = Command::new("pwsh")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::Write($PROFILE.CurrentUserAllHosts)",
            ])
            .output()
            .map_err(Error::PowerShellProfile)?;
        if !output.status.success() {
            return Err(Error::PowerShellProfileFailed {
                status: output.status,
                stderr: output.stderr,
            });
        }
        let profile = String::from_utf8(output.stdout).map_err(Error::ProfileEncoding)?;
        if profile.is_empty() {
            return Err(Error::EmptyPowerShellProfile);
        }
        Ok(PathBuf::from(profile))
    }
}
