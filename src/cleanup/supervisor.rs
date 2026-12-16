use std::ffi::OsString;
use std::io::{Read, Write};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::Error;

pub(super) struct Supervisor;

impl Supervisor {
    const WAIT_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
    pub(super) fn run(args: &[OsString]) -> Result<(), Error> {
        let mut command = Self::worker("cleanup-worker")?;
        command.arg("--").args(args);
        let status = Self::wait(command, None)?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::SupervisorFailed(status))
        }
    }

    pub(super) fn manual(selection: &[u8]) -> Result<ExitCode, Error> {
        let status = Self::wait(Self::worker("manual-worker")?, Some(selection))?;
        match status.code() {
            Some(0) => Ok(ExitCode::SUCCESS),
            Some(1) => Ok(ExitCode::FAILURE),
            _ => Err(Error::SupervisorFailed(status)),
        }
    }

    fn worker(name: &str) -> Result<Command, Error> {
        let mut command = Command::new(std::env::current_exe().map_err(Error::Supervisor)?);
        command.arg(name).stdin(Stdio::piped());
        // Keep the worker alive when the terminal or caller kills the wrapper.
        // It owns the cleanup lock and observes wrapper death through pipe EOF.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
        }
        Ok(command)
    }

    fn wait(mut command: Command, selection: Option<&[u8]>) -> Result<ExitStatus, Error> {
        let mut worker = command.spawn().map_err(Error::Supervisor)?;
        // Child::wait normally closes stdin. Keep this handle until the worker
        // exits; its closure is our cancellation signal, not ordinary input.
        let mut lifeline = worker.stdin.take();
        let mut wait_error = None;
        // Send the confirmed selection once, then keep the same pipe open for
        // cancellation. This also avoids command-line limits on large registries.
        if let (Some(input), Some(selection)) = (&mut lifeline, selection)
            && let Err(error) = input.write_all(selection)
        {
            wait_error = Some(error);
            drop(lifeline.take());
        }
        let status = loop {
            match worker.wait() {
                Ok(status) => break status,
                Err(error) => {
                    tracing::warn!(
                        "failed to wait for cleanup worker: {error}; cancelling cleanup and waiting for it to stop"
                    );
                    wait_error.get_or_insert(error);
                    drop(lifeline.take());
                    std::thread::sleep(Self::WAIT_RETRY_INTERVAL);
                }
            }
        };
        drop(lifeline);
        if let Some(error) = wait_error {
            return Err(Error::Supervisor(error));
        }
        Ok(status)
    }
}

#[derive(Default)]
pub(super) struct Cancellation {
    cancelled: Arc<AtomicBool>,
}

impl Cancellation {
    pub(super) fn monitor_parent() -> Result<Self, Error> {
        let cancellation = Self::default();
        let cancelled = Arc::clone(&cancellation.cancelled);
        let dispatcher = tracing::dispatcher::get_default(Clone::clone);
        std::thread::Builder::new()
            .name("wrapper-lifetime".into())
            .spawn(move || {
                let _guard = tracing::dispatcher::set_default(&dispatcher);
                let mut input = std::io::stdin().lock();
                let mut byte = [0_u8];
                loop {
                    match input.read(&mut byte) {
                        Ok(0) => break,
                        Ok(_) => continue,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => {
                            tracing::warn!("cleanup supervisor lost its wrapper pipe: {error}");
                            break;
                        }
                    }
                }
                cancelled.store(true, Ordering::Release);
            })
            .map_err(Error::Supervisor)?;
        Ok(cancellation)
    }

    pub(super) fn check(&self) -> Result<(), Error> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(Error::CleanupCancelled)
        } else {
            Ok(())
        }
    }
}
