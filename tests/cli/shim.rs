use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};

const CLEANER: &str = env!("CARGO_BIN_EXE_cargo-target-cleaner");
const FORWARD_STATUS: i32 = 37;
const EXECUTABLE_MODE: u32 = 0o755;
const BYTES_PER_GIB: u64 = 1 << 30;
const OVERSIZED_BYTES: u64 = BYTES_PER_GIB + 1;
const SHIM_BIN: &str = ".cargo-target-cleaner/bin";
const BASH_WRAPPER: &str = "cargo() {\n    command cargo-target-cleaner exec -- \"$@\"\n}\n";
const BASHRC: &str = "case $- in *i*) ;; *) return ;; esac\n";

struct Fixture {
    home: tempfile::TempDir,
    bin: PathBuf,
    shim: PathBuf,
}

#[cfg(test)]
impl Fixture {
    fn new() -> Self {
        let home = tempfile::Builder::new()
            .prefix("shim test ")
            .tempdir()
            .unwrap();
        let root = home.path();
        let bin = root.join("tools");
        let shim = root.join(SHIM_BIN);
        fs::create_dir(&bin).unwrap();
        fs::write(root.join(".bashrc"), BASHRC).unwrap();
        fs::write(
            root.join(".cargo-target-cleaner.toml"),
            "max_target_size_gib=1\n",
        )
        .unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::create_dir(root.join("target")).unwrap();
        fs::write(
            root.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        let cargo = bin.join("cargo");
        fs::write(
            &cargo,
            format!(
                r#"#!/bin/sh
case "$PATH" in *"$HOME/{SHIM_BIN}"*) exit 1 ;; esac
if test "$1" = clean; then test "$3" = "$EXPECTED_TARGET" || exit 1; fi
printf '%s\n' "$1" >> "$HOME/calls"
case "$1" in
    metadata) printf '%s' "$METADATA" ;;
    clean) exit 0 ;;
    *) printf '%s\0' "$@"; exit {FORWARD_STATUS} ;;
esac
"#
            ),
        )
        .unwrap();
        fs::set_permissions(cargo, fs::Permissions::from_mode(EXECUTABLE_MODE)).unwrap();
        Self { home, bin, shim }
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let root = self.home.path();
        let mut command = Command::new(program);
        let paths = env::var_os("PATH").unwrap();
        let path =
            env::join_paths(std::iter::once(self.bin.clone()).chain(env::split_paths(&paths)))
                .unwrap();
        let target = root.join("target").canonicalize().unwrap();
        let metadata = serde_json::json!({"workspace_root": root, "target_directory": target});
        command
            .current_dir(root)
            .env("HOME", root)
            .env("PATH", path)
            .env("SHELL", "/bin/bash")
            .env_remove("CARGO_TARGET_CLEANER_ACTIVE")
            .env_remove("BASH_ENV")
            .env_remove("ZDOTDIR")
            .env("EXPECTED_TARGET", target)
            .env("METADATA", metadata.to_string());
        command
    }

    fn configure(&self, args: &[&str]) {
        let output = self.command(CLEANER).args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    fn run(&self, command: &mut Command) -> Output {
        let root = self.home.path();
        fs::File::create(root.join("target/artifact"))
            .unwrap()
            .set_len(OVERSIZED_BYTES)
            .unwrap();
        fs::write(root.join("calls"), "").unwrap();
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(FORWARD_STATUS), "{output:?}");
        assert_eq!(
            fs::read_to_string(root.join("calls")).unwrap(),
            "metadata\nclean\nbuild\n",
            "{output:?}"
        );
        output
    }
}

#[test]
fn noninteractive_bash_and_subprocesses_inherit_the_shim() {
    let fixture = Fixture::new();
    fixture.configure(&["init"]);
    fixture.run(
        fixture
            .command("bash")
            .args(["-ic", "bash -c 'cargo build'"]),
    );
    fixture.run(fixture.command("bash").args(["-ic", "env cargo build"]));
    let path = env::join_paths([&fixture.shim, &fixture.shim, &fixture.bin]).unwrap();
    let output = fixture.run(fixture.command("cargo").env("PATH", path).args([
        "build",
        "--features",
        "",
        "--features",
        "two words",
    ]));
    assert_eq!(
        output.stdout,
        b"build\0--features\0\0--features\0two words\0"
    );
    fixture.configure(&["uninstall"]);
    assert!(!fixture.shim.join("cargo").is_symlink());
    assert_eq!(
        fs::read_to_string(fixture.home.path().join(".bashrc")).unwrap(),
        BASHRC
    );
    assert_eq!(
        fs::read_to_string(fixture.home.path().join(".profile")).unwrap(),
        ""
    );
}

#[test]
fn fresh_noninteractive_zsh_uses_shim_and_uninstall_preserves_other_shells() {
    let fixture = Fixture::new();
    fixture.configure(&["init", "bash"]);
    fixture.configure(&["init", "zsh"]);
    fixture.configure(&["uninstall", "bash"]);
    fixture.run(fixture.command("zsh").args(["-c", "cargo build"]));
    fixture.configure(&["uninstall"]);
    let output = fixture
        .command("zsh")
        .args(["-c", "command -v cargo"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        fixture.bin.join("cargo").to_str().unwrap()
    );
}

#[test]
fn shim_only_path_fails_without_recursing_or_parsing_cleaner_arguments() {
    let fixture = Fixture::new();
    fixture.configure(&["init"]);
    let output = fixture
        .command("cargo")
        .env("PATH", &fixture.shim)
        .arg("uninstall")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no Cargo executable"));
    assert!(fixture.shim.join("cargo").is_file());
}

#[test]
fn unrelated_cargo_in_shim_directory_is_never_replaced_or_deleted() {
    let fixture = Fixture::new();
    fs::create_dir_all(&fixture.shim).unwrap();
    let path = fixture.shim.join("cargo");
    symlink(fixture.bin.join("cargo"), &path).unwrap();
    let rc = fixture.home.path().join(".bashrc");
    fs::write(&rc, BASH_WRAPPER).unwrap();
    for action in ["init", "uninstall"] {
        let output = fixture.command(CLEANER).arg(action).output().unwrap();
        assert!(!output.status.success());
        assert_eq!(fs::read_link(&path).unwrap(), fixture.bin.join("cargo"));
        assert_eq!(fs::read_to_string(&rc).unwrap(), BASH_WRAPPER);
    }
}

#[test]
fn uninstall_uses_recorded_profiles_after_environment_changes() {
    let fixture = Fixture::new();
    let home = fixture.home.path();
    let custom = home.join("custom zsh");
    let zshrc = custom.join(".zshrc");
    let login = home.join(".bash_login");
    let original = "# preserved\n";
    fs::create_dir(&custom).unwrap();
    fs::write(&zshrc, original).unwrap();
    fs::write(&login, original).unwrap();
    fixture.configure(&["init"]);
    assert!(!home.join(".profile").exists());
    assert!(fs::read_to_string(&login).unwrap().contains(SHIM_BIN));
    let output = fixture
        .command(CLEANER)
        .args(["init", "zsh"])
        .env("ZDOTDIR", &custom)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(fs::read_to_string(&zshrc).unwrap().contains(SHIM_BIN));
    fs::write(home.join(".bash_profile"), original).unwrap();
    fixture.configure(&["uninstall"]);
    for path in [zshrc, login, home.join(".bash_profile")] {
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }
    assert!(!home.join(".zshrc").exists());
}

#[test]
fn init_migrates_generated_functions_even_when_path_is_already_configured() {
    const CUSTOM: &str =
        "# user settings\r\ncargo() {\n    command cargo-target-cleaner exec -- build \"$@\"\n}\n";
    let fixture = Fixture::new();
    let rc = fixture.home.path().join(".bashrc");
    let original = format!("{BASHRC}{CUSTOM}");
    fs::write(
        &rc,
        format!(
            "{BASHRC}{BASH_WRAPPER}{CUSTOM}{}",
            BASH_WRAPPER.replace('\n', "\r\n")
        ),
    )
    .unwrap();
    fixture.configure(&["init"]);
    let installed = fs::read_to_string(&rc).unwrap();
    assert!(installed.starts_with(&original));
    assert!(installed.contains(SHIM_BIN));
    assert!(!installed.contains(BASH_WRAPPER));
    fs::write(&rc, format!("{installed}{}", BASH_WRAPPER.trim_end())).unwrap();
    fixture.configure(&["init", "bash"]);
    assert_eq!(fs::read_to_string(&rc).unwrap(), installed);
    fixture.configure(&["uninstall"]);
    assert_eq!(fs::read_to_string(rc).unwrap(), original);
}

#[test]
fn init_preserves_commented_aliases_and_other_shells() {
    const ALIAS: &str = "alias cargo 'cargo-target-cleaner exec --'\n";
    let fixture = Fixture::new();
    let profile = fixture.home.path().join(".cshrc");
    let keep = format!("# {ALIAS}alias cargo 'custom'\n");
    let original = format!("{keep}{ALIAS}");
    fs::write(&profile, &original).unwrap();
    fixture.configure(&["init"]);
    assert_eq!(fs::read_to_string(&profile).unwrap(), original);
    fixture.configure(&["init", "tcsh"]);
    fixture.configure(&["uninstall"]);
    assert_eq!(fs::read_to_string(profile).unwrap(), keep);
}

#[test]
fn powershell_migration_removes_only_the_generated_helper() {
    const ALIAS: &str = "Set-Alias -Name cargo -Value (Join-Path $PSScriptRoot 'cargo-target-cleaner.ps1') -Scope Global\n";
    const HELPER: &str = r#"if ($MyInvocation.ExpectingInput) {
    $input | & (Get-Command cargo-target-cleaner -CommandType Application -TotalCount 1 -ErrorAction Stop) exec -- @args
} else {
    & (Get-Command cargo-target-cleaner -CommandType Application -TotalCount 1 -ErrorAction Stop) exec -- @args
}
exit $LASTEXITCODE
"#;
    const ORIGINAL: &str = "# my profile\r\n";
    let fixture = Fixture::new();
    let home = fixture.home.path();
    let profile = home.join("profile.ps1");
    let helper = home.join("cargo-target-cleaner.ps1");
    let pwsh = fixture.bin.join("pwsh");
    fs::write(&pwsh, "#!/bin/sh\nprintf '%s' \"$HOME/profile.ps1\"\n").unwrap();
    fs::set_permissions(pwsh, fs::Permissions::from_mode(EXECUTABLE_MODE)).unwrap();
    let old = format!("{ORIGINAL}{}", ALIAS.replace('\n', "\r\n"));
    fs::write(&profile, &old).unwrap();
    fs::write(&helper, HELPER.replace('\n', "\r\n")).unwrap();
    fixture.configure(&["init", "pwsh"]);
    assert!(!helper.exists());
    fixture.configure(&["init", "powershell"]);
    fixture.configure(&["uninstall"]);
    assert_eq!(fs::read_to_string(&profile).unwrap(), ORIGINAL);

    fs::write(&profile, format!("{old}. ./Cargo-Target-Cleaner.ps1\n")).unwrap();
    fs::write(&helper, HELPER).unwrap();
    fixture.configure(&["init", "powershell"]);
    assert_eq!(fs::read_to_string(&helper).unwrap(), HELPER);

    let modified = format!("{ORIGINAL}{HELPER}");
    fs::write(&profile, &old).unwrap();
    fs::write(&helper, &modified).unwrap();
    fixture.configure(&["init", "powershell"]);
    assert_eq!(fs::read_to_string(&helper).unwrap(), modified);
    fs::remove_file(&helper).unwrap();
    let external = home.join("external.ps1");
    fs::write(&external, HELPER).unwrap();
    symlink(&external, &helper).unwrap();
    fs::write(&profile, &old).unwrap();
    fixture.configure(&["init", "powershell"]);
    assert_eq!(fs::read_link(helper).unwrap(), external);
}

#[test]
fn nested_zsh_can_restore_the_shim_without_repeating_cleanup() {
    let fixture = Fixture::new();
    fixture.configure(&["init", "zsh"]);
    let root = fixture.home.path();
    // Simulate a build script spawning a fresh shell. Its .zshenv puts the
    // shim back at the front of PATH while the outer build is still active.
    fs::write(
        fixture.bin.join("cargo"),
        r#"#!/bin/sh
printf '%s\n' "$1" >> "$HOME/calls"
case "$1" in
    metadata) printf '%s' "$METADATA" ;;
    build) exec zsh -c 'command -v cargo; cargo check' ;;
    check) exit 0 ;;
esac
"#,
    )
    .unwrap();
    fs::File::create(root.join("target/artifact"))
        .unwrap()
        .set_len(OVERSIZED_BYTES)
        .unwrap();
    let output = fixture
        .command("zsh")
        .args(["-c", "cargo build"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        fixture.shim.join("cargo").to_str().unwrap()
    );
    assert_eq!(
        fs::read_to_string(root.join("calls")).unwrap(),
        "metadata\nclean\nbuild\ncheck\n"
    );
}

#[test]
fn lookup_stops_at_first_executable_and_keeps_proxy_name() {
    let fixture = Fixture::new();
    fixture.configure(&["init"]);
    let home = fixture.home.path();
    let disabled = home.join("disabled");
    let broken = home.join("broken");
    fs::create_dir(&disabled).unwrap();
    fs::create_dir(&broken).unwrap();
    fs::write(disabled.join("cargo"), "no execute permission").unwrap();
    symlink("cargo", broken.join("cargo")).unwrap();
    let proxy = fixture.bin.join("rustup");
    let cargo = fixture.bin.join("cargo");
    fs::rename(&cargo, &proxy).unwrap();
    symlink("rustup", &cargo).unwrap();
    fs::write(&proxy, "#!/bin/sh\nprintf '%s' \"$0\"\n").unwrap();
    let path = env::join_paths([&fixture.shim, &disabled, &fixture.bin, &broken]).unwrap();
    let output = fixture
        .command("cargo")
        .arg("-V")
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, cargo.as_os_str().as_encoded_bytes());
}

#[test]
fn relocated_cleaner_can_refresh_and_remove_a_dangling_shim() {
    let fixture = Fixture::new();
    let previous = fixture.home.path().join("previous-cleaner");
    let shim = fixture.shim.join("cargo");
    for action in ["init", "uninstall"] {
        fs::copy(CLEANER, &previous).unwrap();
        let output = fixture.command(&previous).arg("init").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            shim.canonicalize().unwrap(),
            previous.canonicalize().unwrap()
        );
        fs::remove_file(&previous).unwrap();
        assert!(shim.is_symlink() && !shim.exists());
        fixture.configure(&[action]);
        if action == "init" {
            fixture.run(fixture.command(&shim).arg("build"));
        } else {
            assert!(!shim.is_symlink());
        }
    }
}

#[test]
fn replaced_shim_blocks_setup_and_uninstall_before_profile_changes() {
    let fixture = Fixture::new();
    fixture.configure(&["init"]);
    let home = fixture.home.path();
    let rc = home.join(".bashrc");
    let installed = fs::read(&rc).unwrap();
    let shim = fixture.shim.join("cargo");
    fs::remove_file(&shim).unwrap();
    symlink(fixture.bin.join("cargo"), &shim).unwrap();
    for action in ["init", "uninstall"] {
        let output = fixture.command(CLEANER).arg(action).output().unwrap();
        assert!(!output.status.success());
        assert_eq!(fs::read_link(&shim).unwrap(), fixture.bin.join("cargo"));
        assert_eq!(fs::read(&rc).unwrap(), installed);
        assert!(home.join(".cargo-target-cleaner/shells.json").is_file());
    }
}

#[test]
fn setup_lock_serializes_concurrent_shell_changes() {
    use std::process::Stdio;
    use std::time::Duration;

    const LOCK_CHECK_DELAY: Duration = Duration::from_millis(100);
    let fixture = Fixture::new();
    let root = fixture.home.path();
    let state = root.join(".cargo-target-cleaner");
    fs::create_dir(&state).unwrap();
    let lock = fs::File::create(state.join("setup.lock")).unwrap();
    for action in ["init", "uninstall"] {
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        let mut children = ["bash", "zsh"].map(|shell| {
            fixture
                .command(CLEANER)
                .args([action, shell])
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        });
        std::thread::sleep(LOCK_CHECK_DELAY);
        for child in &mut children {
            assert!(child.try_wait().unwrap().is_none());
        }
        fs2::FileExt::unlock(&lock).unwrap();
        for child in &mut children {
            assert!(child.wait().unwrap().success());
        }
        let installed = action == "init";
        assert_eq!(fixture.shim.join("cargo").is_symlink(), installed);
        for profile in [".bashrc", ".profile", ".zshrc", ".zshenv"] {
            assert_eq!(
                fs::read_to_string(root.join(profile))
                    .unwrap()
                    .contains(SHIM_BIN),
                installed
            );
        }
    }
}
