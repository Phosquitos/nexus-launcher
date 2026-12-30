//! One private, single-purpose host subreaper per SDK or prefix writer.
//! No global waitpid in Core. A new process group/session does not change ancestry.
use nix::libc;
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        linux::net::SocketAddrExt,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            net::{SocketAddr, UnixListener, UnixStream},
            process::{CommandExt, ExitStatusExt},
        },
    },
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub(crate) const MODE: &str = "--nexus-writer-scope";
const ENTRY: &str = "NEXUS_RUST_ENTER";
fn lost() -> io::Error {
    io::Error::other(super::WAIT_FAILED)
}

pub(crate) struct Scope {
    monitor: Child,
    channel: Option<UnixStream>,
    pub(crate) main_pid: Option<u32>,
    result: Option<(ExitStatus, bool)>,
    lost: bool,
}
#[cfg(test)]
impl From<Child> for Scope {
    fn from(monitor: Child) -> Self {
        Self {
            monitor,
            channel: None,
            main_pid: None,
            result: None,
            lost: false,
        }
    }
}
impl Scope {
    // Inputs are env_clear commands with null stdin. Send the original argv as
    // bytes, not text, and never add the game or its secrets to the monitor argv.
    pub(crate) fn spawn(
        cmd: &Command,
        out: Stdio,
        err: Stdio,
        arg0: Option<&str>,
    ) -> io::Result<Self> {
        let mut words = Vec::new();
        for word in std::iter::once(cmd.get_program())
            .chain(std::iter::once(
                arg0.map(OsStr::new).unwrap_or(cmd.get_program()),
            ))
            .chain(cmd.get_args())
        {
            if word.as_bytes().contains(&0) {
                return Err(lost());
            }
            words.extend_from_slice(word.as_bytes());
            words.push(0);
        }
        if words.len() > 8 * 1024 * 1024 {
            return Err(lost());
        }
        let (mut client, server) = UnixStream::pair()?;
        client.set_read_timeout(Some(Duration::from_secs(3)))?;
        client.set_write_timeout(Some(Duration::from_secs(3)))?;
        let mut launch = Command::new("/proc/self/exe");
        #[cfg(not(test))]
        launch.arg(MODE);
        #[cfg(test)]
        launch
            .args(["--exact", "steamrt::scope::tests::dispatch", "--nocapture"])
            .env_clear()
            .env("NEXUS_SCOPE_FIXTURE", "1");
        #[cfg(not(test))]
        launch.env_clear();
        for (k, v) in cmd.get_envs() {
            if let Some(v) = v {
                launch.env(k, v);
            }
        }
        if let Some(cwd) = cmd.get_current_dir() {
            launch.current_dir(cwd);
        }
        // portable_command and the isolated runner execute an already verified
        // inode. Transfer that exact fd to this exec only; restore CLOEXEC below.
        if let Some(fd) = program_fd(cmd.get_program()) {
            unsafe {
                launch.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        launch
            .stdin(Stdio::from(OwnedFd::from(server)))
            .stdout(out)
            .stderr(err)
            .process_group(0);
        let mut monitor = launch.spawn()?;
        drop(launch);
        // No child is possible until the single GO byte. After GO all errors
        // must stay attached to the owner, including a missing PID response.
        let start = (|| -> io::Result<()> {
            let mut ready = [0];
            client.read_exact(&mut ready)?;
            if ready != *b"R" {
                return Err(lost());
            }
            client.write_all(&(words.len() as u32).to_ne_bytes())?;
            client.write_all(&words)?;
            client.write_all(b"G")
        })();
        if let Err(e) = start {
            let _ = monitor.kill();
            let _ = monitor.wait();
            return Err(e);
        }
        let mut pid = [0; 4];
        let failed = client.read_exact(&mut pid).is_err();
        let main_pid = Some(u32::from_ne_bytes(pid)).filter(|&p| p > 0 && !failed);
        if failed {
            let _ = client.shutdown(Shutdown::Write);
        }
        Ok(Self {
            monitor,
            channel: Some(client),
            main_pid,
            result: None,
            lost: failed,
        })
    }
    pub(crate) fn stop(&mut self) {
        if let Some(socket) = &self.channel {
            let _ = socket.shutdown(Shutdown::Write);
        }
        #[cfg(test)]
        if self.channel.is_none() && matches!(self.monitor.try_wait(), Ok(None)) {
            unsafe {
                libc::kill(-(self.monitor.id() as i32), libc::SIGTERM);
            }
            let _ = self.monitor.kill();
        }
    }
    pub(crate) fn entered(&self) -> bool {
        self.result.is_some_and(|(_, entered)| entered)
    }
    pub(crate) fn unconfirmed(&self) -> bool {
        self.lost
    }
    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some((status, _)) = self.result {
            return Ok(Some(status));
        }
        let status = match self.monitor.try_wait() {
            Ok(Some(s)) => s,
            Ok(None) => return Ok(None),
            Err(e) => {
                self.lost = true;
                return Err(e);
            }
        };
        let Some(socket) = &mut self.channel else {
            return Ok(Some(status));
        };
        let mut done = [0; 6];
        if self.lost
            || !status.success()
            || socket.read_exact(&mut done).is_err()
            || done[0] != b'D'
            || done[1] > 1
        {
            self.lost = true;
            return Err(lost());
        }
        let status = ExitStatus::from_raw(i32::from_ne_bytes(done[2..].try_into().unwrap()));
        self.result = Some((status, done[1] != 0));
        Ok(Some(status))
    }
    #[cfg(test)]
    pub(crate) fn wait(&mut self) -> io::Result<ExitStatus> {
        self.monitor.wait()?;
        self.try_wait()?.ok_or_else(lost)
    }
    #[cfg(test)]
    pub(crate) fn discard_completion(&mut self) {
        assert!(self.monitor.wait().unwrap().success());
        self.channel
            .as_mut()
            .unwrap()
            .read_exact(&mut [0; 6])
            .unwrap();
    }
    #[cfg(test)]
    pub(crate) fn close_fixture_input(&mut self) {
        drop(self.monitor.stdin.take());
    }
}
fn program_fd(word: &OsStr) -> Option<i32> {
    word.to_str()?
        .strip_prefix("/proc/self/fd/")?
        .parse()
        .ok()
        .filter(|&fd| fd >= 3)
}

// A fresh abstract address has no persistent inode to remove or recreate.
// This grants entry only, never proof of completion. The inner script must
// request it before exec, even when delayed by a host launch tool.
pub(super) fn gate() -> io::Result<(UnixListener, String)> {
    let mut random = [0; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let name = format!("nexus-{:032x}", u128::from_ne_bytes(random));
    let listener = UnixListener::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes())?)?;
    listener.set_nonblocking(true)?;
    Ok((listener, name))
}

pub(crate) fn entry() -> io::Result<()> {
    let mut socket = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    // No other thread or signal handler waits for children in this mode.
    unsafe {
        if libc::signal(libc::SIGCHLD, libc::SIG_DFL) == libc::SIG_ERR
            || libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    let (listener, name) = gate()?;
    socket.write_all(b"R")?;
    let mut len = [0; 4];
    socket.read_exact(&mut len)?;
    let len = u32::from_ne_bytes(len) as usize;
    if !(3..=8 * 1024 * 1024).contains(&len) {
        return Err(lost());
    }
    let mut bytes = vec![0; len];
    socket.read_exact(&mut bytes)?;
    let mut go = [0];
    socket.read_exact(&mut go)?;
    if go != *b"G" || bytes.pop() != Some(0) {
        return Err(lost());
    }
    let mut words = bytes
        .split(|&v| v == 0)
        .map(|w| OsString::from_vec(w.to_vec()));
    let program = words.next().ok_or_else(lost)?;
    if let Some(fd) = program_fd(&program) {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let mut command = Command::new(program);
    command
        .arg0(words.next().ok_or_else(lost)?)
        .args(words)
        .env(ENTRY, name)
        .stdin(Stdio::null())
        .process_group(0);
    let child = command.spawn();
    let pid = child.as_ref().map(Child::id).unwrap_or(0);
    let _ = socket.write_all(&pid.to_ne_bytes());
    let mut main = if pid == 0 { Some(125 << 8) } else { None };
    let mut stopping = None;
    let mut entered = false;
    let mut gate = Some(listener);
    loop {
        let mut status = 0;
        let reaped = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG | libc::__WALL) };
        if reaped < 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ECHILD) if main.is_some() => break,
                _ => return Err(e),
            }
        }
        if reaped > 0 {
            if reaped == pid as i32 {
                main = Some(status);
            }
            continue;
        }
        let mut request = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if stopping.is_none() && unsafe { libc::poll(&mut request, 1, 0) } > 0 {
            stopping = Some(Instant::now());
            gate.take();
            if main.is_none() {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGTERM);
                }
            }
        }
        if let Some(start) = stopping {
            // No reaping between enumeration and signals: even a child which
            // exits in this interval retains its PID as a zombie. New orphans
            // are adopted on the next pass, including bwrap's new session.
            let signal = if start.elapsed() >= Duration::from_secs(2) {
                libc::SIGKILL
            } else {
                libc::SIGTERM
            };
            // Linux can reparent an orphan to the thread-group leader when
            // entry runs on a worker thread (for example under libtest).
            let leader = std::process::id();
            let extra = (unsafe { libc::gettid() } as u32 != leader)
                .then(|| format!("/proc/self/task/{leader}/children"));
            for path in std::iter::once("/proc/thread-self/children").chain(extra.as_deref()) {
                let Ok(children) = fs::read_to_string(path) else { continue };
                for id in children
                    .split_whitespace()
                    .filter_map(|s| s.parse::<i32>().ok())
                    .filter(|&id| id > 1)
                {
                    unsafe {
                        libc::kill(id, signal);
                    }
                }
            }
        } else if let Some(listener) = &gate {
            if let Ok((mut peer, _)) = listener.accept() {
                entered = true;
                gate.take();
                let _ = peer.write_all(b"G");
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(gate);
    socket.write_all(&[b'D', u8::from(entered)])?;
    socket.write_all(&main.ok_or_else(lost)?.to_ne_bytes())
}

#[cfg(test)]
mod tests {
    #[test]
    fn dispatch() {
        if std::env::var_os("NEXUS_SCOPE_FIXTURE").is_some() {
            super::entry().unwrap();
        }
    }
}
