//! One pinned container per Nexus instance, independent of Proton family, game
//! library, import location and prefix schema. No Steam installation or pointer.
use crate::core::{beneath, directory, invalid};
use crate::core_components::transfer::Meter;
use crate::core_runtime_import::rename_new;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

#[path = "steamrt_command.rs"]
mod command;
pub(crate) use command::{environment, game, helper, pinned_wait, vc_helper};

const VERSION: &str = "4.0.20261209.273066";
pub(crate) const PHASE: &str =
    "Preparing Steam Linux Runtime 4. Nexus will download it from Valve if needed.";
pub(crate) const START_FAILED: &str = "Nexus could not start Steam Linux Runtime 4 or check the Wine prefix. Check that your system allows pressure-vessel containers.";
pub(crate) const WAIT_FAILED: &str = "Steam Linux Runtime 4 could not confirm that Wine exited. Keep Nexus open and retry Stop. Cloud sync has not started.";
pub(crate) const LOST: &str = "Nexus lost confirmation that all game processes exited. Cloud sync was not requested. Close any remaining game processes before restarting Nexus.";
pub(crate) const URL: &str =
    "https://repo.steampowered.com/steamrt4/images/4.0.20261209.273066/SteamLinuxRuntime_4.tar.xz";
const SIZE: u64 = 175_324_116;
// Valve's versioned SHA256SUMS, not a mutable 'latest' channel.
const ARCHIVE: &str = "137c4bbb3527de425518e404b9b188c88f07886fecc29504134f29e7f28ee0ef";
const TREE: &str = "1fec0ee8d0661e4a2ea49ddba35f46d2446d1174fe5152b43f0735b0546d08c8";
const LIMIT: u64 = 1024 * 1024 * 1024;

#[path = "steamrt_scope.rs"]
pub(crate) mod scope;
pub(crate) use scope::Scope;

pub(crate) fn probe_timeout(wait: bool) -> std::time::Duration {
    // A cold pressure-vessel start includes driver discovery and copying the
    // platform. Fixture executables have no such startup cost.
    std::time::Duration::from_millis(if !cfg!(test) {
        15_000
    } else if wait {
        250
    } else {
        2000
    })
}

const INTEGRITY: &str =
    "Steam Linux Runtime 4 could not be verified. Check the storage location and try again.";
const OFFLINE: &str =
    "Connect to the internet and try again to install or repair Steam Linux Runtime 4.";
const BUSY: &str = "The shared runtime folder is being used by another session";
fn bad() -> io::Error {
    invalid(INTEGRITY)
}

#[derive(Debug)]
struct InstallFailure(io::Error);
impl std::fmt::Display for InstallFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Nexus could not download or install Steam Linux Runtime 4. Check your connection, storage space and folder permissions, then try again.")
    }
}
impl std::error::Error for InstallFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}
fn install_error(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::Interrupted
        || matches!(error.to_string().as_str(), INTEGRITY | OFFLINE | BUSY)
    {
        error
    } else {
        io::Error::new(error.kind(), InstallFailure(error))
    }
}
fn check(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "The installation was cancelled. Existing files were kept.",
        ));
    }
    Ok(())
}
fn store() -> io::Result<PathBuf> {
    Ok(crate::app_paths::instance_data_directory()?.join("steamrt4"))
}
fn owned(path: &Path, private: bool) -> io::Result<File> {
    let file = directory(path)?;
    let meta = file.metadata()?;
    if path.canonicalize()? != path
        || meta.uid() != fs::metadata("/proc/self")?.uid()
        || meta.mode() & (if private { 0o077 } else { 0o022 }) != 0
    {
        return Err(bad());
    }
    Ok(file)
}
fn child(parent: &Path, name: &str) -> io::Result<File> {
    let path = parent.join(name);
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    owned(&path, true)
}
fn hash_file(
    path: &Path,
    owner: u32,
    remaining: &mut u64,
    cancel: &AtomicBool,
) -> io::Result<(bool, [u8; 32])> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != owner || meta.mode() & 0o6022 != 0 {
        return Err(bad());
    }
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        check(cancel)?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        *remaining = remaining.checked_sub(count as u64).ok_or_else(bad)?;
        hash.update(&buffer[..count]);
    }
    Ok((meta.mode() & 0o100 != 0, hash.finalize().into()))
}

// Depth-first, byte-sorted siblings: relative path + NUL, then d, l +
// target + NUL, or x/f + raw SHA256. Ignore umask-dependent read bits and
// hardlink counts: pressure-vessel links platform files into its variable dir.
struct Inventory<'a> {
    owner: u32,
    cancel: &'a AtomicBool,
    hash: Sha256,
    bytes: u64,
    entries: usize,
}
impl Inventory<'_> {
    fn walk(&mut self, parent: &File, relative: &Path) -> io::Result<()> {
        if relative.components().count() > 64 {
            return Err(bad());
        }
        let mut rows = Vec::new();
        for entry in fs::read_dir(beneath(parent))? {
            check(self.cancel)?;
            self.entries = self.entries.checked_sub(1).ok_or_else(bad)?;
            rows.push(entry?.file_name());
        }
        rows.sort();
        for name in rows {
            let path = beneath(parent).join(&name);
            let rel = relative.join(&name);
            let meta = path.symlink_metadata()?;
            if meta.uid() != self.owner {
                return Err(bad());
            }
            self.hash.update(rel.as_os_str().as_bytes());
            self.hash.update([0]);
            if meta.is_symlink() {
                self.hash.update(b"l");
                self.hash
                    .update(fs::read_link(path)?.as_os_str().as_bytes());
                self.hash.update([0]);
            } else if meta.is_dir() {
                if meta.mode() & 0o022 != 0 {
                    return Err(bad());
                }
                self.hash.update(b"d");
                self.walk(&directory(&path)?, &rel)?;
            } else if meta.is_file() {
                let (executable, digest) =
                    hash_file(&path, self.owner, &mut self.bytes, self.cancel)?;
                self.hash.update(if executable { b"x" } else { b"f" });
                self.hash.update(digest);
            } else {
                return Err(bad());
            }
        }
        Ok(())
    }
}
fn identity(path: &Path, cancel: &AtomicBool) -> io::Result<String> {
    let root = owned(path, false)?;
    let mut inventory = Inventory {
        owner: root.metadata()?.uid(),
        cancel,
        hash: Sha256::new(),
        bytes: LIMIT,
        entries: 8028,
    };
    inventory.walk(&root, Path::new(""))?;
    Ok(format!("{:x}", inventory.hash.finalize()))
}
pub(super) fn verify(path: &Path, cancel: &AtomicBool) -> io::Result<()> {
    if identity(path, cancel)? != TREE {
        return Err(bad());
    }
    Ok(())
}
fn download(
    mut reader: impl Read,
    file: &mut File,
    size: u64,
    pin: &str,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let mut remaining = size;
    let mut hash = Sha256::new();
    let mut buffer = [0; 131072];
    loop {
        check(cancel)?;
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        remaining = remaining.checked_sub(count as u64).ok_or_else(bad)?;
        hash.update(&buffer[..count]);
        file.write_all(&buffer[..count])?;
    }
    if remaining != 0 || format!("{:x}", hash.finalize()) != pin {
        return Err(bad());
    }
    file.sync_all()
}

// Hold this shared directory lock until the last external wait and cloud sync.
// A different launcher cannot repair the captured depot under a live session.
pub(crate) fn acquire(
    cancel: &AtomicBool,
    offline: bool,
    meter: Option<&Meter>,
) -> io::Result<File> {
    check(cancel)?;
    if cfg!(test) {
        return File::open("/dev/null");
    } // existing synthetic Proton fixtures never use the network
    acquire_in(
        store().map_err(install_error)?,
        cancel,
        offline,
        meter,
        crate::core_components::steamrt_response,
    )
    .map_err(install_error)
}

fn acquire_in<R: Read>(
    base: PathBuf,
    cancel: &AtomicBool,
    offline: bool,
    meter: Option<&Meter>,
    source: impl FnOnce() -> io::Result<R>,
) -> io::Result<File> {
    check(cancel)?;
    let parent = base.parent().ok_or_else(bad)?;
    owned(parent, false)?;
    let lock = child(parent, "steamrt4")?;
    let target = base.join(VERSION);
    lock.try_lock_shared().map_err(|_| invalid(BUSY))?;
    if verify(&target, cancel).is_ok() {
        child(&base, "var")?;
        return Ok(lock);
    }
    check(cancel)?;
    if offline {
        return Err(invalid(OFFLINE));
    }
    lock.try_lock().map_err(|_| invalid(BUSY))?;
    // flock conversion is not atomic. Recheck after gaining exclusivity.
    if verify(&target, cancel).is_err() {
        check(cancel)?;
        let existing = match target.symlink_metadata() {
            Ok(_) => Some(owned(&target, false)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let mut archive = tempfile::NamedTempFile::new_in(&base)?;
        let input = source()?;
        download(
            Meter::reader(meter, input, Some(SIZE)),
            archive.as_file_mut(),
            SIZE,
            ARCHIVE,
            cancel,
        )?;
        let mut stage = tempfile::Builder::new()
            .prefix(".steamrt-stage-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&base)?;
        let extracted = crate::core_runtime_archive::materialize_steamrt(
            archive.as_file(),
            &directory(stage.path())?,
            cancel,
        )?;
        check(cancel)?;
        if let Some(old) = existing {
            let now = owned(&target, false)?.metadata()?;
            if (now.dev(), now.ino()) != (old.metadata()?.dev(), old.metadata()?.ino()) {
                return Err(bad());
            }
            // Atomically exchange; on failure the original name stays intact.
            // Keep the quarantined tree rather than deleting unknown contents.
            crate::core_runtime_import::exchange(&extracted, &target)?;
            stage.disable_cleanup(true);
        } else {
            rename_new(&extracted, &target)?;
        }
        lock.sync_all()?;
    }
    child(&base, "var")?;
    lock.try_lock_shared().map_err(|_| bad())?;
    Ok(lock)
}

#[cfg(test)]
#[path = "steamrt_tests.rs"]
mod tests;
