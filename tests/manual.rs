#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};

    const LARGEST: &str = "heavy";
    const SMALL: &str = "light";
    const ARTIFACT: &str = "target/artifact";
    const TAG: &str = "target/CACHEDIR.TAG";
    const NESTED_TAG: &str = "target/nested/CACHEDIR.TAG";
    const NESTED_OUTPUT: &str = "target/nested/debug";
    const MEMBER_SOURCE: &str = "target/cli/src/lib.rs";
    const LARGE_BYTES: u64 = 8 * 1024 * 1024;
    const SMALL_BYTES: u64 = 1024;
    const CONFIRM: &[u8] = b"yes\n";
    const MISSING_TAG_WARNING: &str = "Missing CACHEDIR.TAG";
    const ALL: &[&str] = &["clean", "all"];
    const CURRENT: &[&str] = &["clean", "current"];
    const BIGGEST: &[&str] = &["clean", "largest"];
    const PICK: &[&str] = &["clean"];
    const LIST: &[&str] = &["list"];
    const REGISTRY: &str = ".cargo-target-cleaner/projects.toml";

    struct Fixture(tempfile::TempDir);

    impl Fixture {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn home(&self) -> &Path {
            self.0.path()
        }

        fn command(&self, args: &[&str]) -> Command {
            let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-target-cleaner"));
            command
                .args(args)
                .current_dir(self.home())
                .env("HOME", self.home())
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("CARGO_BUILD_TARGET_DIR")
                .env_remove("CARGO_BUILD_BUILD_DIR")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command
        }

        fn answer(mut child: Child, input: &[u8]) -> Output {
            child.stdin.take().unwrap().write_all(input).unwrap();
            child.wait_with_output().unwrap()
        }

        fn run(&self, args: &[&str], input: &[u8]) -> Output {
            Self::answer(self.command(args).spawn().unwrap(), input)
        }

        fn project(&self, name: &str, bytes: u64) -> PathBuf {
            let root = self.home().join(name);
            fs::create_dir_all(root.join("src")).unwrap();
            fs::write(root.join("src/lib.rs"), "").unwrap();
            fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = 'manual-test'\nversion = '0.1.0'\nedition = '2024'\n",
            )
            .unwrap();
            self.build(&root);
            let artifact = root.join(ARTIFACT);
            fs::File::create(&artifact).unwrap().set_len(bytes).unwrap();
            artifact
        }

        fn build(&self, root: &Path) {
            let build = Command::new(env!("CARGO"))
                .arg("check")
                .current_dir(root)
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("CARGO_BUILD_TARGET_DIR")
                .env_remove("CARGO_BUILD_BUILD_DIR")
                .output()
                .unwrap();
            assert!(build.status.success(), "{build:?}");
        }

        fn nested() -> Self {
            let fixture = Self::new();
            fixture.project(SMALL, SMALL_BYTES);
            let root = fixture.home().join(SMALL);
            let scan = fixture.run(&["scan", SMALL], b"");
            assert!(scan.status.success(), "{scan:?}");
            fs::create_dir(root.join(".cargo")).unwrap();
            fs::write(
                root.join(".cargo/config.toml"),
                "[build]\ntarget-dir = 'target/nested'\n",
            )
            .unwrap();
            fixture.build(&root);
            let scan = fixture.run(&["scan", SMALL], b"");
            assert!(scan.status.success(), "{scan:?}");
            fixture
        }

        fn registered() -> Self {
            let fixture = Self::new();
            fixture.project(SMALL, SMALL_BYTES);
            fixture.project(LARGEST, LARGE_BYTES);
            let scan = fixture.run(&["scan", "."], b"");
            assert!(scan.status.success(), "{scan:?}");
            fixture
        }

        fn artifact(&self, name: &str) -> PathBuf {
            self.home().join(name).join(ARTIFACT)
        }

        fn add_member(root: &Path) {
            fs::create_dir_all(root.join("target/cli/src")).unwrap();
            fs::write(root.join(MEMBER_SOURCE), "pub fn keep() {}\n").unwrap();
            fs::write(
                root.join("target/cli/Cargo.toml"),
                "[package]\nname = 'cli'\nversion = '0.1.0'\nedition = '2024'\n",
            )
            .unwrap();
            fs::write(
                root.join("Cargo.toml"),
                "[workspace]\nmembers = ['target/cli']\nresolver = '3'\n",
            )
            .unwrap();
        }

        fn read_table(output: &mut impl BufRead) -> String {
            let mut table = String::new();
            loop {
                assert_ne!(output.read_line(&mut table).unwrap(), 0);
                if table.contains("Total size") {
                    return table;
                }
            }
        }

        fn preview(&self) -> Child {
            let mut child = self.command(ALL).spawn().unwrap();
            Self::read_table(&mut BufReader::new(child.stdout.take().unwrap()));
            child
        }
    }

    #[test]
    fn list_is_read_only_and_empty_commands_are_noops() {
        let empty = Fixture::new();
        for args in [LIST, ALL, BIGGEST, PICK] {
            let output = empty.run(args, b"");
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("No registered targets"));
        }
        assert!(!empty.home().join(REGISTRY).exists());

        let fixture = Fixture::registered();
        let registry = fixture.home().join(REGISTRY);
        let before = fs::read(&registry).unwrap();
        let listed = fixture.run(LIST, b"");
        assert!(listed.status.success(), "{listed:?}");
        let text = String::from_utf8(listed.stdout).unwrap();
        assert!(
            text.lines()
                .next()
                .unwrap()
                .split_whitespace()
                .eq(["#", "Size", "Workspace"])
        );
        assert!(!text.contains("→"));
        assert!(text.lines().any(|row| row.ends_with(LARGEST)));
        assert!(text.lines().any(|row| row.ends_with(SMALL)));
        assert!(text.contains("MiB"));
        assert!(text.find(LARGEST).unwrap() < text.find(SMALL).unwrap());
        assert!(text.contains("Total size"));
        assert_eq!(fs::read(registry).unwrap(), before);
        assert!(fixture.artifact(LARGEST).is_file());
    }

    #[test]
    fn verbose_prefixes_paths_with_the_target_filesystem_only_when_requested() {
        let fixture = Fixture::registered();
        let registry: toml::Value =
            toml::from_str(&fs::read_to_string(fixture.home().join(REGISTRY)).unwrap()).unwrap();
        let filesystem = registry["filesystems"]
            .as_table()
            .unwrap()
            .keys()
            .next()
            .unwrap();
        let prefix = format!("[FS {filesystem}] ");
        for args in [LIST, PICK, BIGGEST, ALL, CURRENT] {
            let mut command = fixture.command(args);
            command.current_dir(fixture.home().join(SMALL));
            let plain = Fixture::answer(command.spawn().unwrap(), b"");
            let verbose = Fixture::answer(command.arg("-v").spawn().unwrap(), b"");
            assert!(plain.status.success(), "{plain:?}");
            assert!(verbose.status.success(), "{verbose:?}");
            let plain = String::from_utf8(plain.stdout).unwrap();
            let verbose = String::from_utf8(verbose.stdout).unwrap();
            assert!(!plain.contains("[FS "));
            assert!(verbose.contains(&prefix), "{verbose}");
            assert_eq!(verbose.replace(&prefix, ""), plain);
        }
    }

    #[test]
    fn redirected_progress_stays_off_stdout_and_has_no_terminal_controls() {
        let fixture = Fixture::registered();
        for args in [LIST, PICK, BIGGEST, ALL, CURRENT] {
            let mut command = fixture.command(args);
            command.current_dir(fixture.home().join(SMALL));
            let output = Fixture::answer(command.spawn().unwrap(), b"");
            assert!(output.status.success(), "{output:?}");
            let progress = String::from_utf8_lossy(&output.stderr);
            let expected = if args == CURRENT {
                "(1 total)"
            } else {
                "(2 total)"
            };
            assert!(progress.contains(expected), "{progress}");
            assert!(!progress.contains('\x1b'));
            assert!(!String::from_utf8_lossy(&output.stdout).contains("Measuring"));
        }
    }

    #[test]
    fn enter_decline_eof_and_invalid_selections_do_not_clean() {
        let fixture = Fixture::registered();
        for (args, answer) in [
            (ALL, b"n\n".as_slice()),
            (BIGGEST, b""),
            (PICK, b"\n"),
            (PICK, b"1\n\n"),
        ] {
            let result = fixture.run(args, answer);
            assert!(result.status.success(), "{result:?}");
        }
        for input in [b"0\ny\n".as_slice(), b"1,3\ny\n", b"none\ny\n"] {
            assert!(!fixture.run(PICK, input).status.success());
        }
        assert!(fixture.artifact(LARGEST).is_file());
        assert!(fixture.artifact(SMALL).is_file());
    }

    #[test]
    fn largest_and_numbered_selection_only_clean_confirmed_targets() {
        let fixture = Fixture::registered();
        let result = fixture.run(PICK, b"2, 2\ny\n");
        assert!(result.status.success(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains("Cleaned 1, failed 0"));
        assert!(fixture.artifact(LARGEST).is_file());
        assert!(!fixture.artifact(SMALL).exists());

        let result = fixture.run(BIGGEST, CONFIRM);
        assert!(result.status.success(), "{result:?}");
        assert!(!String::from_utf8_lossy(&result.stdout).contains(SMALL));
        assert!(!fixture.artifact(LARGEST).exists());
    }

    #[test]
    fn current_resolves_from_a_subdirectory_without_a_registry() {
        let fixture = Fixture::new();
        let artifact = fixture.project(SMALL, SMALL_BYTES);
        let mut command = fixture.command(CURRENT);
        command.current_dir(fixture.home().join(SMALL).join("src"));
        let cancelled = Fixture::answer(command.spawn().unwrap(), b"n\n");
        assert!(cancelled.status.success(), "{cancelled:?}");
        assert!(String::from_utf8_lossy(&cancelled.stdout).contains("Workspace → Target"));
        assert!(artifact.is_file());
        let cleaned = Fixture::answer(command.spawn().unwrap(), CONFIRM);
        assert!(cleaned.status.success(), "{cleaned:?}");
        assert!(!artifact.exists());
        assert!(!fixture.home().join(REGISTRY).exists());
    }

    #[test]
    fn rebuilt_targets_can_be_cleaned_again() {
        let fixture = Fixture::new();
        fixture.project(SMALL, SMALL_BYTES);
        let root = fixture.home().join(SMALL);
        let tag = fs::read(root.join(TAG)).unwrap();
        let mut command = fixture.command(CURRENT);
        command.current_dir(&root);
        let cleaned = Fixture::answer(command.spawn().unwrap(), CONFIRM);
        assert!(cleaned.status.success(), "{cleaned:?}");
        assert_eq!(fs::read(root.join(TAG)).unwrap(), tag);
        fixture.build(&root);
        let again = Fixture::answer(command.spawn().unwrap(), CONFIRM);
        assert!(again.status.success(), "{again:?}");
        assert!(!root.join("target/debug").exists());
    }

    #[test]
    fn missing_cache_tags_use_normal_confirmation_and_are_restored_after_cleanup() {
        let fixture = Fixture::registered();
        for name in [LARGEST, SMALL] {
            fs::remove_file(fixture.home().join(name).join(TAG)).unwrap();
        }
        let declined = fixture.run(ALL, b"\n");
        assert!(declined.status.success(), "{declined:?}");
        let prompts = String::from_utf8_lossy(&declined.stderr);
        assert!(prompts.contains(MISSING_TAG_WARNING));
        assert!(prompts.contains("[y/N]"));
        for name in [LARGEST, SMALL] {
            assert!(fixture.artifact(name).is_file());
            assert!(!fixture.home().join(name).join(TAG).exists());
        }

        // A registered project can now have different Cargo configuration.
        let root = fixture.home().join(LARGEST);
        fs::create_dir(root.join(".cargo")).unwrap();
        fs::write(
            root.join(".cargo/config.toml"),
            "[build]\ntarget-dir = 'other'\nbuild-dir = 'separate'\n",
        )
        .unwrap();
        let other = root.join("other");
        let separate = root.join("separate");
        for directory in [&other, &separate] {
            fs::create_dir(directory).unwrap();
            fs::write(directory.join("keep"), "keep").unwrap();
        }
        let result = fixture.run(ALL, b"y\n");
        assert!(result.status.success(), "{result:?}");
        for directory in [&other, &separate] {
            assert!(directory.join("keep").is_file());
        }
        for name in [LARGEST, SMALL] {
            assert!(!fixture.artifact(name).exists());
            assert!(fixture.home().join(name).join(TAG).is_file());
        }
        fixture.build(&fixture.home().join(SMALL));
        let again = fixture.run(ALL, CONFIRM);
        assert!(again.status.success(), "{again:?}");
        assert!(!fixture.home().join(SMALL).join("target/debug").exists());
    }

    #[test]
    fn untagged_target_containing_a_workspace_member_is_never_offered_for_cleanup() {
        let fixture = Fixture::new();
        let root = fixture.home().join(SMALL);
        Fixture::add_member(&root);
        fixture.build(&root);
        assert!(!root.join(TAG).exists());
        let mut command = fixture.command(CURRENT);
        command.current_dir(&root);
        let result = Fixture::answer(command.spawn().unwrap(), CONFIRM);
        assert!(!result.status.success(), "{result:?}");
        let diagnostics = String::from_utf8_lossy(&result.stderr);
        assert!(diagnostics.contains("project files"), "{diagnostics}");
        assert!(!diagnostics.contains("[y/N]"));
        assert!(root.join(MEMBER_SOURCE).is_file());
        assert!(root.join("target/debug").is_dir());
    }

    #[test]
    fn nested_git_worktree_blocks_only_its_untagged_target() {
        let fixture = Fixture::registered();
        let root = fixture.home().join(LARGEST);
        fs::remove_file(root.join(TAG)).unwrap();
        let worktree = root.join("target/checkouts/repo");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(worktree.join(".git"), "gitdir: ../metadata\n").unwrap();
        let result = fixture.run(ALL, CONFIRM);
        assert!(!result.status.success(), "{result:?}");
        let preview = String::from_utf8_lossy(&result.stdout);
        assert!(preview.contains(SMALL) && !preview.contains(LARGEST));
        assert!(worktree.join(".git").is_file());
        assert!(!fixture.artifact(SMALL).exists());
    }

    #[cfg(unix)]
    #[test]
    fn project_check_does_not_follow_links_out_of_the_target() {
        let fixture = Fixture::registered();
        let root = fixture.home().join(LARGEST);
        fs::remove_file(root.join(TAG)).unwrap();
        std::os::unix::fs::symlink(&root, root.join("target/back")).unwrap();
        let result = fixture.run(BIGGEST, CONFIRM);
        assert!(result.status.success(), "{result:?}");
        assert!(root.join("Cargo.toml").is_file());
        assert!(!root.join(ARTIFACT).exists());
    }

    #[test]
    fn worker_protects_members_added_after_the_preview_and_cleans_other_targets() {
        let fixture = Fixture::registered();
        let root = fixture.home().join(LARGEST);
        fs::remove_file(root.join(TAG)).unwrap();
        let pending = fixture.preview();
        Fixture::add_member(&root);
        let result = Fixture::answer(pending, CONFIRM);
        assert!(!result.status.success(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains("project files"));
        assert!(root.join(MEMBER_SOURCE).is_file());
        assert!(root.join(ARTIFACT).is_file());
        assert!(!fixture.artifact(SMALL).exists());
    }

    #[test]
    fn inspection_failure_during_selection_only_excludes_the_affected_target() {
        let fixture = Fixture::registered();
        let mut child = fixture.command(PICK).spawn().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let choices = Fixture::read_table(&mut output);
        assert!(choices.contains(LARGEST) && choices.contains(SMALL));

        // A non-directory component makes inspection fail even when running as root.
        let original = fixture.home().join(LARGEST);
        let moved = fixture.home().join("moved");
        fs::rename(&original, &moved).unwrap();
        fs::write(&original, "unavailable").unwrap();
        child.stdin.as_mut().unwrap().write_all(b"1,2\n").unwrap();
        let preview = Fixture::read_table(&mut output);
        assert!(preview.contains(SMALL) && !preview.contains(LARGEST));
        let result = Fixture::answer(child, CONFIRM);
        assert!(!result.status.success(), "{result:?}");
        let diagnostics = String::from_utf8_lossy(&result.stderr);
        assert!(diagnostics.contains("failed to inspect"), "{diagnostics}");
        assert!(diagnostics.contains("Cleaned 1, failed 1"), "{diagnostics}");
        assert!(moved.join(ARTIFACT).is_file());
        assert!(!fixture.artifact(SMALL).exists());
    }

    #[test]
    fn missing_tag_recovery_rechecks_cargo_markers_after_confirmation() {
        let fixture = Fixture::registered();
        let root = fixture.home().join(LARGEST);
        fs::remove_file(root.join(TAG)).unwrap();
        let pending = fixture.preview();
        fs::remove_file(root.join("target/debug/.cargo-lock")).unwrap();
        let result = Fixture::answer(pending, CONFIRM);
        assert!(!result.status.success(), "{result:?}");
        assert!(root.join(ARTIFACT).exists());
        assert!(!root.join(TAG).exists());
        assert!(!fixture.artifact(SMALL).exists());
    }

    #[test]
    fn missing_tag_recovery_excludes_custom_targets_and_insufficient_evidence() {
        let fixture = Fixture::new();
        fixture.project(SMALL, SMALL_BYTES);
        let root = fixture.home().join(SMALL);
        fs::remove_file(root.join(TAG)).unwrap();
        let mut command = fixture.command(CURRENT);
        command.current_dir(&root);
        let preview = Fixture::answer(command.spawn().unwrap(), b"\n");
        assert!(String::from_utf8_lossy(&preview.stderr).contains(MISSING_TAG_WARNING));
        let other = root.join("other");
        fs::rename(root.join("target"), &other).unwrap();
        let custom = Fixture::answer(
            command.env("CARGO_TARGET_DIR", &other).spawn().unwrap(),
            CONFIRM,
        );
        assert!(!custom.status.success(), "{custom:?}");
        assert!(!String::from_utf8_lossy(&custom.stderr).contains(MISSING_TAG_WARNING));
        assert!(other.join("artifact").is_file());
        fs::rename(&other, root.join("target")).unwrap();
        fs::remove_dir_all(root.join("target/debug")).unwrap();
        let unverified = Fixture::answer(
            command.env_remove("CARGO_TARGET_DIR").spawn().unwrap(),
            CONFIRM,
        );
        assert!(!unverified.status.success(), "{unverified:?}");
        assert!(!String::from_utf8_lossy(&unverified.stderr).contains(MISSING_TAG_WARNING));
        assert!(root.join(ARTIFACT).is_file());
    }

    #[test]
    fn invalid_nested_target_blocks_its_parent_even_when_only_the_parent_is_selected() {
        let fixture = Fixture::nested();
        let root = fixture.home().join(SMALL);
        fs::write(root.join(NESTED_TAG), "invalid").unwrap();
        for (command, input) in [
            (BIGGEST, CONFIRM),
            (PICK, b"1\ny\n".as_slice()),
            (ALL, CONFIRM),
        ] {
            let result = fixture.run(command, input);
            assert!(!result.status.success(), "{result:?}");
            let diagnostics = String::from_utf8_lossy(&result.stderr);
            assert!(diagnostics.contains("nested target"), "{diagnostics}");
            assert!(!diagnostics.contains("[y/N]"));
            assert!(root.join(ARTIFACT).is_file());
            assert!(root.join(NESTED_OUTPUT).is_dir());
        }
    }

    #[test]
    fn nested_failure_before_or_after_confirmation_preserves_only_the_affected_tree() {
        for after_preview in [false, true] {
            let fixture = Fixture::nested();
            let unrelated = fixture.project(LARGEST, LARGE_BYTES);
            let scan = fixture.run(&["scan", LARGEST], b"");
            assert!(scan.status.success(), "{scan:?}");
            let root = fixture.home().join(SMALL);
            let pending = after_preview.then(|| fixture.preview());
            fs::remove_file(root.join(NESTED_TAG)).unwrap();
            let result = match pending {
                Some(child) => Fixture::answer(child, CONFIRM),
                None => fixture.run(ALL, CONFIRM),
            };
            assert!(!result.status.success(), "{result:?}");
            assert!(root.join(ARTIFACT).is_file());
            assert!(root.join(NESTED_OUTPUT).is_dir());
            assert!(!unrelated.exists());
            assert!(String::from_utf8_lossy(&result.stderr).contains("Cleaned 1, failed 1"));
        }
    }

    #[test]
    fn rebuilding_an_empty_nested_target_during_confirmation_blocks_its_parent() {
        let fixture = Fixture::nested();
        let root = fixture.home().join(SMALL);
        let child = fixture.run(PICK, b"2\ny\n");
        assert!(child.status.success(), "{child:?}");
        assert!(!root.join(NESTED_OUTPUT).exists());
        let pending = fixture.preview();
        fixture.build(&root);
        let result = Fixture::answer(pending, CONFIRM);
        assert!(!result.status.success(), "{result:?}");
        assert!(root.join(ARTIFACT).is_file());
        assert!(root.join(NESTED_OUTPUT).is_dir());
    }

    #[test]
    fn nested_targets_count_once_and_can_be_selected_independently() {
        let fixture = Fixture::nested();
        let root = fixture.home().join(SMALL);
        assert!(root.join(NESTED_OUTPUT).is_dir());
        let listed = fixture.run(LIST, b"");
        let list = String::from_utf8(listed.stdout).unwrap();
        let preview = fixture.run(ALL, b"n\n");
        let table = String::from_utf8(preview.stdout).unwrap();
        assert!(!table.contains("nested"));
        assert!(table.contains("Total size"));
        assert_eq!(list.lines().last(), table.lines().last());
        let child = fixture.run(PICK, b"2\ny\n");
        assert!(child.status.success(), "{child:?}");
        assert!(root.join(ARTIFACT).is_file());
        assert!(!root.join(NESTED_OUTPUT).exists());

        for (args, answer) in [(ALL, CONFIRM), (PICK, b"1,2\ny\n".as_slice())] {
            fixture.build(&root);
            assert!(root.join(NESTED_OUTPUT).is_dir());
            let result = fixture.run(args, answer);
            assert!(result.status.success(), "{result:?}");
            assert!(String::from_utf8_lossy(&result.stderr).contains("Cleaned 1, failed 0"));
            assert!(!root.join(ARTIFACT).exists());
            assert!(!root.join(NESTED_OUTPUT).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn terminal_prompts_keep_both_tables_visible_when_stdout_is_redirected() {
        use std::os::fd::FromRawFd;
        use std::ptr;

        let fixture = Fixture::registered();
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty writes two descriptors and uses default terminal settings.
        let status = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        assert_eq!(status, 0);
        // SAFETY: each descriptor from the successful openpty is owned exactly once.
        let (mut input, terminal) =
            unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
        let child = fixture.command(PICK).stdin(terminal).spawn().unwrap();
        input.write_all(b"1\nn\n").unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(result.stdout.is_empty());
        let text = String::from_utf8(result.stderr).unwrap();
        let (choices, review) = text.split_once("Select target numbers").unwrap();
        assert!(choices.contains(LARGEST) && choices.contains(SMALL));
        assert!(review.contains(LARGEST) && !review.contains(SMALL));
        assert!(review.contains("Remove all build artifacts"));
        assert!(fixture.artifact(LARGEST).is_file());
    }

    #[test]
    fn all_honors_the_cleanup_lock_and_ignores_thresholds() {
        let fixture = Fixture::registered();
        let lock =
            fs::File::create(fixture.home().join(".cargo-target-cleaner/cleanup.lock")).unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        let busy = fixture.run(ALL, CONFIRM);
        assert!(!busy.status.success());
        assert!(String::from_utf8_lossy(&busy.stderr).contains("another cleanup"));
        assert!(fixture.artifact(LARGEST).is_file());
        assert!(fixture.artifact(SMALL).is_file());
        drop(lock);
        let result = fixture.run(ALL, CONFIRM);
        assert!(result.status.success(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains("Cleaned 2, failed 0"));
        assert!(!fixture.artifact(LARGEST).exists());
        assert!(!fixture.artifact(SMALL).exists());
        let again = fixture.run(ALL, b"");
        assert!(again.status.success(), "{again:?}");
        assert!(String::from_utf8_lossy(&again.stderr).contains("No build artifacts"));
        let listed = fixture.run(LIST, b"");
        let text = String::from_utf8_lossy(&listed.stdout);
        assert!(text.contains(LARGEST) && text.contains(SMALL));
    }

    #[test]
    fn registered_cleanup_ignores_project_manifests_and_compiler_settings() {
        let fixture = Fixture::registered();
        let root = fixture.home().join(LARGEST);
        fs::write(root.join("Cargo.toml"), "[invalid").unwrap();
        fs::create_dir(root.join(".cargo")).unwrap();
        fs::write(
            root.join(".cargo/config.toml"),
            "[build]\nrustc = 'missing-scanned-compiler'",
        )
        .unwrap();
        let result = fixture.run(BIGGEST, CONFIRM);
        assert!(result.status.success(), "{result:?}");
        assert!(!fixture.artifact(LARGEST).exists());
        assert!(fixture.artifact(SMALL).exists());
    }

    #[test]
    fn worker_rejects_lost_or_invalid_tags_after_confirmation() {
        for invalid in [false, true] {
            let fixture = Fixture::registered();
            let tag = fixture.home().join(LARGEST).join(TAG);
            let pending = fixture.preview();
            if invalid {
                fs::write(tag, "invalid").unwrap();
            } else {
                fs::remove_file(tag).unwrap();
            }
            let result = Fixture::answer(pending, CONFIRM);
            assert!(!result.status.success(), "{result:?}");
            assert!(String::from_utf8_lossy(&result.stderr).contains("Cleaned 1, failed 1"));
            assert!(fixture.artifact(LARGEST).exists());
            assert!(!fixture.artifact(SMALL).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_tags_cannot_authorize_cleanup_or_untagged_recovery() {
        let fixture = Fixture::registered();
        let tag = fixture.home().join(LARGEST).join(TAG);
        let outside = fixture.home().join("original-tag");
        fs::rename(&tag, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &tag).unwrap();
        let result = fixture.run(BIGGEST, CONFIRM);
        assert!(!result.status.success(), "{result:?}");
        assert!(!String::from_utf8_lossy(&result.stderr).contains("[y/N]"));
        assert!(fixture.artifact(LARGEST).is_file());
        assert!(outside.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn measurement_failures_affect_status_even_when_no_targets_remain() {
        use std::os::unix::fs::PermissionsExt;
        const INACCESSIBLE: u32 = 0;
        for partial in [false, true] {
            let fixture = Fixture::registered();
            let debug = fixture.home().join(LARGEST).join("target/debug");
            let permissions = fs::metadata(&debug).unwrap().permissions();
            if !partial {
                fs::remove_dir_all(fixture.home().join(SMALL)).unwrap();
            }
            fs::set_permissions(&debug, fs::Permissions::from_mode(INACCESSIBLE)).unwrap();
            if fs::read_dir(&debug).is_ok() {
                fs::set_permissions(&debug, permissions).unwrap();
                // Privileged runners bypass mode bits.
                return;
            }
            let listing = fixture.run(LIST, b"");
            let result = fixture.run(ALL, CONFIRM);
            fs::set_permissions(&debug, permissions).unwrap();
            assert!(!listing.status.success(), "{listing:?}");
            let table = String::from_utf8_lossy(&listing.stdout);
            assert!(!table.contains("No registered targets"));
            assert!(!table.contains(LARGEST));
            if partial {
                assert!(table.contains(SMALL));
            } else {
                assert!(table.is_empty());
                assert!(String::from_utf8_lossy(&listing.stderr).contains("Could not measure"));
            }
            assert!(!result.status.success(), "{result:?}");
            assert!(fixture.artifact(LARGEST).exists());
            assert!(!fixture.artifact(SMALL).exists());
            assert!(!String::from_utf8_lossy(&result.stdout).contains("No registered targets"));
            if partial {
                assert!(String::from_utf8_lossy(&result.stderr).contains("Cleaned 1, failed 1"));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn cargo_failure_keeps_cleaning_the_other_selected_targets() {
        use std::os::unix::fs::PermissionsExt;
        const EXECUTABLE_MODE: u32 = 0o755;
        let fixture = Fixture::registered();
        let shim = fixture.home().join("cargo");
        fs::write(
            &shim,
            r#"#!/bin/sh
if [ "$3" = "$FAILED_TARGET" ]; then exit 1; fi
exec "$REAL_CARGO" "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(EXECUTABLE_MODE)).unwrap();
        let mut paths = vec![fixture.home().to_owned()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let child = fixture
            .command(PICK)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("REAL_CARGO", env!("CARGO"))
            .env(
                "FAILED_TARGET",
                fixture
                    .home()
                    .join(LARGEST)
                    .join("target")
                    .canonicalize()
                    .unwrap(),
            )
            .spawn()
            .unwrap();
        let result = Fixture::answer(child, b"1,2\nyes\n");
        assert!(!result.status.success(), "{result:?}");
        let diagnostics = String::from_utf8_lossy(&result.stderr);
        assert!(diagnostics.contains("cargo clean failed"), "{diagnostics}");
        assert!(diagnostics.contains("Cleaned 1, failed 1"));
        assert!(fixture.artifact(LARGEST).is_file());
        assert!(!fixture.artifact(SMALL).exists());
    }

    #[test]
    fn changed_selection_fails_without_preventing_other_cleanups() {
        let fixture = Fixture::registered();
        let pending = fixture.preview();
        fs::remove_file(fixture.home().join(LARGEST).join("Cargo.toml")).unwrap();
        let result = Fixture::answer(pending, CONFIRM);
        assert!(!result.status.success(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains("Cleaned 1, failed 1"));
        assert!(fixture.artifact(LARGEST).is_file());
        assert!(!fixture.artifact(SMALL).exists());
    }
}
