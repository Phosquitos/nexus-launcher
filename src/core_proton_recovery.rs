//! A completed prerequisite writer and a successful Wine wait are separate proofs.
use super::{cancelled, directory, environment, invalid, OwnedHelper};
use crate::{
    play_context::Shared,
    steamrt::{self, Scope},
};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::MetadataExt,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const LOST:&str="Nexus could not confirm that the Wine prefix preparation processes exited. Close any remaining preparation processes, then fully quit and reopen Nexus.";
const TIMEOUT:&str="Wine prefix preparation timed out without confirmation that all processes exited. Close any remaining preparation processes, then fully quit and reopen Nexus.";
const WAIT:&str="Wine prefix preparation ended, but Nexus could not verify that Wine exited. Try again to recheck the same prefix before continuing.";
const BUSY: &str = "This game prefix is already in use by another launcher session";
type DisplayEnv = [(&'static str, OsString)];

// Only fixed stage names and numeric statuses go into the existing diagnostic.
pub(super) fn note(log: Option<&File>, stage: &'static str, status: i32) {
    if let Some(mut out) = log {
        let _ = writeln!(out, "[Nexus] prefix stage={stage} status={status}");
    }
}
pub(super) fn status(s: ExitStatus) -> i32 {
    s.code().unwrap_or_else(|| -s.signal().unwrap_or(1))
}
fn same(a: &File, b: &File) -> io::Result<bool> {
    let a = a.metadata()?;
    let b = b.metadata()?;
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Proof {
    Idle,
    Missing,
    TimedOut,
    Drained,
}
impl Proof {
    fn error(self) -> io::Error {
        invalid(match self {
            Self::Drained => WAIT,
            Self::TimedOut => TIMEOUT,
            _ => LOST,
        })
    }
}
struct Pin {
    plan: Shared,
    server: File,
    prefix: File,
}
#[derive(Clone, Copy)]
enum WaitMode {
    Passive,
    Recheck,
    StopCleanup,
}
impl Pin {
    fn prefix_matches(&self) -> io::Result<()> {
        if let Some(lease) = &self.plan.writer_lease {
            if !same(lease, &directory(&self.plan.compat)?)? {
                return Err(invalid(LOST));
            }
        }
        if !same(&self.prefix, &directory(&self.plan.compat.join("pfx"))?)? {
            return Err(invalid(LOST));
        }
        Ok(())
    }
    fn verify_retry(&self, root: &Path, compat: &File) -> io::Result<()> {
        let lease = self
            .plan
            .writer_lease
            .as_ref()
            .ok_or_else(|| invalid(LOST))?;
        if self.plan.root != root
            || !same(compat, lease)?
            || !same(&self.server, &self.plan.server_file()?)?
        {
            return Err(invalid(LOST));
        }
        self.prefix_matches()
    }
    fn matching_server(&self) -> io::Result<()> {
        self.prefix_matches()?;
        if !same(&self.server, &self.plan.server_file()?)? {
            return Err(invalid(LOST));
        }
        Ok(())
    }
    fn command(&self, display: &DisplayEnv, arg: &str, by_path: bool) -> io::Result<Command> {
        let mut command = if arg == "-w" && by_path {
            // Same verified runtime path as preflight and the game session.
            let mut cmd = steamrt::helper(self.plan.root.join("files/bin/wineserver"))?;
            cmd.arg("-w");
            cmd
        } else if arg == "-w" {
            steamrt::pinned_wait(&self.server)?
        } else {
            let path = format!(
                "/proc/{}/fd/{}",
                std::process::id(),
                self.server.as_raw_fd()
            );
            let mut cmd = steamrt::helper(path)?;
            cmd.arg(arg);
            cmd
        };
        command
            .env_clear()
            .envs(display.iter().map(|(k, v)| (*k, v)))
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        environment(
            &mut command,
            &self.plan.root,
            &self.plan.compat,
            &self.plan.home,
            self.plan.host_libraries,
        )?;
        command
            .env("WINEDLLOVERRIDES", &self.plan.wine_overrides)
            .env("WINEDEBUG", "-all");
        steamrt::environment(&mut command, &self.plan.root, &self.plan.compat, false)?;
        Ok(command)
    }
    // None means the original wait was interrupted by a stop request. A retry
    // is read-only and may never turn cancellation into a new -k writer.
    fn wait(
        &self,
        display: &DisplayEnv,
        log: Option<&File>,
        mode: WaitMode,
        interrupt: impl Fn() -> bool,
    ) -> io::Result<Option<()>> {
        let identity_error =
            |e: &io::Error| note(log, "wait-identity", e.raw_os_error().unwrap_or(-1));
        self.prefix_matches().inspect_err(identity_error)?;
        // If a runtime was replaced while stopping, only the captured inode can
        // clean up that original session. Never try another transport after a
        // failed wait. A later Play must match the captured runtime throughout.
        let by_path = !matches!(mode, WaitMode::StopCleanup);
        if by_path {
            self.matching_server().inspect_err(identity_error)?;
        }
        note(
            log,
            match mode {
                WaitMode::Passive => "wait",
                WaitMode::Recheck => "recheck",
                WaitMode::StopCleanup => "wait-pinned",
            },
            0,
        );
        let child = self
            .command(display, "-w", by_path)
            .and_then(|mut cmd| cmd.spawn())
            .inspect_err(|e| note(log, "wait-spawn", e.raw_os_error().unwrap_or(-1)))?;
        let mut waiter = OwnedHelper { child, group: true };
        let end = Instant::now() + steamrt::probe_timeout(true);
        loop {
            if let Some(s) = waiter
                .child
                .try_wait()
                .inspect_err(|e| note(log, "wait-error", e.raw_os_error().unwrap_or(-1)))?
            {
                note(log, "wait-exit", status(s));
                if !s.success() {
                    return Err(invalid(WAIT));
                }
                (if by_path {
                    self.matching_server()
                } else {
                    self.prefix_matches()
                })
                .inspect_err(identity_error)?;
                return Ok(Some(()));
            }
            if interrupt() {
                note(log, "wait-interrupted", 0);
                return Ok(None);
            }
            if Instant::now() >= end {
                note(log, "wait-timeout", 0);
                return Err(invalid(WAIT));
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}
struct Pending {
    pin: Arc<Pin>,
    proof: Proof,
    checking: Mutex<()>,
}
static PENDING: Mutex<Vec<Arc<Pending>>> = Mutex::new(Vec::new());

// Transfer the original locked file description to the next preparation. No
// unlock/relock window and no registry lock held during pressure-vessel startup.
pub(super) fn acquire(
    compat: File,
    path: &Path,
    root: &Path,
    display: &DisplayEnv,
    cancel: &AtomicBool,
    log: Option<&File>,
) -> io::Result<Arc<File>> {
    let pending = PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|p| p.pin.plan.compat == path)
        .cloned();
    let Some(pending) = pending else {
        compat.try_lock().map_err(|_| invalid(BUSY))?;
        return Ok(Arc::new(compat));
    };
    if pending.proof != Proof::Drained {
        note(
            log,
            if pending.proof == Proof::TimedOut {
                "writer-timeout"
            } else {
                "unconfirmed"
            },
            0,
        );
        return Err(pending.proof.error());
    }
    let _checking = pending.checking.try_lock().map_err(|_| invalid(BUSY))?;
    let registered = |p: &Arc<Pending>| Arc::ptr_eq(p, &pending);
    if !PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(registered)
    {
        return Err(invalid(BUSY));
    }
    let pin = &pending.pin;
    let verify = || {
        pin.verify_retry(root, &compat).map_err(|_| {
            note(log, "recheck-identity", 0);
            invalid(LOST)
        })
    };
    cancelled(cancel)?;
    verify()?;
    let result = pin.wait(display, log, WaitMode::Recheck, || {
        cancel.load(Ordering::Acquire)
    });
    cancelled(cancel)?;
    if !matches!(result, Ok(Some(()))) {
        return Err(invalid(WAIT));
    }
    verify()?;
    let mut list = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    let i = list
        .iter()
        .position(registered)
        .ok_or_else(|| invalid(BUSY))?;
    let lease = pin
        .plan
        .writer_lease
        .as_ref()
        .ok_or_else(|| invalid(LOST))?
        .clone();
    list.swap_remove(i);
    Ok(lease)
}

pub(crate) struct ServerOwner {
    pin: Arc<Pin>,
    display: Vec<(&'static str, OsString)>,
    proof: Proof,
    pub(super) log: Option<File>,
}
impl ServerOwner {
    pub fn capture(plan: &Shared, display: &DisplayEnv) -> io::Result<Self> {
        let mut captured = plan.clone();
        let log = captured
            .prefix_log
            .take()
            .map(|f| f.try_clone())
            .transpose()?;
        let pin = Pin {
            plan: captured,
            server: plan.server_file()?,
            prefix: directory(&plan.compat.join("pfx"))?,
        };
        pin.prefix_matches()?;
        Ok(Self {
            pin: Arc::new(pin),
            display: display.to_vec(),
            proof: Proof::Idle,
            log,
        })
    }
    pub(crate) fn unconfirmed(&self) -> bool {
        self.proof != Proof::Idle
    }
    pub(crate) fn stage(&self, name: &'static str) {
        note(self.log.as_ref(), name, 0);
    }
    fn drain(
        &mut self,
        writer: &mut Scope,
        cancel: &AtomicBool,
        deadline: Instant,
        mut on_stop: impl FnMut(),
    ) -> io::Result<(ExitStatus, bool)> {
        self.proof = Proof::Missing;
        let mut stopping = None;
        loop {
            match writer.try_wait() {
                Ok(Some(s)) => {
                    self.proof = Proof::Drained;
                    note(self.log.as_ref(), "writer-done", status(s));
                    return Ok((s, stopping.is_some()));
                }
                Err(_) => {
                    note(self.log.as_ref(), "writer-missing-done", 0);
                    return Err(self.proof.error());
                }
                Ok(None) => (),
            }
            if stopping.is_none() && (cancel.load(Ordering::Acquire) || Instant::now() >= deadline)
            {
                note(
                    self.log.as_ref(),
                    if cancel.load(Ordering::Acquire) {
                        "writer-cancel"
                    } else {
                        "writer-deadline"
                    },
                    0,
                );
                writer.stop();
                on_stop();
                stopping = Some(Instant::now() + Duration::from_secs(10));
            }
            if stopping.is_some_and(|end| Instant::now() >= end) {
                self.proof = Proof::TimedOut;
                note(self.log.as_ref(), "writer-timeout", 0);
                return Err(self.proof.error());
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    pub fn run(
        &mut self,
        command: &Command,
        stderr: Stdio,
        cancel: &AtomicBool,
        deadline: Instant,
        on_stop: impl FnMut(),
    ) -> io::Result<ExitStatus> {
        cancelled(cancel)?;
        if self.unconfirmed() {
            return Err(self.proof.error());
        }
        let mut writer = Scope::spawn(command, Stdio::null(), stderr, None).inspect_err(|e| {
            note(
                self.log.as_ref(),
                "writer-spawn",
                e.raw_os_error().unwrap_or(-1),
            )
        })?;
        let (s, stopping) = self.drain(&mut writer, cancel, deadline, on_stop)?;
        if !writer.entered() {
            note(self.log.as_ref(), "writer-not-admitted", status(s));
            self.proof = Proof::Idle;
            cancelled(cancel)?;
            return Err(invalid(steamrt::START_FAILED));
        }
        let stopped = self
            .settle(cancel, deadline)
            .map_err(|_| self.proof.error())?;
        cancelled(cancel)?;
        if stopped || stopping {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                steamrt::START_FAILED,
            ));
        }
        Ok(s)
    }
    pub fn settle(&mut self, cancel: &AtomicBool, deadline: Instant) -> io::Result<bool> {
        if matches!(self.proof, Proof::Missing | Proof::TimedOut) {
            return Err(self.proof.error());
        }
        let stop = || cancel.load(Ordering::Acquire) || Instant::now() >= deadline;
        let mut stopping = false;
        loop {
            if !stopping && stop() {
                stopping = true;
                self.pin
                    .prefix_matches()
                    .inspect_err(|_| note(self.log.as_ref(), "stop-identity", -1))?;
                let command = self
                    .pin
                    .command(&self.display, "-k", false)
                    .inspect_err(|e| {
                        note(
                            self.log.as_ref(),
                            "stop-command",
                            e.raw_os_error().unwrap_or(-1),
                        )
                    })?;
                let mut kill = Scope::spawn(&command, Stdio::null(), Stdio::null(), None)
                    .inspect_err(|e| {
                        note(
                            self.log.as_ref(),
                            "stop-spawn",
                            e.raw_os_error().unwrap_or(-1),
                        )
                    })?;
                self.proof = Proof::Missing;
                let end = Instant::now() + Duration::from_secs(10);
                loop {
                    if let Some(s) = kill
                        .try_wait()
                        .inspect_err(|_| note(self.log.as_ref(), "stop-missing-done", 0))?
                    {
                        note(self.log.as_ref(), "stop-done", status(s));
                        break;
                    }
                    if Instant::now() >= end {
                        kill.stop();
                        self.proof = Proof::TimedOut;
                        note(self.log.as_ref(), "stop-timeout", 0);
                        return Err(self.proof.error());
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                self.proof = Proof::Drained;
            }
            if self
                .pin
                .wait(
                    &self.display,
                    self.log.as_ref(),
                    if stopping {
                        WaitMode::StopCleanup
                    } else {
                        WaitMode::Passive
                    },
                    || !stopping && stop(),
                )?
                .is_some()
            {
                self.proof = Proof::Idle;
                return Ok(stopping || cancel.load(Ordering::Acquire));
            }
        }
    }
}
impl Drop for ServerOwner {
    fn drop(&mut self) {
        if self.unconfirmed() && self.pin.plan.writer_lease.is_some() {
            PENDING
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(Arc::new(Pending {
                    pin: self.pin.clone(),
                    proof: self.proof,
                    checking: Mutex::new(()),
                }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

    struct Fixture {
        _dir: tempfile::TempDir,
        compat: PathBuf,
        root: PathBuf,
        log: PathBuf,
    }
    impl Fixture {
        fn new() -> (Self, ServerOwner) {
            let dir = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap();
            let compat = dir.path().join("private-canary prefix");
            let root = dir.path().join("runtime");
            let log = dir.path().join("stage.log");
            fs::create_dir_all(compat.join("pfx")).unwrap();
            fs::set_permissions(&compat, fs::Permissions::from_mode(0o700)).unwrap();
            fs::create_dir_all(root.join("files/bin")).unwrap();
            for (p, body) in [
                ("proton", "#!/bin/sh\nexit 0\n"),
                (
                    "files/bin/wineserver",
                    r#"#!/bin/sh
echo "$1" >> "$WINEPREFIX/trace"
test "$1" = -w || exit 44
test -e "$WINEPREFIX/ready" || exit 31
exit 0
"#,
                ),
            ] {
                fs::write(root.join(p), body).unwrap();
                fs::set_permissions(root.join(p), fs::Permissions::from_mode(0o755)).unwrap();
            }
            let mut plan =
                Shared::capture(&root, &compat, dir.path(), false, String::new()).unwrap();
            let lease = File::open(&compat).unwrap();
            lease.try_lock().unwrap();
            plan.writer_lease = Some(Arc::new(lease));
            let mut owner = ServerOwner::capture(&plan, &[]).unwrap();
            owner.log = Some(File::create(&log).unwrap());
            (
                Self {
                    _dir: dir,
                    compat,
                    root,
                    log,
                },
                owner,
            )
        }
        fn retry(&self, cancel: bool) -> io::Result<Arc<File>> {
            acquire(
                File::open(&self.compat)?,
                &self.compat,
                &self.root,
                &[],
                &AtomicBool::new(cancel),
                None,
            )
        }
        fn held(&self) {
            assert!(File::open(&self.compat).unwrap().try_lock().is_err());
        }
        fn fail_wait(&self, mut owner: ServerOwner) {
            let mut cmd = steamrt::helper(self.root.join("proton")).unwrap();
            cmd.env_clear();
            let err = owner
                .run(
                    &cmd,
                    Stdio::null(),
                    &AtomicBool::new(false),
                    Instant::now() + Duration::from_secs(5),
                    || {},
                )
                .unwrap_err();
            assert_eq!(err.to_string(), WAIT);
            drop(owner);
            self.held();
        }
    }

    #[test]
    fn completed_writer_requires_a_positive_recheck_and_transfers_the_same_lease() {
        let (f, owner) = Fixture::new();
        let original = Arc::downgrade(owner.pin.plan.writer_lease.as_ref().unwrap());
        f.fail_wait(owner);
        let log = fs::read_to_string(&f.log).unwrap();
        assert!(
            log.contains("writer-done status=0")
                && log.contains("wait-exit status=31")
                && !log.contains("private-canary")
        );
        assert_eq!(
            f.retry(true).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(f.retry(false).unwrap_err().to_string(), WAIT);
        f.held();
        fs::write(f.compat.join("pfx/ready"), b"ready").unwrap();
        let held = f.retry(false).unwrap();
        assert!(Arc::ptr_eq(&held, &original.upgrade().unwrap()));
        f.held();
        assert_eq!(
            fs::read_to_string(f.compat.join("pfx/trace")).unwrap(),
            "-w\n-w\n-w\n"
        );
        drop(held);
        File::open(&f.compat).unwrap().try_lock().unwrap();
    }

    #[test]
    fn missing_done_or_writer_timeout_never_probes_or_releases() {
        for timed_out in [false, true] {
            let (f, mut owner) = Fixture::new();
            if timed_out {
                owner.proof = Proof::TimedOut;
            } else {
                let mut cmd = steamrt::helper(f.root.join("proton")).unwrap();
                cmd.env_clear();
                let mut child = Scope::spawn(&cmd, Stdio::null(), Stdio::null(), None).unwrap();
                child.discard_completion();
                assert!(owner
                    .drain(
                        &mut child,
                        &AtomicBool::new(false),
                        Instant::now() + Duration::from_secs(1),
                        || {}
                    )
                    .is_err());
            }
            drop(owner);
            assert_eq!(
                f.retry(false).unwrap_err().to_string(),
                if timed_out { TIMEOUT } else { LOST }
            );
            f.held();
            assert!(!f.compat.join("pfx/trace").exists());
        }
    }

    #[test]
    fn even_identical_replacement_server_or_different_prefix_refuses_recovery() {
        let (f, owner) = Fixture::new();
        f.fail_wait(owner);
        let server = f.root.join("files/bin/wineserver");
        let replacement = f.root.join("files/bin/replacement");
        fs::copy(&server, &replacement).unwrap();
        let old = f.root.join("files/bin/original");
        assert!(
            server.starts_with(f._dir.path())
                && replacement.starts_with(f._dir.path())
                && old.starts_with(f._dir.path())
        );
        fs::rename(&server, &old).unwrap();
        fs::rename(&replacement, &server).unwrap();
        assert_eq!(f.retry(false).unwrap_err().to_string(), LOST);
        f.held();
        fs::rename(&server, &replacement).unwrap();
        fs::rename(&old, &server).unwrap();
        let prefix = f.compat.join("pfx");
        let moved = f.compat.join("previous");
        assert!(prefix.starts_with(f._dir.path()) && moved.starts_with(f._dir.path()));
        fs::rename(&prefix, &moved).unwrap();
        fs::create_dir(&prefix).unwrap();
        assert_eq!(f.retry(false).unwrap_err().to_string(), LOST);
        f.held();
        assert!(!prefix.join("trace").exists());
        assert_eq!(fs::read_to_string(moved.join("trace")).unwrap(), "-w\n");
    }
}
