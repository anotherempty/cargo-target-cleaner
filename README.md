# cargo-target-cleaner

A Cargo wrapper that automatically frees disk space before build commands. It runs
`cargo clean` when a target exceeds its size limit or free disk space falls below
its minimum, then forwards your command to Cargo.
You can also [inspect and clean targets manually](#manual-cleanup) without
running `init` or changing your shell configuration.

## Setup

Install a prebuilt binary for Linux or macOS (x86_64 or ARM64) using
[cargo-binstall](https://github.com/cargo-bins/cargo-binstall):

```sh
cargo binstall --git https://github.com/anotherempty/cargo-target-cleaner cargo-target-cleaner
```

Or use the shell installer:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/anotherempty/cargo-target-cleaner/releases/latest/download/cargo-target-cleaner-installer.sh | sh
```

### Automatic cleanup

Automatic cleanup uses a shim, an executable named `cargo` that runs cleanup
checks before forwarding your command to the original Cargo. Any shell, script
or IDE can use it when the shim comes first on `PATH`.

To install the shim and configure a [supported shell](#shell-startup-files),
make sure Cargo and `cargo-target-cleaner` are on `PATH`, then run

```sh
cargo-target-cleaner init
```

`init` installs the shim in `~/.cargo-target-cleaner/bin` and updates your
shell's startup files to put that directory first on `PATH`. It creates the
global cleanup config if missing and leaves the original Cargo installation
in place.

Start a new session. In Bash or Zsh, `command -v cargo` should show the shim.
If an alias, shell function or toolchain manager takes precedence, remove the
conflict or prepend the shim directory after the toolchain manager starts.

### Scripts, IDEs and agents

Restart existing tools from the new session so they inherit the updated path.
A noninteractive Bash process skips normal startup files. If a job or launcher
sets its own environment, prepend the directory there. For example, in a Unix
shell script after setup, use

```sh
export PATH="$HOME/.cargo-target-cleaner/bin:$PATH"
cargo build
```

Tools that use an absolute Cargo path bypass `PATH` lookup. Configure those
tools to run the shim directly and keep the original Cargo on `PATH`.
The shim skips itself and runs the first executable Cargo on `PATH`, preserving
rustup and mise proxy names. Cargo and its children inherit
`CARGO_TARGET_CLEANER_ACTIVE=1`. If a child shell puts the shim back on
`PATH`, the shim forwards nested Cargo commands without starting another
cleanup pass.

### Shell startup files

`init` uses `SHELL` to choose which startup files to edit. If unset, it
defaults to Bash on Unix and PowerShell on Windows. To select a shell
explicitly, pass its name, for example `cargo-target-cleaner init zsh`.
Run `init` again for each additional shell. They all use the same shim.

| Shell | Argument | Files updated for PATH |
| --- | --- | --- |
| Bash | `bash` | `~/.bashrc` and the first existing file among `~/.bash_profile`, `~/.bash_login` and `~/.profile`, defaulting to `~/.profile` |
| Cmd + Clink 1.6.11+ | `cmd` | `%CLINK_PROFILE%/cargo-target-cleaner.lua`, otherwise `%LOCALAPPDATA%/clink/cargo-target-cleaner.lua` |
| Elvish 0.21+ | `elvish` | `<config>/elvish/rc.elv` |
| Fish | `fish` | `<config>/fish/conf.d/cargo-target-cleaner.fish` |
| Ion | `ion` | `<config>/ion/initrc` |
| Nushell | `nu` | `<config>/nushell/config.nu` |
| PowerShell 7.3+ | `powershell` | `$PROFILE.CurrentUserAllHosts`, located using `pwsh` |
| Tcsh | `tcsh` | `~/.tcshrc`, or existing `~/.cshrc` if `.tcshrc` is absent |
| Xonsh | `xonsh` | `~/.xonshrc` |
| Zsh | `zsh` | `.zshenv` and `.zshrc` in `$ZDOTDIR` or your home directory |

`<config>` uses `XDG_CONFIG_HOME` when set, otherwise `~/.config` on Unix or
`%APPDATA%` on Windows. Nushell defaults to `~/Library/Application Support` on macOS.
On Windows, build from source, set `HOME` to your user directory and install
the cleaner on the same volume as `HOME` for the `cargo.exe` hard link.
Clink updates interactive Cmd sessions. Batch jobs can inherit that environment.

### Removing or refreshing the shim

Run `cargo-target-cleaner uninstall` to remove all configured `PATH` entries
and the shim, then start a new session. To remove one shell's setup, pass
its name, for example `cargo-target-cleaner uninstall bash`. The shim remains
until the last shell is removed. If Bash and Zsh share a profile, the PATH
block stays until both shells are removed. Setup records the edited file paths
in `~/.cargo-target-cleaner/shells.json`. Setup and uninstall share a lock at
`~/.cargo-target-cleaner/setup.lock`. Uninstall keeps the cleaner binary,
cleanup configuration and project registry.

If you move or replace the cleaner binary, run `cargo-target-cleaner init`
again to refresh the shim. A second link at `~/.cargo-target-cleaner/shim-owner`
identifies the previous installation. Setup and uninstall refuse to replace or
delete a different Cargo executable at the shim path.

## Configuration

Global settings live in `~/.cargo-target-cleaner.toml`. Setup creates only the
`[free_space]` settings shown below; the other settings are optional:

```toml
verbose = false
max_target_size_gib = 20

[free_space]
min_free_space_gib = 100
across_projects = true
```

1. `max_target_size_gib`: clean the current target when its size exceeds this limit.
2. `free_space.min_free_space_gib`: clean when free space on the target directory's
   filesystem falls below this minimum.
3. `free_space.across_projects`: clean the largest known target on the current
   target's filesystem when `true`, or only the current project's target when
   `false`. Both free-space fields are required.
4. `verbose`: show cleanup progress and timings on stderr; defaults to `false`.

Specify thresholds as positive whole numbers in GiB. Omit `[free_space]` to disable
free-space cleanup and automatic project registration. Existing config files are preserved during setup.

For a project-specific size limit, add `.cargo-target-cleaner.toml` at the project root:

```toml
max_target_size_gib = 10
verbose = true
```

The cleaner searches upward from the current directory or, when you specify a
manifest, from its resolved directory. Like Cargo, the cleaner resolves `..`
in the manifest path before following symlinks. The nearest project configuration
sets the size limit. An empty file disables size-based cleanup. `verbose`
inherits the global setting when omitted.
`[free_space]` is global-only and cannot be set or disabled by a project config.

## Manual cleanup

1. Run `cargo-target-cleaner list` to see accessible registered targets, largest
   first, with their workspace path and estimated size.
   If no targets are registered, run `cargo-target-cleaner scan .` from your projects directory.
   If a measurement fails, `list` shows any remaining targets and exits with a failure status.
2. Run `cargo-target-cleaner clean` to choose targets. Use the arrow keys to move,
   Space to toggle a target, Enter to review and Escape to cancel. In a small
   terminal or with piped input, enter target numbers separated by commas or spaces.
3. Check the full target paths and total size. Type `y` or `yes` to confirm.
   Pressing Enter at the confirmation prompt or closing input cancels cleanup.
   If you redirect stdout while entering your choices in a terminal, the target
   tables appear on stderr alongside the prompts.

Use `cargo-target-cleaner list -v` or `cargo-target-cleaner clean -v` to show
the filesystem ID next to each path. The ID identifies the filesystem that
stores the build artifacts, even when the workspace is on a different filesystem.

You can skip the picker and go directly to confirmation with these commands.

1. `cargo-target-cleaner clean largest` selects the largest registered target
   across all filesystems.
2. `cargo-target-cleaner clean all` selects every accessible registered target
   across all filesystems.
3. `cargo-target-cleaner clean current` asks Cargo for the current workspace's
   target directory. It works from a member directory without a registry.

If a workspace's default `target` directory lacks `CACHEDIR.TAG`, manual cleanup
checks for Rust compiler metadata, Cargo fingerprints and a build lock file.
It skips the target if it finds a `Cargo.toml` or `.git` entry anywhere inside it,
including in generated output. The check does not follow symlinks.
When those checks pass, the cleaner warns you before the usual confirmation prompt.
**This deletes everything in all listed targets, including unrelated files.**
The worker repeats the checks before deletion and writes a new cache tag only
when it recreates the directory after a successful clean. A custom target always
requires a valid cache tag. Invalid or symlinked tags block cleanup.

Manual cleanup ignores automatic thresholds. Directories containing only Cargo's
`CACHEDIR.TAG` count as empty. Empty targets remain visible in `list` and are
skipped during cleanup. If you select a target and one of its subdirectories,
the total and confirmation include only the parent. You can still select the
subdirectory on its own. When cleaning from the registry, the cleaner also
checks nested targets even if you selected only the parent. If a nested target
fails inspection or revalidation, the cleaner skips its ancestors and continues
with independent selections. **Each cleanup removes all build
artifacts in the selected target, including artifacts shared by other projects.**
The worker acquires the cleanup lock after confirmation and rechecks the paths.
If measurement or inspection fails, the cleaner reports it and offers the
remaining targets for confirmation. It cleans one target at a time and returns
a failing exit status if any measurement, inspection or cleanup fails or the lock
is busy. The reported sizes are file sizes, so the actual disk space recovered
can differ.

## Scan for existing projects

Run `cargo-target-cleaner scan` to search from `/` on Unix, including mounted
filesystems, or the current drive's root on Windows. To limit the search to a
directory, run `cargo-target-cleaner scan /path/to/projects`.

The scan updates `~/.cargo-target-cleaner/projects.toml` even if automatic
registration is disabled. It merges discoveries with existing registrations,
deduplicates shared targets, removes missing entries and reports totals.
If cleanup is running when traversal finishes, the scan waits for cleanup to
finish before saving results so that temporarily missing targets stay registered.
It never runs Cargo or deletes build artifacts. **Newly registered targets with
valid cache tags are eligible for future automatic cleanup when cross-project
cleanup is enabled.**

1. A project needs a package or workspace `Cargo.toml` and an existing build
   directory containing `.rustc_info.json` or Cargo's `CACHEDIR.TAG`.
2. The scanner checks `target` or a relative `build.target-dir` inside the project
   specified in its own `.cargo/config` or `.cargo/config.toml`. Use the wrapper
   to register external, symlinked or environment-configured targets.
3. The scanner skips symlinks during traversal, recognized build directories,
   Git metadata, Cargo registry and Git caches, and Unix `/dev`, `/proc` and `/sys`.
   It counts errors in subdirectories and continues. An unreadable starting
   directory or a registry failure makes the command fail.

## How it works

1. Automatic cleanup uses a nonblocking lock at
   `~/.cargo-target-cleaner/cleanup.lock`. If another wrapper holds it, cleanup is
   skipped and the requested Cargo command runs immediately. The lock covers
   workspace resolution, fresh threshold checks, target selection, both cleanup
   policies, and registry persistence, and is released before forwarding Cargo.
   A separate worker owns the lock and monitors the wrapper through a pipe. If
   the wrapper exits or is killed, the worker cancels cleanup and retains the
   lock until cleanup processes have stopped and target restoration is attempted.
   It coordinates cleaners; it does not protect active builds from later cleanup.
   Before `build`, `check`, `test`, `run`, `bench`, `doc`, `clippy`, `rustc`, or
   `rustdoc`, the wrapper asks Cargo for the workspace and target directory.
   Standard single-letter aliases are supported. Other commands, help requests
   and options the wrapper cannot parse pass through without cleanup. For
   `cargo run`, the first program argument ends Cargo option parsing. Later
   arguments cannot change which target the cleaner selects.
2. With cross-project cleanup enabled, existing targets are recorded in
   `~/.cargo-target-cleaner/projects.toml`, grouped by target filesystem. Projects are
   discovered as you use the wrapper, without scanning your disk. Each registry
   update refreshes filesystem identities, removes missing projects or targets,
   and deduplicates shared target directories. The registry stores canonical paths
   and drops entries whose workspace or target now resolves elsewhere. The cleaner
   checks both paths again before cleaning a registered target.
   The refreshed registry stays in memory
   until both cleanup policies succeed, then is merged with concurrent registrations
   and saved atomically. Inaccessible registered projects are skipped with a warning
   and retained for a later attempt. Failed cleanup leaves the registry unchanged.
3. The free-space policy runs first, then the target-size policy. Each policy cleans
   at most one target directory. Automatic cleanup skips any target containing
   the running cleaner executable. Other targets require a regular
   `CACHEDIR.TAG` of at most 4 KiB with a valid signature. The cleaner skips targets
   without a valid tag when choosing the largest target and verifies the tag again
   before cleaning. Registered targets nested inside the selected directory
   must also have valid tags and be on the same filesystem. Even with
   cross-project cleanup disabled, the cleaner checks existing registrations
   before deleting a nonempty target. If that check fails, it skips cleanup.
   Cleanup removes **all Cargo artifacts in the selected target**, including other
   profiles or projects sharing it.
4. Each `cargo clean` runs in a temporary workspace under `~/.cargo-target-cleaner`
   with its own manifest. This keeps scanned projects' Cargo settings and toolchain
   files out of cleanup. Cargo still uses the caller's environment and global
   settings. The cleaner pins both Cargo output directories to the selected target
   so separate build directories stay intact. It skips paths containing braces or
   invalid UTF-8 because Cargo cannot use them literally as build directories.
   Each `cargo clean` and each `cargo metadata` call under the cleanup lock has
   a 10-minute timeout. Cleanup runs in a dedicated Unix
   process group or Windows Job Object, including subprocesses launched by Cargo
   shims. On timeout or cancellation, the worker terminates that group and waits
   for it to stop. Any descendants left behind when a shim exits are also stopped.
   Partial deletions are not rolled back. Cross-project cleanup attempts to restore
   target symlink destinations after success, errors, timeouts, or cancellation.
   If process termination cannot be confirmed, the worker retains the lock and
   does not return to forwarding. The timeout excludes the initial `clean current`
   preview, filesystem scans, registry locking and waiting for process termination.
   Unix subprocesses that deliberately leave the cleanup process group are outside
   its supervision.
5. The original command runs with its arguments and exit status preserved.
   Configuration, measurement, registry, or cleanup errors are reported as warnings;
   the original Cargo command still runs.

### Cleanup across disks

Cross-project cleanup selects targets only on the current target's filesystem.
Symlinks are resolved; missing targets use their nearest existing ancestor.
If no eligible target exists, cleanup is skipped. Cleaning one target does not
guarantee enough space for the next build.

## Development

Run shell and CLI integration tests with Docker Compose, including Bash, Elvish, Fish, Ion,
Nushell, PowerShell, Tcsh, Xonsh, and Zsh:

```sh
docker compose run --build --rm test
```

The source is mounted read-only; Docker volumes cache Cargo dependencies and build
artifacts. The first run builds the test image.

On macOS or Windows, install the relevant shells and run
`cargo test --locked --test shells --test cli`.

Run unit and cleanup tests, formatting, and Clippy locally:

```sh
cargo test --bin cargo-target-cleaner --test cleanup --test manual --test scan --test supervision
cargo fmt --all
cargo clippy --all-targets --all-features -- -D warnings
```

## License

Licensed under either the [MIT license](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.
