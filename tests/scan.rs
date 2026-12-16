use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde::Deserialize;

const WORKSPACE: &str = "[workspace]\n";
const PACKAGE: &str = "[package]\nname = 'example'\nversion = '0.1.0'\n";
const MANIFEST: &str = "Cargo.toml";
const TARGET: &str = "target";
const MARKER: &str = ".rustc_info.json";

struct Fixture(tempfile::TempDir);

#[cfg(test)]
impl Fixture {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn home(&self) -> &Path {
        self.0.path()
    }

    fn registry(&self) -> PathBuf {
        self.home().join(".cargo-target-cleaner/projects.toml")
    }

    fn scan_command(&self, root: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-target-cleaner"));
        command
            .arg("scan")
            .arg(root)
            .env("HOME", self.home())
            .env("PATH", self.home());
        command
    }

    fn scan(&self, root: &Path) -> Output {
        self.scan_command(root).output().unwrap()
    }

    fn targets(&self, root: &Path) -> Vec<PathBuf> {
        let output = self.scan(root);
        assert!(output.status.success(), "{output:?}");
        self.registered()
    }

    fn registered(&self) -> Vec<PathBuf> {
        let registry: Registry =
            toml::from_str(&fs::read_to_string(self.registry()).unwrap()).unwrap();
        let mut targets: Vec<_> = registry
            .filesystems
            .into_values()
            .flatten()
            .map(|project| project.target)
            .collect();
        targets.sort();
        targets
    }

    fn project(&self, name: &str, manifest: &str) -> PathBuf {
        let project = self.home().join(name);
        let target = project.join(TARGET);
        fs::create_dir_all(&target).unwrap();
        fs::write(project.join(MANIFEST), manifest).unwrap();
        fs::write(target.join(MARKER), "{}").unwrap();
        project.canonicalize().unwrap()
    }
}

#[derive(Deserialize)]
struct Registry {
    filesystems: BTreeMap<String, Vec<Project>>,
}

#[derive(Deserialize)]
struct Project {
    target: PathBuf,
}

#[test]
fn scans_merge_deduplicate_and_prune_without_running_cargo_or_cleaning() {
    let fixture = Fixture::new();
    let first = fixture.project("first", WORKSPACE);
    let second = fixture.project("other/nested", PACKAGE);
    let first_target = first.join(TARGET);
    let second_target = second.join(TARGET);
    assert_eq!(fixture.targets(&first), std::slice::from_ref(&first_target));
    assert_eq!(
        fixture.targets(&second),
        [first_target.as_path(), second_target.as_path()]
    );
    assert_eq!(
        fixture.targets(fixture.home()),
        [first_target.as_path(), second_target.as_path()]
    );
    assert!(first_target.join(MARKER).exists());
    fs::remove_file(first.join(MANIFEST)).unwrap();
    assert_eq!(
        fixture.targets(&first),
        std::slice::from_ref(&second_target)
    );
    fs::remove_dir_all(second_target).unwrap();
    assert!(fixture.targets(fixture.home()).is_empty());
}

#[test]
fn scan_waits_for_restoration_before_pruning_and_merging() {
    let fixture = Fixture::new();
    let existing = fixture.project("existing", WORKSPACE);
    let target = existing.join(TARGET);
    assert_eq!(fixture.targets(&existing), std::slice::from_ref(&target));
    let new = fixture.project("new", PACKAGE);
    let lock = fs::File::open(fixture.home().join(".cargo-target-cleaner/cleanup.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    fs::remove_dir_all(&target).unwrap();
    let mut scan = fixture
        .scan_command(&new)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut diagnostics = BufReader::new(scan.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("Waiting for cleanup") {
        assert_ne!(diagnostics.read_line(&mut line).unwrap(), 0, "{line}");
    }
    assert_eq!(fixture.registered(), std::slice::from_ref(&target));
    fs::create_dir(&target).unwrap();
    drop(lock);
    assert!(scan.wait().unwrap().success());
    assert_eq!(fixture.registered(), [target, new.join(TARGET)]);
}

#[test]
fn discovers_local_config_and_ignores_build_outputs_and_non_cargo_targets() {
    let fixture = Fixture::new();
    let project = fixture.project("custom", WORKSPACE);
    let target = project.join("out/artifacts");
    fs::create_dir_all(&target).unwrap();
    fs::write(
        target.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.",
    )
    .unwrap();
    fs::create_dir(project.join(".cargo")).unwrap();
    fs::write(
        project.join(".cargo/config.toml"),
        "[build]\ntarget-dir = 'out/artifacts'",
    )
    .unwrap();
    fixture.project("custom/out/artifacts/generated", PACKAGE);
    fixture.project(".cargo/registry/src/dependency", PACKAGE);
    fixture.project(".git/hidden", PACKAGE);
    fixture.project("broken", "[");
    fixture.project("unrelated", "[settings]");
    let malformed = fixture.project("malformed", PACKAGE).join(TARGET);
    fs::remove_file(malformed.join(MARKER)).unwrap();
    fs::write(
        malformed.join("CACHEDIR.TAG"),
        "# This file is a cache directory tag created by cargo.",
    )
    .unwrap();
    let unrelated = fixture.project("other", PACKAGE);
    fs::remove_file(unrelated.join(TARGET).join(MARKER)).unwrap();
    assert_eq!(fixture.targets(fixture.home()), [target]);
}

#[test]
fn invalid_root_and_invalid_registry_are_fatal_and_preserve_existing_data() {
    let fixture = Fixture::new();
    let project = fixture.project("example", PACKAGE);
    fixture.targets(&project);
    let original = fs::read(fixture.registry()).unwrap();
    assert!(!fixture.scan(&project.join("missing")).status.success());
    assert_eq!(fs::read(fixture.registry()).unwrap(), original);
    const INVALID: &str = "[invalid";
    fs::write(fixture.registry(), INVALID).unwrap();
    assert!(!fixture.scan(&project).status.success());
    assert_eq!(fs::read_to_string(fixture.registry()).unwrap(), INVALID);
}

#[cfg(unix)]
#[test]
fn rescan_drops_a_registered_target_replaced_by_a_symlink() {
    let fixture = Fixture::new();
    let project = fixture.project("project", PACKAGE);
    let target = project.join(TARGET);
    assert_eq!(fixture.targets(&project), std::slice::from_ref(&target));

    let outside = fixture.project("outside", PACKAGE).join(TARGET);
    fs::remove_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&outside, &target).unwrap();
    assert!(fixture.targets(&project).is_empty());
    assert!(outside.join(MARKER).is_file());
}

#[cfg(unix)]
#[test]
fn rescan_drops_a_registered_workspace_replaced_by_a_symlink() {
    let fixture = Fixture::new();
    let project = fixture.project("projects/example", WORKSPACE);
    let root = fixture.home().join("projects");
    assert_eq!(fixture.targets(&root), [project.join(TARGET)]);

    let outside = fixture.project("outside", WORKSPACE);
    fs::remove_dir_all(&project).unwrap();
    std::os::unix::fs::symlink(&outside, &project).unwrap();
    assert!(fixture.targets(&root).is_empty());
    assert!(outside.join(TARGET).join(MARKER).is_file());
}

#[cfg(unix)]
#[test]
fn skips_symlinks_and_custom_paths_outside_the_project() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let outside = fixture.project("outside", PACKAGE);
    let project = fixture.project("inside", WORKSPACE);
    fs::remove_dir_all(project.join(TARGET)).unwrap();
    symlink(outside.join(TARGET), project.join(TARGET)).unwrap();
    symlink(&outside, project.join("link")).unwrap();
    symlink(&project, project.join("loop")).unwrap();
    assert!(fixture.targets(&project).is_empty());
    fs::create_dir(project.join(".cargo")).unwrap();
    fs::write(
        project.join(".cargo/config"),
        "[build]\ntarget-dir = '../outside/target'",
    )
    .unwrap();
    assert!(fixture.targets(&project).is_empty());
}

#[cfg(unix)]
#[test]
fn non_utf8_paths_do_not_prevent_registering_other_targets() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let fixture = Fixture::new();
    let project = fixture.project("valid", PACKAGE);
    let invalid = fixture.project("invalid", PACKAGE);
    fs::rename(
        invalid,
        fixture.home().join(OsStr::from_bytes(b"invalid\xff")),
    )
    .unwrap();
    assert_eq!(fixture.targets(fixture.home()), [project.join(TARGET)]);
}
