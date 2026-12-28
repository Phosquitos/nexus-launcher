//! Private process boundary for the optional GStreamer Party media owner.
//! Neither credentials nor the profile path are arguments to this process.
use crate::core_social;
use nix::{
    fcntl::{fcntl, FcntlArg, OFlag, SealFlag},
    sys::memfd::{memfd_create, MemFdCreateFlag},
};
use serde_json::{json, Value};
use std::{
    fs::{self, File, Permissions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

#[cfg(nexus_party_media)]
const HELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nexus-party-media"));
#[cfg(not(nexus_party_media))]
const HELPER: &[u8] = &[];
const FRAME_CAP: usize = 384 * 1024;
const CONTROL_CAP: usize = 32 * 1024;
const SDP_CAP: usize = 100 * 1024;
const IO_TICK: Duration = Duration::from_millis(5);

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn text(value: &Value, cap: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= cap && !s.contains('\0'))
}
fn mid(value: &Value) -> Option<&str> {
    text(value, 128).filter(|s| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    })
}
fn sdp(value: &Value) -> Option<&str> {
    text(value, SDP_CAP).filter(|s| s.starts_with("v=0\r\n") && s.is_ascii())
}

pub(crate) fn built() -> bool {
    !HELPER.is_empty()
}

fn embedded_file() -> io::Result<File> {
    if !built() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Nexus Party audio was not built",
        ));
    }
    let mut file = File::from(memfd_create(
        c"nexus-party-media",
        MemFdCreateFlag::MFD_CLOEXEC | MemFdCreateFlag::MFD_ALLOW_SEALING,
    )?);
    file.write_all(HELPER)?;
    file.set_permissions(Permissions::from_mode(0o500))?;
    fcntl(
        file.as_raw_fd(),
        FcntlArg::F_ADD_SEALS(
            SealFlag::F_SEAL_WRITE
                | SealFlag::F_SEAL_GROW
                | SealFlag::F_SEAL_SHRINK
                | SealFlag::F_SEAL_SEAL,
        ),
    )?;
    Ok(file)
}

fn command(inode: &File, scratch: &Path) -> io::Result<Command> {
    let uid = fs::metadata("/proc/self")?.uid();
    let audio_socket = format!("unix:/run/user/{uid}/pulse/native");
    let mut cmd = Command::new(crate::core::beneath(inode));
    cmd.current_dir("/")
        .env_clear()
        // Load only system media plugins. A private scratch registry avoids
        // importing user GST/plugin configuration or writing their cache.
        .env("HOME", scratch)
        .env("XDG_CONFIG_HOME", scratch)
        .env("XDG_CACHE_HOME", scratch)
        .env("GST_REGISTRY", scratch.join("registry.bin"))
        .env("PULSE_SERVER", audio_socket)
        .env("PULSE_BINARY", "/bin/false")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Ok(cmd)
}

pub(crate) struct Answer {
    sdp: String,
    candidates: Vec<Value>,
}

/// Fixed diagnostics only. A rejection never contains relay data or a parser error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RelayAnswerRejection {
    Size,
    Json,
    Type,
    Status,
    Description,
    CandidateList,
    Candidate,
    CandidateRoute,
}
impl RelayAnswerRejection {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Size => "size",
            Self::Json => "json",
            Self::Type => "type",
            Self::Status => "status",
            Self::Description => "sdp",
            Self::CandidateList => "candidate-list",
            Self::Candidate => "candidate",
            Self::CandidateRoute => "candidate-route",
        }
    }
}

fn canonical_index_text(text: &str) -> Option<u64> {
    match text.as_bytes() {
        [digit @ b'0'..=b'9'] => Some(u64::from(digit - b'0')),
        [b'1', digit @ b'0'..=b'6'] => Some(10 + u64::from(digit - b'0')),
        _ => None,
    }
}

impl Answer {
    pub(crate) fn from_relay(raw: &str) -> Result<Self, RelayAnswerRejection> {
        if raw.len() > 128 * 1024 {
            return Err(RelayAnswerRejection::Size);
        }
        let value: Value = serde_json::from_str(raw).map_err(|_| RelayAnswerRejection::Json)?;
        if value["sdpType"] != "answer" {
            return Err(RelayAnswerRejection::Type);
        }
        if value["status"] != "success" {
            return Err(RelayAnswerRejection::Status);
        }
        let description = sdp(&value["sdp"])
            .ok_or(RelayAnswerRejection::Description)?
            .to_owned();
        let rows = value["iceCandidates"]
            .as_array()
            .filter(|rows| rows.len() <= 128)
            .ok_or(RelayAnswerRejection::CandidateList)?;
        let mut candidates = Vec::with_capacity(rows.len());
        for row in rows {
            let c = row["candidate"]
                .as_str()
                .filter(|s| s.len() <= 4096 && s.is_ascii() && !s.chars().any(char::is_control))
                .ok_or(RelayAnswerRejection::Candidate)?;
            let candidate = c.strip_prefix("a=").unwrap_or(c);
            if candidate.is_empty() || candidate == "end-of-candidates" {
                candidates.push(json!({"candidate":"a=end-of-candidates"}));
                continue;
            }
            let name = if row["sdpMid"].is_null() {
                None
            } else {
                Some(mid(&row["sdpMid"]).ok_or(RelayAnswerRejection::CandidateRoute)?)
            };
            let raw_index = &row["sdpMLineIndex"];
            let (index, normalized_index) = if raw_index.is_null() {
                (None, false)
            } else if let Some(number) = raw_index.as_u64().filter(|n| *n < 17) {
                (Some(number), false)
            } else {
                let number = raw_index
                    .as_str()
                    .and_then(canonical_index_text)
                    .filter(|_| name.is_some())
                    .ok_or(RelayAnswerRejection::CandidateRoute)?;
                (Some(number), true)
            };
            if !candidate.starts_with("candidate:") {
                return Err(RelayAnswerRejection::Candidate);
            }
            if name.is_none() && index.is_none() {
                return Err(RelayAnswerRejection::CandidateRoute);
            }
            // A final ASCII space becomes an incomplete extension in libnice.
            // Trim only that padding, after all byte, marker and route checks.
            let candidate = candidate.trim_end_matches(' ');
            let mut projected =
                json!({"candidate":candidate, "sdpMid":name, "sdpMLineIndex":index});
            if normalized_index {
                // Private helper provenance; no marker is copied from the relay.
                projected["normalizedMLineIndex"] = Value::Bool(true);
            }
            candidates.push(projected);
        }
        Ok(Self {
            sdp: description,
            candidates,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Track {
    pub(crate) mid: String,
    pub(crate) serial: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Relay {
    Connected(bool),
    PeerAdded { xuid: String, mid: String },
    PeerRemoved(String),
    PrivacyChanged,
    Disconnect,
}
impl Relay {
    fn parse(raw: &str) -> io::Result<Option<Self>> {
        let error = || invalid("Invalid Xbox voice relay control");
        let message: Value = serde_json::from_str(raw).map_err(|_| error())?;
        if !message.is_object() {
            return Err(error());
        }
        if message["channelVersion"] != 1 {
            return Ok(None);
        }
        let kind = message["type"].as_str().ok_or_else(error)?;
        if !matches!(
            kind,
            "RelayConnectionState"
                | "PeerAdded"
                | "PeerRemoved"
                | "PrivacyChanged"
                | "CleanDisconnect"
        ) {
            return Ok(None);
        }
        let payload: Value =
            serde_json::from_str(text(&message["contentMessage"], CONTROL_CAP).ok_or_else(error)?)
                .map_err(|_| error())?;
        if !payload.is_object() {
            return Err(error());
        }
        let user = || {
            text(&payload["xuid"], 20)
                .filter(|s| core_social::xuid(s))
                .map(str::to_owned)
                .ok_or_else(error)
        };
        Ok(Some(match kind {
            "RelayConnectionState" => {
                Self::Connected(text(&payload["state"], 32).ok_or_else(error)? == "Connected")
            }
            "PeerAdded" => Self::PeerAdded {
                xuid: user()?,
                mid: mid(&payload["transportSinkId"])
                    .ok_or_else(error)?
                    .to_owned(),
            },
            "PeerRemoved" => Self::PeerRemoved(user()?),
            "PrivacyChanged" => Self::PrivacyChanged,
            "CleanDisconnect" => Self::Disconnect,
            _ => unreachable!(),
        }))
    }
}

pub(crate) const OUTPUT_UNAVAILABLE: &str =
    "Party audio output is unavailable. Check the system output device, then reconnect to Party.";

#[derive(Debug)]
struct PlaybackUnavailable;
impl std::fmt::Display for PlaybackUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(OUTPUT_UNAVAILABLE)
    }
}
impl std::error::Error for PlaybackUnavailable {}

pub(crate) fn output_unavailable(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|e| e.is::<PlaybackUnavailable>())
}

pub(crate) enum Event {
    Ready,
    Offer(String),
    AnswerApplied,
    TransportReady,
    Active,
    Track(Track),
    Removed(Track),
    Relay(Relay),
    Peer { track: u32, applied: bool },
    Microphone { on: bool, ok: bool },
    MicrophoneLost,
    Speaking { own: bool, tracks: Vec<u32> },
    Output { on: bool, ok: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnswerEventFailure {
    NativeShape,
    NativeRoute,
    NativeDescription,
    Legacy,
    Eof,
    Partial,
    Read,
    Frame,
    Decode,
    Order,
}

impl AnswerEventFailure {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::NativeShape => "native-answer-shape",
            Self::NativeRoute => "native-answer-route",
            Self::NativeDescription => "native-answer-description",
            Self::Legacy => "helper-failed",
            Self::Eof => "helper-eof",
            Self::Partial => "helper-partial",
            Self::Read => "helper-read",
            Self::Frame => "helper-frame",
            Self::Decode => "helper-decode",
            Self::Order => "helper-order",
        }
    }
}

impl std::fmt::Display for AnswerEventFailure {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str(self.code())
    }
}
impl std::error::Error for AnswerEventFailure {}

pub(crate) fn answer_event_failure(error: &io::Error) -> Option<AnswerEventFailure> {
    error
        .get_ref()?
        .downcast_ref::<AnswerEventFailure>()
        .copied()
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum FailedAnswerEvent {
    FailedAnswer,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum FailedAnswerKind {
    Shape,
    Route,
    Description,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FailedAnswerFrame {
    #[serde(rename = "event")]
    _event: FailedAnswerEvent,
    kind: FailedAnswerKind,
}

fn decode(frame: &[u8], phase: Phase) -> io::Result<Option<Event>> {
    let error = || {
        phase.fault(
            AnswerEventFailure::Decode,
            "Invalid private Party audio reply",
        )
    };
    let value: Value = serde_json::from_slice(frame).map_err(|_| error())?;
    let keys = value.as_object().ok_or_else(error)?.len();
    let serial = || {
        value["track"]
            .as_u64()
            .filter(|n| (1..=i32::MAX as u64).contains(n))
            .map(|n| n as u32)
            .ok_or_else(error)
    };
    let boolean = |key: &str| value[key].as_bool().ok_or_else(error);
    Ok(Some(match (value["event"].as_str(), keys) {
        (Some("ready"), 2) if value["version"] == 1 => Event::Ready,
        (Some("offer"), 2) => Event::Offer(sdp(&value["sdp"]).ok_or_else(error)?.to_owned()),
        (Some("answer-applied"), 1) => Event::AnswerApplied,
        (Some("transport-ready"), 1) => Event::TransportReady,
        (Some("active"), 1) => Event::Active,
        (Some(kind @ ("track" | "track-removed")), 3) => {
            let track = Track {
                mid: mid(&value["mid"]).ok_or_else(error)?.into(),
                serial: serial()?,
            };
            if kind == "track" {
                Event::Track(track)
            } else {
                Event::Removed(track)
            }
        }
        (Some("relay"), 2) => {
            return Relay::parse(text(&value["text"], CONTROL_CAP).ok_or_else(error)?)
                .map(|evt| evt.map(Event::Relay))
                .map_err(|original| {
                    if phase == Phase::AnswerPending {
                        error()
                    } else {
                        original
                    }
                });
        }
        (Some("peer"), 3) => Event::Peer {
            track: serial()?,
            applied: boolean("applied")?,
        },
        (Some("microphone"), 3) => {
            let (on, ok) = (boolean("on")?, boolean("ok")?);
            if on && !ok {
                return Err(error());
            }
            Event::Microphone { on, ok }
        }
        (Some("microphone-lost"), 1) => Event::MicrophoneLost,
        (Some("speaking"), 3) if phase == Phase::Active => {
            let mut tracks = Vec::new();
            for id in value["tracks"].as_array().filter(|v| v.len() <= 15).ok_or_else(error)? {
                let serial = id.as_u64().filter(|n| (1..=i32::MAX as u64).contains(n)).ok_or_else(error)? as u32;
                if tracks.contains(&serial) { return Err(error()); }
                tracks.push(serial);
            }
            Event::Speaking { own: boolean("self")?, tracks }
        }
        (Some("output"), 3) => Event::Output {
            on: boolean("on")?,
            ok: boolean("applied")?,
        },
        (Some("playback-unavailable"), 1) => return Err(io::Error::other(PlaybackUnavailable)),
        (Some("failed"), 1) => {
            return Err(phase.fault(
                AnswerEventFailure::Legacy,
                "The Party audio process could not continue",
            ))
        }
        (Some("failed-answer"), 2) if phase == Phase::AnswerPending => {
            if !value["kind"].is_string() {
                return Err(error());
            }
            let frame: FailedAnswerFrame = serde_json::from_slice(frame).map_err(|_| error())?;
            let failure = match frame.kind {
                FailedAnswerKind::Shape => AnswerEventFailure::NativeShape,
                FailedAnswerKind::Route => AnswerEventFailure::NativeRoute,
                FailedAnswerKind::Description => AnswerEventFailure::NativeDescription,
            };
            return Err(phase.fault(failure, "The Party audio process could not use the answer"));
        }
        _ => return Err(error()),
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Boot,
    Ready,
    OfferPending,
    Offered,
    AnswerPending,
    Negotiating,
    Transport,
    Activating,
    Active,
}

impl Phase {
    fn fault(self, failure: AnswerEventFailure, original: &'static str) -> io::Error {
        if self == Self::AnswerPending {
            io::Error::new(io::ErrorKind::InvalidData, failure)
        } else {
            invalid(original)
        }
    }

    fn out_of_order(self) -> io::Error {
        self.fault(
            AnswerEventFailure::Order,
            "Party audio process returned an out-of-order reply",
        )
    }
}

fn read_event(
    pending: &mut Vec<u8>,
    phase: Phase,
    read: impl FnOnce(&mut [u8]) -> io::Result<usize>,
) -> io::Result<Option<Event>> {
    let mut buffer = [0; 8192];
    if !pending.contains(&b'\n') {
        match read(&mut buffer) {
            Ok(0) => {
                return Err(phase.fault(
                    if pending.is_empty() {
                        AnswerEventFailure::Eof
                    } else {
                        AnswerEventFailure::Partial
                    },
                    "Party audio process disconnected",
                ))
            }
            Ok(n) => pending.extend_from_slice(&buffer[..n]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(None)
            }
            Err(_) => {
                return Err(phase.fault(
                    AnswerEventFailure::Read,
                    "Party audio process could not be read",
                ))
            }
        }
    }
    let end = pending.iter().position(|b| *b == b'\n');
    if end.unwrap_or(pending.len()) >= FRAME_CAP {
        return Err(phase.fault(
            AnswerEventFailure::Frame,
            "Private Party audio reply is too large",
        ));
    }
    let Some(end) = end else {
        return Ok(None);
    };
    let event = decode(&pending[..end], phase);
    pending.drain(..=end);
    event
}

pub(crate) const TX_DIAGNOSTIC: &str = "NEXUS_PARTY_TX_DIAGNOSTIC";

const INPUT_RECORD: &str = ".nexus-party-input-v1.json";
fn valid_input(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.ends_with(".monitor")
        && !name.chars().any(char::is_control)
}

// Device names never go through the public snapshot, diagnostics, arguments
// or environment. None is system routing; invalid records must not mean None.
pub(crate) fn selected_input(profile: &Path) -> io::Result<Option<String>> {
    let uid = fs::metadata("/proc/self")?.uid();
    let dir = crate::core::profile_directory(profile, uid)?;
    read_selected(&dir, uid)
}
fn read_selected(dir: &File, uid: u32) -> io::Result<Option<String>> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = crate::core::beneath(dir).join(INPUT_RECORD);
    let file = match fs::OpenOptions::new().read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let m = file.metadata()?;
    if !m.is_file() || m.uid() != uid || m.nlink() != 1 || m.mode() & 0o077 != 0 || m.len() > 1024 {
        return Err(invalid("Unsafe Party input preference"));
    }
    let selected: Option<String> = serde_json::from_reader(file.take(1025))?;
    if selected.as_deref().is_some_and(|id| !valid_input(id)) { return Err(invalid("Invalid Party input")); }
    Ok(selected)
}

pub(crate) fn save_input(profile: &Path, id: Option<&str>) -> io::Result<()> {
    let dir = crate::core::profile_directory(profile, fs::metadata("/proc/self")?.uid())?;
    persist_input(&dir, id)
}
fn persist_input(dir: &File, id: Option<&str>) -> io::Result<()> {
    if id.is_some_and(|id| !valid_input(id)) { return Err(invalid("Invalid Party input")); }
    let mut temp = tempfile::NamedTempFile::new_in(crate::core::beneath(dir))?;
    temp.write_all(&serde_json::to_vec(&id)?)?;
    temp.as_file().sync_all()?;
    temp.persist(crate::core::beneath(dir).join(INPUT_RECORD)).map_err(|e| e.error)?;
    dir.sync_all()
}

pub(crate) fn list_inputs() -> io::Result<Vec<(String, String)>> {
    let file = embedded_file()?;
    let scratch = tempfile::Builder::new().prefix("nexus-party-input-").tempdir_in("/tmp")?;
    fs::set_permissions(scratch.path(), Permissions::from_mode(0o700))?;
    let (reader, writer) = UnixStream::pair()?;
    reader.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut child = command(&file, scratch.path())?.arg("--inputs").stdin(Stdio::null())
        .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer))).spawn()?;
    let mut raw = Vec::new();
    let read = reader.take(FRAME_CAP as u64).read_to_end(&mut raw);
    let _ = child.kill();
    child.wait()?;
    if read? >= FRAME_CAP { return Err(invalid("Party input list too large")); }
    let data: Value = serde_json::from_slice(&raw)?;
    let rows = data["rows"].as_array().filter(|rows| rows.len() <= 64 && data["event"] == "inputs")
        .ok_or_else(|| invalid("Invalid Party input list"))?;
    let mut choices = Vec::new();
    for row in rows {
        let Some(id) = row["id"].as_str().filter(|id| valid_input(id)) else { continue };
        let Some(label) = row["label"].as_str() else { continue };
        let label: String = label.chars().filter(|c| !c.is_control() && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).take(96).collect();
        if !label.trim().is_empty() { choices.push((id.to_owned(), label)); }
    }
    choices.sort();
    Ok(choices)
}
pub(crate) fn tx_diagnostic_enabled() -> bool {
    std::env::var_os(TX_DIAGNOSTIC).as_deref() == Some(std::ffi::OsStr::new("1"))
}

// Optional, single datagram after shutdown. Never touch the control channel,
// wait for diagnostics or accept arbitrary strings from the helper.
struct TxReport {
    socket: Option<std::os::unix::net::UnixDatagram>,
    journal: crate::core_diagnostics::Journal,
}
impl TxReport {
    fn attach(path: &Path, command: &mut Command, journal: crate::core_diagnostics::Journal) -> Self {
        let socket = fs::set_permissions(path, Permissions::from_mode(0o700))
            .and_then(|_| std::os::unix::net::UnixDatagram::bind(path.join("tx.sock")))
            .and_then(|socket| { socket.set_nonblocking(true)?; Ok(socket) }).ok();
        if socket.is_some() { command.arg("--tx-summary"); }
        Self { socket, journal }
    }
}
impl Drop for TxReport {
    fn drop(&mut self) {
        let mut data = [0; 24]; // Reject oversized messages, including truncated ones.
        let result = self.socket.as_ref().and_then(|s| s.recv(&mut data).ok());
        self.journal.party_tx((result == Some(23)).then(|| data[..23].try_into().unwrap()));
    }
}

use std::{net::Shutdown, os::unix::net::UnixStream, sync::{Arc, OnceLock, Weak}};

// Reverse side of the private command stream. No descriptor number is stored
// or passed across threads. SHUT_RD cannot close the forward command channel.
#[derive(Clone, Default)]
pub(crate) struct Admission(Arc<OnceLock<Weak<UnixStream>>>);
impl Admission {
    pub(crate) fn revoke(&self) {
        if let Some(input) = self.0.get().and_then(Weak::upgrade) {
            let _ = input.shutdown(Shutdown::Read);
        }
    }
}

pub(crate) struct Media {
    input: Arc<UnixStream>,
    child: Child,
    _tx: Option<TxReport>,
    _scratch: TempDir,
    pending: Vec<u8>,
    phase: Phase,
    relay_connected: bool,
    pending_gates: usize,
}
impl Media {
    pub(crate) fn spawn(journal: crate::core_diagnostics::Journal, admission: &Admission) -> io::Result<Self> {
        let file = embedded_file()?;
        let scratch = tempfile::Builder::new()
            .prefix("nexus-party-media-")
            .tempdir_in("/tmp")?;
        let mut cmd = command(&file, scratch.path())?;
        let (input, remote) = UnixStream::pair()?;
        input.set_nonblocking(true)?;
        let input = Arc::new(input);
        admission.0.set(Arc::downgrade(&input)).map_err(|_| invalid("Duplicate Party media owner"))?;
        cmd.stdin(Stdio::from(std::os::fd::OwnedFd::from(remote)));
        let tx = tx_diagnostic_enabled().then(|| TxReport::attach(scratch.path(), &mut cmd, journal));
        let child = cmd
            .spawn()
            .map_err(|_| invalid("Native Party audio could not start"))?;
        let mut owner = Self {
            input,
            child,
            _tx: tx,
            _scratch: scratch,
            pending: Vec::new(),
            phase: Phase::Boot,
            relay_connected: false,
            pending_gates: 0,
        };
        let output = owner
            .child
            .stdout
            .as_ref()
            .ok_or_else(|| invalid("Missing private Party audio output"))?;
        fcntl(output.as_raw_fd(), FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            if Instant::now() >= end {
                return Err(invalid("Native Party audio did not become ready"));
            }
            if matches!(owner.poll()?, Some(Event::Ready)) {
                return Ok(owner);
            }
            thread::sleep(IO_TICK);
        }
    }

    fn send(&mut self, message: Value) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&message)
            .map_err(|_| invalid("Could not encode private Party audio input"))?;
        if bytes.len() + 1 >= FRAME_CAP {
            return Err(invalid("Private Party audio input is too large"));
        }
        bytes.push(b'\n');
        let mut stdin = self.input.as_ref();
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut sent = 0;
        while sent < bytes.len() {
            if Instant::now() >= deadline {
                return Err(invalid("Party audio process did not accept input"));
            }
            match stdin.write(&bytes[sent..]) {
                Ok(n) if n > 0 => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(IO_TICK),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                _ => return Err(invalid("Party audio process is closed")),
            }
        }
        Ok(())
    }

    fn event(&mut self) -> io::Result<Option<Event>> {
        let phase = self.phase;
        let stdout = &mut self.child.stdout;
        if stdout.is_none() && !self.pending.contains(&b'\n') {
            return Err(phase.fault(AnswerEventFailure::Read, "Party audio process is closed"));
        }
        read_event(&mut self.pending, phase, |buffer| match stdout {
            Some(stdout) => stdout.read(buffer),
            None => Err(invalid("Party audio process is closed")),
        })
    }

    pub(crate) fn poll(&mut self) -> io::Result<Option<Event>> {
        let Some(mut event) = self.event()? else {
            return Ok(None);
        };
        self.phase = match (&event, self.phase) {
            (Event::Ready, Phase::Boot) => Phase::Ready,
            (Event::Offer(_), Phase::OfferPending) => Phase::Offered,
            (Event::AnswerApplied, Phase::AnswerPending) => Phase::Negotiating,
            (Event::TransportReady, Phase::Negotiating) => Phase::Transport,
            (Event::Active, Phase::Activating) if self.relay_connected => Phase::Active,
            (Event::MicrophoneLost | Event::Speaking { .. }, Phase::Active) => Phase::Active,
            (
                Event::Track(_) | Event::Removed(_) | Event::Relay(_),
                phase @ (Phase::Negotiating | Phase::Transport | Phase::Activating | Phase::Active),
            ) => phase,
            (
                Event::Peer { .. } | Event::Microphone { .. } | Event::Output { .. },
                phase @ (Phase::Transport | Phase::Activating | Phase::Active),
            ) => phase,
            _ => return Err(self.phase.out_of_order()),
        };
        // Peer commands and activity share an ordered reply stream. Never
        // attribute buffered samples across a closed or reassigned MID.
        match &mut event {
            Event::Peer { .. } => self.pending_gates = self.pending_gates.saturating_sub(1),
            Event::Speaking { tracks, .. } if self.pending_gates != 0 => tracks.clear(),
            _ => {}
        }
        if let Event::Relay(Relay::Connected(on)) = &event {
            self.relay_connected = *on;
        }
        if let Event::Relay(Relay::Disconnect) = &event {
            self.relay_connected = false;
        }
        Ok(Some(event))
    }

    pub(crate) fn start(&mut self) -> io::Result<()> {
        self.advance(
            Phase::Ready,
            Phase::OfferPending,
            json!({"command":"start"}),
        )
    }
    pub(crate) fn use_answer(&mut self, answer: Answer) -> io::Result<()> {
        self.advance(
            Phase::Offered,
            Phase::AnswerPending,
            json!({"command":"answer","sdp":answer.sdp,"candidates":answer.candidates}),
        )
    }
    /// Called only after the coordinator verifies its own Party allocation.
    pub(crate) fn activate(&mut self) -> io::Result<()> {
        if !self.relay_connected {
            return Err(invalid("Xbox has not confirmed the voice relay"));
        }
        self.advance(
            Phase::Transport,
            Phase::Activating,
            json!({"command":"activate"}),
        )
    }
    fn advance(&mut self, expected: Phase, next: Phase, command: Value) -> io::Result<()> {
        if self.phase != expected {
            return Err(invalid(
                "Party audio command is not available in this phase",
            ));
        }
        self.send(command)?;
        self.phase = next;
        Ok(())
    }
    pub(crate) fn peer(&mut self, track: &Track, enabled: bool) -> io::Result<()> {
        if self.phase != Phase::Active || (enabled && !self.relay_connected) {
            return Err(invalid("Party audio is not active"));
        }
        self.send(json!({"command":"peer","mid":track.mid,"track":track.serial,"enabled":enabled}))?;
        self.pending_gates += 1;
        Ok(())
    }
    pub(crate) fn microphone(&mut self, on: bool, initial: bool, input: Option<String>) -> io::Result<()> {
        if self.phase != Phase::Active || (on && !self.relay_connected) {
            return Err(invalid("Party microphone is not available"));
        }
        let mut command = if initial { json!({"command":"initial-microphone"}) }
            else { json!({"command":"microphone","on":on}) };
        if let Some(id) = input { command["device"] = Value::String(id); }
        self.send(command)
    }
    /// Local playback gate only. It is never sent to the relay or Xbox.
    pub(crate) fn output(&mut self, on: bool) -> io::Result<()> {
        if self.phase != Phase::Active {
            return Err(invalid("Party audio is not active"));
        }
        self.send(json!({"command":"output","on":on}))
    }
    pub(crate) fn send_policy(&mut self, xuid: &str, allowed: bool, muted: bool) -> io::Result<()> {
        if !core_social::xuid(xuid)
            || !matches!(
                self.phase,
                Phase::Transport | Phase::Activating | Phase::Active
            )
        {
            return Err(invalid("Party voice policy cannot be sent"));
        }
        for (ty, content) in [
            (
                "BlockState",
                json!({"messageVersion":1,"blocked":!allowed,"xuid":xuid}),
            ),
            (
                "MuteState",
                json!({"messageVersion":1,"muted":!allowed||muted,"xuid":xuid}),
            ),
        ] {
            let text = json!({"type":ty,"channelVersion":1,"contentMessage":content.to_string()})
                .to_string();
            self.send(json!({"command":"control","text":text}))?;
        }
        Ok(())
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        // EOF closes media immediately. A stuck native library cannot leave an
        // independent audio child alive after the parent retires the session.
        let _ = self.input.shutdown(Shutdown::Both);
        let end = Instant::now() + Duration::from_millis(250);
        while Instant::now() < end {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => thread::sleep(IO_TICK),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn party_input_preference_is_private_stable_and_never_falls_back_on_corruption() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = File::open(scratch.path()).unwrap();
        let uid = dir.metadata().unwrap().uid();
        assert_eq!(read_selected(&dir, uid).unwrap(), None);
        persist_input(&dir, Some("virtual_mic")).unwrap();
        assert!(persist_input(&dir, Some("speaker.monitor")).is_err());
        let reopened = File::open(scratch.path()).unwrap();
        assert_eq!(read_selected(&reopened, uid).unwrap().as_deref(), Some("virtual_mic"));
        fs::write(scratch.path().join(INPUT_RECORD), b"bad").unwrap();
        assert!(read_selected(&dir, uid).is_err());
        persist_input(&dir, None).unwrap();
        assert_eq!(read_selected(&dir, uid).unwrap(), None);
    }

    #[test]
    fn party_initial_mic_shutdown_cannot_affect_next_owner() {
        let admission = Admission::default();
        let (old, mut remote) = UnixStream::pair().unwrap();
        let old = Arc::new(old);
        admission.0.set(Arc::downgrade(&old)).unwrap();
        remote.write_all(b"!").unwrap();
        admission.revoke();
        assert!(remote.write_all(b"!").is_err());
        old.as_ref().write_all(b"x").unwrap();
        let mut byte = [0];
        remote.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"x");
        drop(old);
        let (_next, mut next_remote) = UnixStream::pair().unwrap();
        admission.revoke();
        next_remote.write_all(b"!").unwrap();
    }

    #[test]
    fn party_tx_summary_is_bounded_and_distinguishes_missing_from_silence() {
        let frame = |state, direction, stats, packets, active, observed, sent, bytes| {
            let mut data = [0u8; 23];
            data[0] = state;
            data[5] = direction;
            data[6] = stats;
            for (at, count) in [(1, packets), (7, active), (11, observed), (15, sent), (19, bytes)] {
                data[at..at + 4].copy_from_slice(&u32::to_le_bytes(count));
            }
            data
        };
        for (frame, expected) in [
            (&[][..], "unavailable"), (&[0;23], "mic-off direction=unknown"),
            (&frame(0,1,0,0,0,0,0,0), "mic-off direction=inactive"),
            (&frame(1,3,0,0,0,0,0,0), "input=unobserved post-valve-rtp=0 direction=sendonly encoder-active=0/0 outbound-rtp=unknown rr=unknown"),
            (&frame(2,3,1,16,0,32,8,24), "input=below-threshold post-valve-rtp=16 direction=sendonly encoder-active=0/32 outbound-rtp=8 outbound-bytes=24 rr=unknown"),
            (&frame(3,4,2,256,7,10,200,50000), "input=signal post-valve-rtp=256 direction=sendrecv encoder-active=7/10 outbound-rtp=200 outbound-bytes=50000 rr=advanced"),
            (&frame(0,3,0,1,0,0,0,0), "unavailable"), (&frame(4,3,0,0,0,0,0,0), "unavailable"),
            (&frame(1,5,0,0,0,0,0,0), "unavailable"), (&frame(1,3,3,0,0,0,0,0), "unavailable"),
            (&frame(2,3,1,1,3,2,0,0), "unavailable"), (&frame(1,3,2,0,0,0,0,0), "unavailable"),
            (&[0;24], "unavailable"), (&[0;5], "unavailable"),
            (b"untrusted", "unavailable"), (&[3,0], "unavailable"),
        ] {
            let scratch = tempfile::tempdir().unwrap();
            let journal = crate::core_diagnostics::Journal::default();
            let mut cmd = Command::new("inert");
            let report = TxReport::attach(scratch.path(), &mut cmd, journal.clone());
            assert!(report.socket.is_some());
            if !frame.is_empty() {
                std::os::unix::net::UnixDatagram::unbound().unwrap()
                    .send_to(frame, scratch.path().join("tx.sock")).unwrap();
            }
            drop(report);
            let value = journal.read();
            let content = value["content"].as_str().unwrap();
            assert!(content.ends_with(&format!("party-tx: {expected}")));
            assert!(!content.contains("untrusted"));
        }
    }

    #[test]
    fn party_media_answer_pending_failure_is_strict_typed_and_bounded() {
        use AnswerEventFailure::*;
        let decode_kind = |bytes, phase| answer_event_failure(&decode(bytes, phase).err().unwrap());
        for (frame, expected) in [
            (
                &br#"{"event":"failed-answer","kind":"shape"}"#[..],
                NativeShape,
            ),
            (
                &br#"{"event":"failed-answer","kind":"route"}"#[..],
                NativeRoute,
            ),
            (
                &br#"{"event":"failed-answer","kind":"description"}"#[..],
                NativeDescription,
            ),
            (&br#"{"event":"failed"}"#[..], Legacy),
            (
                &br#"{"event":"failed-answer","kind":"unknown"}"#[..],
                Decode,
            ),
            (
                &br#"{"event":"failed-answer","kind":"route","detail":"fixture private detail"}"#[..],
                Decode,
            ),
            (
                &br#"{"event":"failed-answer","kind":"route","kind":"shape"}"#[..],
                Decode,
            ),
            (&br#"{"event":"failed-answer"}"#[..], Decode),
            (&br#"{"event":"failed-answer","kind":false}"#[..], Decode),
            (
                &br#"{"event":"failed-answer","kind":{"route":null}}"#[..],
                Decode,
            ),
            (&br#"{"event":"failed-answer","kind":"route""#[..], Decode),
        ] {
            assert_eq!(decode_kind(frame, Phase::AnswerPending), Some(expected));
            assert_eq!(decode_kind(frame, Phase::Negotiating), None);
        }
        let classify = |bytes: &mut Vec<u8>, phase, reading| {
            answer_event_failure(&read_event(bytes, phase, |_| reading).err().unwrap())
        };
        assert_eq!(
            classify(&mut vec![], Phase::AnswerPending, Ok(0)),
            Some(Eof)
        );
        assert_eq!(
            classify(&mut b"{".to_vec(), Phase::AnswerPending, Ok(0)),
            Some(Partial)
        );
        assert_eq!(
            classify(
                &mut vec![],
                Phase::AnswerPending,
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            ),
            Some(Read)
        );
        assert_eq!(
            classify(
                &mut [vec![b' '; FRAME_CAP], b"\n".to_vec()].concat(),
                Phase::AnswerPending,
                Ok(0)
            ),
            Some(Frame)
        );
        assert_eq!(
            classify(&mut b"{".to_vec(), Phase::Negotiating, Ok(0)),
            None
        );
        assert_eq!(
            answer_event_failure(&Phase::AnswerPending.out_of_order()),
            Some(Order)
        );
        assert_eq!(
            answer_event_failure(&Phase::Negotiating.out_of_order()),
            None
        );

        let mut frames =
            b"{\"event\":\"answer-applied\"}\n{\"event\":\"failed-answer\",\"kind\":\"shape\"}\n"
                .to_vec();
        assert!(matches!(
            read_event(&mut frames, Phase::AnswerPending, |_| panic!(
                "already framed"
            ))
            .unwrap(),
            Some(Event::AnswerApplied)
        ));
        let later = read_event(&mut frames, Phase::Negotiating, |_| {
            panic!("already framed")
        })
        .err()
        .unwrap();
        assert_eq!(answer_event_failure(&later), None);
        let output = decode(br#"{"event":"playback-unavailable"}"#, Phase::AnswerPending)
            .err()
            .unwrap();
        assert!(output_unavailable(&output));
        assert_eq!(answer_event_failure(&output), None);
    }

    #[test]
    fn party_media_output_failure_reports_only_the_fixed_device_hint() {
        let error = decode(br#"{"event":"playback-unavailable"}"#, Phase::Active)
            .err()
            .unwrap();
        assert!(output_unavailable(&error));
        assert_eq!(error.to_string(), OUTPUT_UNAVAILABLE);
        for frame in [
            br#"{"event":"playback-unavailable","device":"private"}"#.as_slice(),
            br#"{"event":"failed"}"#,
        ] {
            let error = decode(frame, Phase::Active).err().unwrap();
            assert!(!output_unavailable(&error));
            assert!(!error.to_string().contains("system output device"));
        }
        let language = crate::i18n::resolve(Some("cs-CZ"), &[]);
        assert!(crate::i18n::message(&language, OUTPUT_UNAVAILABLE).contains("výstupní zařízení"));
    }

    #[test]
    fn party_activity_is_bounded_and_only_valid_on_active_transport() {
        let frame = br#"{"event":"speaking","self":true,"tracks":[5,8]}"#;
        assert!(decode(frame, Phase::Transport).is_err());
        assert!(matches!(decode(frame, Phase::Active).unwrap(), Some(Event::Speaking { own:true, tracks }) if tracks == [5,8]));
        for ids in [vec![0], vec![1,1], (1..=16).collect()] {
            let frame = json!({"event":"speaking","self":false,"tracks":ids}).to_string();
            assert!(decode(frame.as_bytes(), Phase::Active).is_err());
        }
    }

    #[test]
    fn party_media_microphone_loss_is_a_fixed_local_event_not_a_control_reply() {
        assert!(matches!(
            decode(br#"{"event":"microphone-lost"}"#, Phase::Active).unwrap(),
            Some(Event::MicrophoneLost)
        ));
        for frame in [
            br#"{"event":"microphone-lost","on":true}"#.as_slice(),
            br#"{"event":"microphone-lost","device":"private"}"#,
        ] {
            assert!(decode(frame, Phase::Active).is_err());
        }
    }

    #[test]
    fn party_media_output_is_a_local_gate_not_a_microphone_or_peer_control() {
        assert!(matches!(
            decode(
                br#"{"event":"output","on":false,"applied":true}"#,
                Phase::Active
            )
            .unwrap(),
            Some(Event::Output { on: false, ok: true })
        ));
        for frame in [
            br#"{"event":"output","on":true}"#.as_slice(),
            br#"{"event":"output","on":"true","applied":true}"#,
            br#"{"event":"output","on":true,"applied":1}"#,
        ] {
            assert!(decode(frame, Phase::Active).is_err());
        }
    }

    #[test]
    fn party_media_rejects_wrong_wire_versions_track_tokens_and_relay_shapes() {
        for command in [
            json!({"event":"ready","version":2}),
            json!({"event":"track","track":0,"mid":"0"}),
            json!({"event":"track","track":1,"mid":"../0"}),
            json!({"event":"ready","version":1,"unexpected":true}),
            json!({"event":"microphone","on":true,"ok":false}),
            json!({"event":"output","on":true}),
        ] {
            assert!(decode(command.to_string().as_bytes(), Phase::Active).is_err());
        }
        let frame = |ty, content: Value| {
            json!({"channelVersion":1,"type":ty,"contentMessage":content.to_string()}).to_string()
        };
        assert_eq!(
            Relay::parse(&frame(
                "PeerAdded",
                json!({"xuid":"42","transportSinkId":"audio-1"})
            ))
            .unwrap(),
            Some(Relay::PeerAdded {
                xuid: "42".into(),
                mid: "audio-1".into()
            })
        );
        assert!(Relay::parse(&frame(
            "PeerAdded",
            json!({"xuid":"042","transportSinkId":"audio-1"})
        ))
        .is_err());
        assert!(Relay::parse(&frame(
            "PeerAdded",
            json!({"xuid":"42","transportSinkId":"a\u{0000}b"})
        ))
        .is_err());
        assert!(Relay::parse(&frame("Unimplemented", json!({})))
            .unwrap()
            .is_none());
    }

    #[test]
    fn party_media_parses_only_the_expected_relay_answer_and_projects_candidates() {
        let mut value = json!({"status":"success","sdpType":"answer","sdp":"v=0\r\ns=-\r\n","iceCandidates":[
            {"candidate":"a=candidate:1 1 UDP 1 192.0.2.5 1234 typ host","sdpMid":"0","unexpected":"not projected"},
            {"candidate":"a=end-of-candidates"} ]});
        let answer = Answer::from_relay(&value.to_string()).unwrap();
        assert_eq!(answer.sdp, "v=0\r\ns=-\r\n");
        assert_eq!(
            answer.candidates[0]["candidate"],
            "candidate:1 1 UDP 1 192.0.2.5 1234 typ host"
        );
        assert!(answer.candidates[0].get("unexpected").is_none());
        for bad in [json!("00"), json!(17), json!(-1)] {
            value["iceCandidates"][0]["sdpMLineIndex"] = bad;
            assert!(Answer::from_relay(&value.to_string()).is_err());
        }
        value["iceCandidates"][0]["sdpMLineIndex"] = json!(0);
        value["iceCandidates"][0]["candidate"] = "candidate:1\nextra".into();
        assert!(Answer::from_relay(&value.to_string()).is_err());
    }

    #[test]
    fn party_media_strips_only_ice_trailing_spaces_after_validation() {
        let parse = |candidate: &str| {
            Answer::from_relay(
                &json!({"status":"success","sdpType":"answer","sdp":"v=0\r\n",
                "iceCandidates":[{"candidate":candidate,"sdpMid":"0","sdpMLineIndex":"0"},
                                 {"candidate":"a=end-of-candidates"}]})
                .to_string(),
            )
        };
        let base = "candidate:1 1 UDP 1 192.0.2.5 1234 typ host";
        let clean = parse(base).unwrap().candidates;
        for padded in [format!("{base} "), format!("a={base}  ")] {
            assert_eq!(parse(&padded).unwrap().candidates, clean);
        }
        let extra = format!("{base} generation 0");
        assert_eq!(
            parse(&format!("{extra} ")).unwrap().candidates[0]["candidate"],
            extra
        );
        for bad in ["\r", "\n", "\t", "\0", "\u{a0}"] {
            assert!(parse(&format!("{base}{bad} ")).is_err());
        }
        assert!(parse(&format!("{base}{}", " ".repeat(4096))).is_err());
        assert!(parse(&format!(" {base}")).is_err());
        assert!(parse(" ").is_err());
    }

    #[test]
    fn party_media_normalizes_only_canonical_string_indices_with_explicit_mid() {
        let parse = |rows| {
            Answer::from_relay(
                &json!({"status":"success","sdpType":"answer",
            "sdp":"v=0\r\n", "iceCandidates":rows})
                .to_string(),
            )
        };
        let candidate = "candidate:synthetic";
        for n in [0, 9, 10, 16] {
            let rows = json!([
                {"candidate":"", "sdpMLineIndex":"ignored-on-end"},
                {"candidate":candidate,"sdpMid":"fixture","sdpMLineIndex":n.to_string(),"normalizedMLineIndex":false},
                {"candidate":candidate,"sdpMLineIndex":n,"normalizedMLineIndex":true},
                {"candidate":candidate,"sdpMid":"fixture","normalizedMLineIndex":true}
            ]);
            let answer = parse(rows).unwrap();
            assert_eq!(
                answer.candidates,
                vec![
                    json!({"candidate":"a=end-of-candidates"}),
                    json!({"candidate":candidate,"sdpMid":"fixture","sdpMLineIndex":n,"normalizedMLineIndex":true}),
                    json!({"candidate":candidate,"sdpMid":null,"sdpMLineIndex":n}),
                    json!({"candidate":candidate,"sdpMid":"fixture","sdpMLineIndex":null}),
                ]
            );
        }
        let code = Some(RelayAnswerRejection::CandidateRoute);
        for index in [
            json!("00"),
            json!("01"),
            json!("17"),
            json!("+1"),
            json!("-1"),
            json!(" 1"),
            json!("1 "),
            json!("\u{0661}"),
            json!("1.0"),
            json!("1e0"),
            json!(""),
            json!(true),
            json!({}),
            json!([0]),
            json!(1.0),
        ] {
            assert_eq!(
                parse(json!([{"candidate":candidate,"sdpMid":"fixture","sdpMLineIndex":index}]))
                    .err(),
                code
            );
        }
        for row in [
            json!({"candidate":candidate,"sdpMLineIndex":"0"}),
            json!({"candidate":candidate,"sdpMLineIndex":"0","sdpMid":null}),
            json!({"candidate":candidate,"sdpMLineIndex":"0","sdpMid":"bad mid"}),
        ] {
            assert_eq!(parse(json!([row])).err(), code);
        }
    }

    #[test]
    fn party_media_classifies_relay_rejections_without_changing_the_valid_projection() {
        use RelayAnswerRejection::*;
        let valid = json!({"status":"success","sdpType":"answer","sdp":"v=0\r\n",
            "iceCandidates":[{"candidate":"candidate:fixture","sdpMid":"fixture"}]});
        let parse = |value: &Value| Answer::from_relay(&value.to_string());
        assert!(parse(&valid).is_ok());
        assert_eq!(
            Answer::from_relay(&"X".repeat(128 * 1024 + 1)).err(),
            Some(Size)
        );
        assert_eq!(
            Answer::from_relay("not JSON LOCAL-FIXTURE").err(),
            Some(Json)
        );
        for (field, invalid, expected) in [
            ("sdpType", json!("unexpected"), Type),
            ("status", json!("unexpected"), Status),
            ("sdp", json!(" "), Description),
            ("iceCandidates", Value::Null, CandidateList),
            (
                "iceCandidates",
                json!(vec![Value::Null; 129]),
                CandidateList,
            ),
            (
                "iceCandidates",
                json!([{"candidate":"bad-prefix","sdpMid":"fixture"}]),
                Candidate,
            ),
            (
                "iceCandidates",
                json!([{"candidate":"candidate:fixture\n"}]),
                Candidate,
            ),
            (
                "iceCandidates",
                json!([{"candidate":"candidate:fixture"}]),
                CandidateRoute,
            ),
            (
                "iceCandidates",
                json!([{"candidate":"candidate:fixture","sdpMid":" "}]),
                CandidateRoute,
            ),
            (
                "iceCandidates",
                json!([{"candidate":"candidate:fixture","sdpMLineIndex":17}]),
                CandidateRoute,
            ),
        ] {
            let mut value = valid.clone();
            value[field] = invalid;
            assert_eq!(parse(&value).err(), Some(expected));
        }
        let mut end_only = valid;
        end_only["iceCandidates"] = json!([{"candidate":""},{"candidate":"a=end-of-candidates"}]);
        assert_eq!(
            parse(&end_only).unwrap().candidates,
            vec![json!({"candidate":"a=end-of-candidates"}); 2]
        );
    }

    #[cfg(nexus_party_media)]
    #[test]
    fn party_media_executes_the_immutable_embedded_worker_and_reaps_it() {
        let sealed = embedded_file().unwrap();
        let seals = fcntl(sealed.as_raw_fd(), FcntlArg::F_GET_SEALS).unwrap();
        assert_eq!(
            seals & SealFlag::F_SEAL_WRITE.bits(),
            SealFlag::F_SEAL_WRITE.bits()
        );
        let mut worker = Media::spawn(Default::default(), &Admission::default()).unwrap();
        let proc = format!("/proc/{}", worker.child.id());
        assert!(fs::read_link(format!("{proc}/exe"))
            .unwrap()
            .to_str()
            .unwrap()
            .contains("memfd:nexus-party-media"));
        let environment = fs::read(format!("{proc}/environ")).unwrap();
        let mut names: Vec<_> = environment
            .split(|c| *c == 0)
            .filter(|s| !s.is_empty())
            .map(|s| s.split(|c| *c == b'=').next().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                b"GST_REGISTRY".as_slice(),
                b"HOME",
                b"PULSE_BINARY",
                b"PULSE_SERVER",
                b"XDG_CACHE_HOME",
                b"XDG_CONFIG_HOME"
            ]
        );
        assert!(worker.microphone(true, false, None).is_err());
        assert!(worker.activate().is_err());
        worker.start().unwrap();
        assert!(worker.start().is_err());
        let end = Instant::now() + Duration::from_secs(5);
        let offer = loop {
            assert!(Instant::now() < end, "media worker did not return an offer");
            match worker.poll().unwrap() {
                Some(Event::Offer(sdp)) => break sdp,
                Some(_) => panic!("unexpected offer event"),
                None => thread::sleep(IO_TICK),
            }
        };
        assert_eq!(offer.matches("a=recvonly\r\n").count(), 15);
        assert_eq!(offer.matches("a=sendonly\r\n").count(), 1);
        assert!(offer.contains("m=application"));
        assert!(worker.microphone(true, true, None).is_err());
        let scratch = worker._scratch.path().to_owned();
        drop(worker);
        assert!(!Path::new(&proc).exists());
        assert!(!scratch.exists());
    }
}
