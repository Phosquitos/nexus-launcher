//! Play the selected cue only inside the app-owned in-game overlay.
//!
//! Desktop notifications remain on the OS notification route and never call
//! this module. The overlay has no portable desktop DND signal, so this cue
//! makes no OS DND guarantee.
use nix::{
    fcntl::{fcntl, FcntlArg, SealFlag},
    sys::memfd::{memfd_create, MemFdCreateFlag},
};
use std::{
    fs::{self, File},
    io::{self, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt},
            process::CommandExt,
        },
    },
    path::Path,
    process::{Child, Command, Stdio},
};

#[cfg(nexus_notification_cue)]
const CUE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/notification-017.pcm"));

#[must_use]
pub(super) struct Playback(Child);

impl Drop for Playback {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(test)]
pub(super) fn available() -> bool {
    cfg!(nexus_notification_cue)
}

#[cfg(nexus_notification_cue)]
fn cue_file() -> io::Result<File> {
    let mut file = File::from(memfd_create(
        c"nexus-notification-cue",
        MemFdCreateFlag::MFD_CLOEXEC | MemFdCreateFlag::MFD_ALLOW_SEALING,
    )?);
    file.write_all(CUE)?;
    file.rewind()?;
    fcntl(
        file.as_raw_fd(),
        FcntlArg::F_ADD_SEALS(
            SealFlag::F_SEAL_WRITE
                | SealFlag::F_SEAL_SHRINK
                | SealFlag::F_SEAL_GROW
                | SealFlag::F_SEAL_SEAL,
        ),
    )?;
    Ok(file)
}

#[cfg(nexus_notification_cue)]
fn trusted_player(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| {
        m.is_file() && m.uid() == 0 && m.mode() & 0o6022 == 0 && m.mode() & 0o111 != 0
    })
}

#[cfg(nexus_notification_cue)]
fn play_cue() -> Option<Playback> {
    let uid = fs::metadata("/proc/self").ok()?.uid();
    let runtime = format!("/run/user/{uid}");
    let socket = |name| {
        fs::metadata(Path::new(&runtime).join(name))
            .is_ok_and(|m| m.file_type().is_socket() && m.uid() == uid)
    };
    let pulse = Path::new("/usr/bin/paplay");
    let pipewire = Path::new("/usr/bin/pw-play");
    // Prefer the desktop default sink via the Pulse-compatible server, also
    // used by PipeWire desktops. Leave the generic event role unset: that role
    // can restore an unrelated mute or device. Respect the cue's own mute.
    let (binary, args) = if socket("pulse/native") && trusted_player(pulse) {
        (
            pulse,
            &[
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--client-name=Nexus Notification",
                "--stream-name=New notification",
                "--property=application.id=org.nexus.NotificationCue",
                "--device=@DEFAULT_SINK@",
            ][..],
        )
    } else if socket("pipewire-0") && trusted_player(pipewire) {
        (
            pipewire,
            &[
                "--raw",
                "--format=s16",
                "--rate=48000",
                "--channels=2",
                r#"--properties={ application.name = "Nexus Notification" application.id = "org.nexus.NotificationCue" node.name = "nexus.notification-notice" media.name = "New notification" }"#,
                "-",
            ][..],
        )
    } else {
        return None;
    };
    // Do not hand host helpers the AppImage loader path or any account data.
    let mut command = Command::new(binary);
    command
        .args(args)
        .env_clear()
        .current_dir("/")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("PIPEWIRE_RUNTIME_DIR", &runtime)
        .env("PULSE_SERVER", format!("unix:{runtime}/pulse/native"))
        .env("PULSE_BINARY", "/bin/false")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::from(cue_file().ok()?));
    let parent = std::process::id() as nix::libc::pid_t;
    // SAFETY: this executes after fork and before exec. The closure uses only
    // Linux syscalls and errno, with no locks or allocations in the child.
    unsafe {
        command.pre_exec(move || {
            use nix::libc::{self, c_ulong};
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as c_ulong, 0 as c_ulong, 0 as c_ulong, 0 as c_ulong) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::EPIPE));
            }
            Ok(())
        });
    }
    command.spawn().ok().map(Playback)
}

pub(super) fn play() -> Option<Playback> {
    #[cfg(nexus_notification_cue)]
    {
        play_cue()
    }
    #[cfg(not(nexus_notification_cue))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(nexus_notification_cue))]
    #[test]
    fn notification_cue_is_silent_without_private_input() {
        assert!(!available());
        assert!(play().is_none());
    }

    #[cfg(nexus_notification_cue)]
    #[test]
    fn embedded_notification_cue_matches_private_contract() {
        use std::io::Read;
        assert!(available());
        assert_eq!(CUE.len(), crate::notification_cue_contract::SIZE);
        assert!(crate::notification_cue_contract::matches(CUE));
        let mut file = cue_file().unwrap();
        let mut read = Vec::new();
        file.read_to_end(&mut read).unwrap();
        assert_eq!(read.as_slice(), CUE);
        assert!(file.write_all(b"modified").is_err());
    }
}
