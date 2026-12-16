#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use std::io::{Read, Seek};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use unix::Group;
#[cfg(windows)]
use windows::Group;

use super::supervisor::Cancellation;
use crate::error::{CargoOperation, Error};

pub(super) struct ProcessTree {
    child: Child,
    group: Group,
}

impl ProcessTree {
    const POLL_INTERVAL: Duration = Duration::from_millis(20);

    pub(super) fn spawn(mut command: Command) -> Result<Self, Error> {
        // The worker's stdin is a lifetime pipe, never input for Cargo/shims.
        command.stdin(Stdio::null());
        let (child, group) = Group::spawn(command).map_err(Error::ProcessSupervision)?;
        Ok(Self { child, group })
    }

    pub(super) fn metadata(
        mut command: Command,
        timeout: Duration,
        cancellation: &Cancellation,
    ) -> Result<Output, Error> {
        cancellation.check()?;
        // A pipe can fill while polling the process group, or remain open in
        // a shim descendant. Read anonymous files only after the group exits.
        let mut stdout = tempfile::tempfile().map_err(Error::MetadataOutput)?;
        let mut stderr = tempfile::tempfile().map_err(Error::MetadataOutput)?;
        command
            .stdout(stdout.try_clone().map_err(Error::MetadataOutput)?)
            .stderr(stderr.try_clone().map_err(Error::MetadataOutput)?);
        let status = Self::spawn(command)?.wait(CargoOperation::Metadata, timeout, cancellation)?;
        let mut output = Output {
            status,
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        let (file, buffer) = if status.success() {
            (&mut stdout, &mut output.stdout)
        } else {
            (&mut stderr, &mut output.stderr)
        };
        file.rewind()
            .and_then(|()| file.read_to_end(buffer))
            .map_err(Error::MetadataOutput)?;
        Ok(output)
    }

    pub(super) fn wait(
        mut self,
        operation: CargoOperation,
        timeout: Duration,
        cancellation: &Cancellation,
    ) -> Result<ExitStatus, Error> {
        let started = Instant::now();
        let result = loop {
            if let Err(error) = cancellation.check() {
                break Err(error);
            }
            match self.child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(source) => break Err(Error::CargoWait { operation, source }),
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break Err(Error::CargoTimeout { operation, timeout });
            }
            std::thread::sleep(remaining.min(Self::POLL_INTERVAL));
        };
        // Even a successful shim may leave descendants behind. Stop all of
        // them before restoration, releasing the lock, or forwarding Cargo.
        self.stop();
        result
    }

    fn stop(&mut self) {
        // Never release the cleanup lock when termination cannot be confirmed.
        // An OS error is reported and retried while this supervisor stays alive.
        loop {
            match self.group.terminate() {
                Ok(()) => break,
                Err(error) => tracing::warn!(
                    "failed to terminate cleanup process group: {error}; retaining cleanup lock"
                ),
            }
            std::thread::sleep(Self::POLL_INTERVAL);
        }
        loop {
            match self.child.wait() {
                Ok(_) => break,
                Err(error) => tracing::warn!(
                    "failed to reap cleanup process: {error}; retaining cleanup lock"
                ),
            }
            std::thread::sleep(Self::POLL_INTERVAL);
        }
        loop {
            match self.group.finished() {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    "failed to confirm cleanup process group exit: {error}; retaining cleanup lock"
                ),
            }
            std::thread::sleep(Self::POLL_INTERVAL);
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    const TEST_TIMEOUT: Duration = Duration::from_millis(20);
    const READY_TIMEOUT: Duration = Duration::from_secs(5);
    const CHILD_SLEEP_SECONDS: &str = "30";
    const FAILURE_EXIT_CODE: i32 = 9;

    struct Fixture {
        directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                directory: tempfile::tempdir().unwrap(),
            }
        }

        fn pid_path(&self) -> PathBuf {
            self.directory.path().join("descendant")
        }

        fn spawn(&self, wait: bool) -> ProcessTree {
            let mut command = Command::new("sh");
            command
                .args([
                    "-c",
                    if wait {
                        "sleep \"$2\" & echo $! > \"$1\"; wait"
                    } else {
                        "sleep \"$2\" & echo $! > \"$1\"; exit 0"
                    },
                    "shim",
                ])
                .arg(self.pid_path())
                .arg(CHILD_SLEEP_SECONDS);
            ProcessTree::spawn(command).unwrap()
        }

        fn descendant(&self) -> libc::pid_t {
            let start = Instant::now();
            loop {
                if let Ok(text) = fs::read_to_string(self.pid_path())
                    && let Ok(pid) = text.trim().parse()
                {
                    return pid;
                }
                assert!(
                    start.elapsed() < READY_TIMEOUT,
                    "shim did not start descendant"
                );
                std::thread::sleep(ProcessTree::POLL_INTERVAL);
            }
        }

        fn assert_gone(pid: libc::pid_t) {
            // SAFETY: signal zero only checks whether this test process exists.
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
        }
    }

    #[test]
    fn timeout_stops_and_reaps_shim_and_descendant() {
        let fixture = Fixture::new();
        let tree = fixture.spawn(true);
        let leader = libc::pid_t::try_from(tree.child.id()).unwrap();
        let descendant = fixture.descendant();
        let result = tree.wait(
            CargoOperation::Clean,
            TEST_TIMEOUT,
            &Cancellation::default(),
        );
        assert!(
            matches!(result, Err(Error::CargoTimeout { operation: CargoOperation::Clean, timeout }) if timeout == TEST_TIMEOUT)
        );
        Fixture::assert_gone(leader);
        Fixture::assert_gone(descendant);
    }

    #[test]
    fn metadata_timeout_reports_the_operation() {
        let mut command = Command::new("sleep");
        command.arg(CHILD_SLEEP_SECONDS);
        let result = ProcessTree::metadata(command, TEST_TIMEOUT, &Cancellation::default());
        assert!(matches!(
            result,
            Err(Error::CargoTimeout {
                operation: CargoOperation::Metadata,
                timeout: TEST_TIMEOUT,
            })
        ));
    }

    #[test]
    fn successful_shim_cannot_leave_cleanup_running() {
        let fixture = Fixture::new();
        let tree = fixture.spawn(false);
        let descendant = fixture.descendant();
        assert!(
            tree.wait(
                CargoOperation::Clean,
                READY_TIMEOUT,
                &Cancellation::default()
            )
            .unwrap()
            .success()
        );
        Fixture::assert_gone(descendant);
    }

    #[test]
    fn clean_exit_status_is_preserved() {
        for exit_code in [0, FAILURE_EXIT_CODE] {
            let mut command = Command::new("sh");
            command
                .args(["-c", "exit \"$1\"", "clean"])
                .arg(exit_code.to_string());
            let status = ProcessTree::spawn(command)
                .unwrap()
                .wait(
                    CargoOperation::Clean,
                    READY_TIMEOUT,
                    &Cancellation::default(),
                )
                .unwrap();
            assert_eq!(status.code(), Some(exit_code));
        }
    }
}
