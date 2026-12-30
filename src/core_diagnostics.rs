//! Session-only metadata and reviewed, redacted reports. Never uploads anything.
//! No credentials, saves, prefixes, environment dumps or arbitrary path reads.
use crate::core::{beneath, descend, directory, invalid, profile_directory};
use chrono::{SecondsFormat, Utc};
use regex::Regex;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path},
    sync::{Arc, Mutex, OnceLock},
    thread::JoinHandle,
    time::{Duration, Instant},
};
#[path="core_retained_log.rs"]pub(crate)mod retained;
#[path="core_failure.rs"]pub(crate) mod failure;
pub(crate) const METHODS: &[&str] = &[
    "read-backend-diagnostic-log",
    "read-diagnostic-log", "copy-diagnostic-log", "reveal-diagnostic-log",
    "create-diagnostic-report",
    "save-diagnostic-report",
];
pub(crate) const REPORT_LIMIT: usize = 4 * 1024 * 1024;
pub(crate) fn valid_report_content(text:&str)->bool{!text.trim().is_empty()&&text.len()<=REPORT_LIMIT&&!text.contains('\0')}
const LOG_LIMIT: u64 = 1024 * 1024;
const ROUTINE_READS: &[&str] = &[
    "get-snapshot", "backend-refresh", "account-refresh",
    crate::domain::wire::CREDENTIAL_PROVIDER_STATUS, "runtime-families",
    "home-game-runtime", "game-runtime-readiness", "game-launch-options", crate::core_catalog::ARTWORK,
];
const LOGIN_FAILURES: &[&str] = &[
    "browser-open", "browser-protocol", "backend-protocol",
    "backend-exit:zero", "backend-exit:nonzero", "backend-exit:signal", "backend-exit:unknown",
    "cleanup", "browser-prepare", "backend-start", "timeout", "cancelled",
    "account-verify", "library-verify",
];
struct Pending { method: String, op: u64, failure: Option<String> }
#[derive(Default)]
struct Records {
    next: u64,
    pending: HashMap<String, Pending>,
    rows: VecDeque<String>,
    routine_ok: HashMap<&'static str, u64>,
    truncated: bool,
}
impl Records {
    fn push(&mut self, op: u64, event: String) {
        self.push_row(format!("{} UTC op={op} {event}", Utc::now().format("%H:%M:%S")));
    }
    fn push_row(&mut self, row: String) {
        if self.rows.len() >= 36 {
            self.rows.pop_front();
            self.truncated = true;
        }
        self.rows.push_back(row);
    }
}
#[derive(Clone, Default)]
pub(crate) struct Journal(Arc<Mutex<Records>>);
impl Journal {
    pub fn begin(&self, id: &str, method: &str, allowed: &[&str]) {
        if !allowed.contains(&method) || method.len() > 80 {
            return;
        }
        if let Ok(mut records) = self.0.lock() {
            // Never drop all in-flight operations on overload. A duplicate id
            // is ambiguous: discard its association instead of reassigning it.
            if records.pending.remove(id).is_some() || records.pending.len() >= 128 {
                records.truncated = true;
                return;
            }
            records.next = records.next.saturating_add(1);
            let op = records.next;
            records.pending.insert(id.into(), Pending { method: method.into(), op, failure: None });
        }
    }
    pub fn note_login_failure(&self, id: &str, outcome: &'static str, last: crate::core_auth_protocol::LastFrame) {
        if !LOGIN_FAILURES.contains(&outcome) { return; }
        if let Ok(mut records) = self.0.lock() {
            if let Some(pending) = records.pending.get_mut(id) {
                if pending.method == "login" {
                    pending.failure.get_or_insert_with(|| format!("[{outcome}] last={}", last.label()));
                }
            }
        }
    }
    pub fn operation(&self, id: &str) -> Option<u64> {
        self.0.lock().ok()?.pending.get(id).map(|p| p.op)
    }
    // Completing a batch RPC is not equivalent to applying every component.
    // Retries include previous rows, so label these as plan state, not attempts.
    pub fn component_state(&self, id: &str, plan: &Value) {
        let Some(items) = plan["items"].as_array() else { return };
        let Ok(mut records) = self.0.lock() else { return };
        let Some(op) = records.pending.get(id).map(|p| p.op) else { return };
        for item in items.iter().take(4) {
            let component = match item["id"].as_str() {
                Some("launcher") => "launcher", Some("backend") => "backend",
                Some("runtime-nexus") => "runtime-standard", Some("runtime-nexus-cachyos") => "runtime-cachyos",
                _ => continue,
            };
            let state = match (item["outcome"].as_str(), item["committed"].as_bool()) {
                (Some("failed-before-commit"), Some(false)) => "failed-before-commit",
                (Some("committed-needs-attention"), Some(true)) => "committed-needs-attention",
                (Some("stale"), Some(false)) => "stale",
                _ => continue,
            };
            records.push(op, format!("component.plan {component}: {state}"));
        }
    }
    pub fn note_error(&self, id: &str, error: &io::Error) {
        if let Some(context) = failure::Context::from_error(error) {
            if let Ok(mut records) = self.0.lock() {
                if let Some(pending) = records.pending.get_mut(id) {
                    pending.failure.get_or_insert_with(|| context.detail());
                }
            }
        }
    }
    pub fn runner_exit(&self, op: Option<u64>, exit: std::process::ExitStatus) {
        use crate::core_signer::ExitOutcome;
        if let (Some(op), Ok(mut records)) = (op, self.0.lock()) {
            let outcome = match ExitOutcome::of(&exit) {
                ExitOutcome::Zero => "zero", ExitOutcome::NonZero => "nonzero",
                ExitOutcome::Signal => "signal", ExitOutcome::Unknown => "unknown",
            };
            records.push(op, format!("runner.exit: {outcome}"));
        }
    }
    pub fn observe(&self, value: &Value) {
        if value["kind"] != "response" {
            return;
        }
        let Some(id) = value["id"].as_str() else {
            return;
        };
        if let Ok(mut records) = self.0.lock() {
            let Some(pending) = records.pending.remove(id) else {
                return;
            };
            let method = pending.method;
            // Never records ids, args, response data, error messages or provider
            // codes. Only an allowlisted local method and its actual outcome.
            if value["ok"] == true {
                if let Some(&read) = ROUTINE_READS.iter().find(|&&read| read == method) {
                    let count = records.routine_ok.entry(read).or_default();
                    *count = count.saturating_add(1);
                    return;
                }
            }
            let row = if value["ok"] == true {
                format!("{method}: ok")
            } else if let Some(detail) = pending.failure {
                format!("{method}: failed {detail}")
            } else {
                format!("{method}: failed")
            };
            records.push(pending.op, row);
        }
    }
    // Same bounded, in-memory diagnostics as the allowlisted request outcomes.
    // This entry point cannot accept SDK output, identifiers or error text.
    pub(crate) fn party_allocation_failure(&self, category: crate::core_party_service::AllocationFailure) {
        if let Ok(mut records) = self.0.lock() {
            records.push_row(format!("{} party-allocation: {}", Utc::now().format("%H:%M:%S"), category.code()));
        }
    }
    pub(crate) fn party_relay_answer_rejection(&self, category: crate::core_party_media::RelayAnswerRejection) {
        if let Ok(mut records) = self.0.lock() {
            records.push_row(format!("{} party-relay-answer: {}", Utc::now().format("%H:%M:%S"), category.code()));
        }
    }
    pub(crate) fn party_voice_setup_failure(&self, category: crate::core_party_session::SetupDiagnostic) {
        let (stage, family, confirmed) = category.codes();
        if let Ok(mut records) = self.0.lock() {
            records.push_row(format!("{} party-voice-setup: {stage} {family} {confirmed}", Utc::now().format("%H:%M:%S")));
        }
    }
    pub(crate) fn party_tx(&self, summary: Option<[u8; 23]>) {
        let status = summary.and_then(|data| {
            let count = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
            let (packets, active, observed, sent, bytes) = (count(1), count(7), count(11), count(15), count(19));
            let direction = ["unknown", "inactive", "recvonly", "sendonly", "sendrecv"].get(data[5] as usize)?;
            if data[0] == 0 && packets == 0 && active == 0 && observed == 0 && data[6] == 0 && sent == 0 && bytes == 0 {
                return Some(format!("mic-off direction={direction}"));
            }
            if !(1..=3).contains(&data[0]) || data[5] < 3 || active > observed { return None; }
            let input = match data[0] { 1 => "unobserved", 2 => "below-threshold", _ => "signal" };
            let outbound = match data[6] {
                0 if sent == 0 && bytes == 0 => "unknown".to_owned(),
                1 | 2 if data[6] == 1 || sent > 0 => format!("{sent} outbound-bytes={bytes}"),
                _ => return None,
            };
            let rr = if data[6] == 2 { "advanced" } else { "unknown" };
            Some(format!("input={input} post-valve-rtp={packets} direction={direction} encoder-active={active}/{observed} outbound-rtp={outbound} rr={rr}"))
        }).unwrap_or_else(|| "unavailable".to_owned());
        if let Ok(mut records) = self.0.lock() {
            records.push_row(format!("{} party-tx: {status}", Utc::now().format("%H:%M:%S")));
        }
    }
    pub fn read(&self) -> Value {
        let Ok(records) = self.0.lock() else {
            return json!({"sessionOnly":true,"name":"nexus-core.log","content":"Core diagnostic metadata is unavailable.","truncated":false});
        };
        let routine = ROUTINE_READS.iter().filter_map(|&method| {
            records.routine_ok.get(method).map(|count| format!("{method}: {count}"))
        }).collect::<Vec<_>>();
        let summary = (!routine.is_empty()).then(|| format!("Routine requests (ok replies): {}", routine.join(", ")));
        let content = std::iter::once(format!(
            "Nexus Rust Core {}. Current session only.{}",
            env!("CARGO_PKG_VERSION"), if records.truncated { " [TRUNCATED]" } else { "" }
        ))
        .chain(summary)
        .chain(records.rows.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n");
        json!({"sessionOnly":true,"name":"nexus-core.log","content":content,"truncated":records.truncated})
    }
}
fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("fixed diagnostic redaction expression")
}
struct Redaction {
    ansi: Regex,
    key: Regex,
    sensitive: Regex,
    replacements: Vec<(Regex, &'static str)>,
}
fn rules() -> &'static Redaction {
    static RULES: OnceLock<Redaction> = OnceLock::new();
    RULES.get_or_init(||Redaction{
        ansi:pattern(r"\x1b\[[0-?]*[ -/]*[@-~]"),
        key:pattern(r"(?s)-----BEGIN [^-\r\n]*PRIVATE KEY-----.*?(?:-----END [^-\r\n]*PRIVATE KEY-----|$)"),
        sensitive:pattern(r#"(?i)authorization|\bbearer\b|\bcookies?\b|password|client.?secret|\bNEXUS_INVITE_KEY\b|(?:access|refresh|device|session|id)[ _-]?token|\btoken\s*["':=]|\bxuid\b|\buhs\b|user.?hash|account.?id|user.?id|machine.?id|login.?id|host.?name|tenant.?id|serial.?number|gamertag|\busername\b|\bemail\b|"(?:displayName|unique_name|preferred_username)"|(?:^|[?&])(?:sig|jwt|email_token)="#),
        replacements:vec![
            (pattern(r#"(?i)(?:https?|wss?|ftp)://[^\s<>"'`]+"#),"[URL removed]"),
            (pattern(r"\b[A-Za-z0-9_-]{8,}\.(?:[A-Za-z0-9_-]*\.){1,3}[A-Za-z0-9_-]{8,}\b"),"[token removed]"),
            (pattern(r"\b[A-Za-z0-9_+/=-]{96,}\b"),"[long value removed]"),
            (pattern(r"(?i)[A-Z0-9.!#$%&'*+/=?^_`{|}~-]{1,64}@[A-Z0-9.-]{1,253}\.[A-Z]{2,63}"),"[email removed]"),
            (pattern(r"\b[0-9]{16,20}\b"),"[numeric identifier removed]"),
            (pattern(r#"/home/[^/\s"'\\]+"#),"/home/[user]"),
            (pattern(r"/run/user/[0-9]+"),"/run/user/[uid]"),
            (pattern(r#"(?i)([A-Z]:\\+users\\+)[^\\\s"']+"#),"${1}[user]"),
        ],
    })
}
pub(crate) fn redact(text: &str, private: &[String]) -> String {
    let rules = rules();
    let text = rules.ansi.replace_all(text, "");
    let text: String = text
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
        .collect();
    let text = rules.key.replace_all(&text, "[private key removed]");
    let mut text = text
        .lines()
        .map(|line| {
            if rules.sensitive.is_match(line) {
                "[sensitive record removed]"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    for (pattern, replacement) in &rules.replacements {
        text = pattern.replace_all(&text, *replacement).into_owned();
    }
    let mut private: Vec<_> = private
        .iter()
        .filter(|v| v.len() >= 2 && v.len() <= 4096)
        .collect();
    private.sort_by_key(|v| std::cmp::Reverse(v.len()));
    private.dedup();
    for value in private {
        text = text.replace(value.as_str(), "[private]");
    }
    text
}
fn clean(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or("unavailable")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(256)
        .collect()
}
fn small(path: &Path, limit: u64) -> io::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits())
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("Not a system information file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("System information file exceeds its limit"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
fn system_info() -> String {
    let kernel = small(Path::new("/proc/sys/kernel/osrelease"), 65536)
        .unwrap_or_else(|_| "unavailable".into());
    let mut lines = vec![
        format!("OS: {} {}", std::env::consts::OS, std::env::consts::ARCH),
        format!("Kernel: {}", clean(&json!(kernel.trim()))),
    ];
    if let Ok(release) = small(Path::new("/etc/os-release"), 65536) {
        for key in ["PRETTY_NAME", "ID", "VERSION_ID", "VARIANT_ID"] {
            if let Some(value) = release
                .lines()
                .find_map(|l| l.strip_prefix(&format!("{key}=")))
            {
                lines.push(format!(
                    "{key}: {}",
                    clean(&json!(value.trim_matches(['\"', '\''])))
                ));
            }
        }
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .split(':')
        .filter(|s| {
            matches!(
                *s,
                "kde"
                    | "gnome"
                    | "gamescope"
                    | "xfce"
                    | "cinnamon"
                    | "mate"
                    | "lxqt"
                    | "sway"
                    | "hyprland"
            )
        })
        .map(str::to_owned)
        .collect::<Vec<_>>()
        .join(":");
    lines.push(format!(
        "Desktop: {}",
        if desktop.is_empty() {
            "unknown"
        } else {
            &desktop
        }
    ));
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    lines.push(format!(
        "Session: {}",
        if matches!(session.as_str(), "x11" | "wayland" | "tty") {
            &session
        } else {
            "unknown"
        }
    ));
    lines.push(format!(
        "Steam launch: {}",
        ["SteamGameId", "SteamAppId"]
            .iter()
            .any(|k| std::env::var_os(k).is_some_and(|s| !s.is_empty()))
    ));
    let cpus = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(1);
    let cpu = small(Path::new("/proc/cpuinfo"), 65536)
        .ok()
        .and_then(|s| {
            s.lines().find_map(|line| {
                line.split_once(':')
                    .filter(|(k, _)| k.trim() == "model name")
                    .map(|(_, v)| v.trim().to_owned())
            })
        })
        .unwrap_or_else(|| "unavailable".into());
    lines.push(format!(
        "CPU: {} ({cpus} available logical CPUs)",
        clean(&json!(cpu))
    ));
    let memory = small(Path::new("/proc/meminfo"), 65536)
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("MemTotal:")
                    .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            })
        })
        .map(|v| format!("{} MiB", v / 1024))
        .unwrap_or_else(|| "unavailable".into());
    lines.push(format!("RAM: {memory}"));
    lines.join("\n")
}
fn game_file(profile: &Path, data: &Value, game: &str) -> io::Result<(File,File,std::path::PathBuf)> {
    let operation = &data["gameOperation"];
    if operation["gameId"] != game {
        return Err(invalid(
            "No retained log for this game in the current session",
        ));
    }
    let path = operation["diagnosticsPath"]
        .as_str()
        .ok_or_else(|| invalid("No retained diagnostic log"))?;
    let relative = Path::new(path)
        .strip_prefix(profile)
        .map_err(|_| invalid("Not a launcher diagnostic log"))?;
    let mut parts = relative.components();
    let (Some(Component::Normal(parent)), Some(Component::Normal(name)), None) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid("Invalid diagnostic log location"));
    };
    if !parent
        .to_str()
        .is_some_and(|p| p.starts_with("runner-") && p.len() <= 80)
        || name != "sdk.log"
    {
        return Err(invalid("Not a retained launcher game log"));
    }
    let owner = fs::metadata("/proc/self")?.uid();
    let parent = descend(
        profile_directory(profile, owner)?,
        Path::new(parent),
        Some(owner),
    )?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits())
        .open(beneath(&parent).join(name))?;
    let info = file.metadata()?;
    if !info.is_file() || info.uid() != owner || info.nlink() != 1 || info.mode() & 0o077 != 0 {
        return Err(invalid("The retained diagnostic log is unsafe"));
    }
    Ok((file,parent,Path::new(path).parent().unwrap().to_path_buf()))
}
fn game_tail(profile:&Path,data:&Value,game:&str)->io::Result<(String,bool)>{
    let(mut file,_,_)=game_file(profile,data,game)?;let info=file.metadata()?;
    let length = info.len().min(LOG_LIMIT);
    let start = info.len() - length;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0; length as usize];
    file.read_exact(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let text = if start > 0 {
        text.split_once('\n')
            .map(|(_, tail)| tail.to_owned())
            .unwrap_or_default()
    } else {
        text
    };
    Ok((text, start > 0))
}
fn report(
    profile: &Path,
    data: &Value,
    journal: &Journal,
    game: Option<&str>,
) -> io::Result<String> {
    let backend = if data["nativeBackendUnavailable"] == true {
        "Backend: unavailable".to_owned()
    } else if data["nativeBackendVersion"].as_str().is_some_and(|version| !version.is_empty()) {
        format!("Backend version (current snapshot): {}", clean(&data["nativeBackendVersion"]))
    } else {
        format!("Backend available: {}; version: {}", data["backend"]["available"], clean(&data["backend"]["version"]))
    };
    let mut lines=vec!["Nexus Launcher diagnostic report".into(),format!("Created: {}",Utc::now().to_rfc3339()),"Automatic redaction is best effort. Review this report before sharing.".into(),"Bounded session snapshots only. Game files, prefixes, saves and credential stores are not read.".into(),String::new(),"## Versions".into(),format!("Launcher: {}",env!("CARGO_PKG_VERSION")),format!("Core: native Rust; protocol: {}; protocol source pin (not build): {}",crate::wire::VERSION,crate::wire::EXPECTED_SOURCE_COMMIT),backend,format!("Default runtime snapshot: {}; installed: {}; commit: {}",clean(&data["runtime"]["name"]),data["runtime"]["installed"],clean(&data["runtime"]["commit"])),String::new(),"## System".into(),system_info(),String::new(),"## Current Core session".into(),journal.read()["content"].as_str().unwrap_or("").to_owned()];
    for task in data["downloads"].as_array().into_iter().flatten().take(5) {
        lines.push(format!(
            "\n## Download: {}\nStatus: {}; product: {}\nPhase: {}\nError: {}",
            clean(&task["title"]),
            clean(&task["status"]),
            clean(&task["productId"]),
            clean(&task["phase"]),
            clean(&task["error"])
        ));
        let log = task["log"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .take(200)
            .filter_map(Value::as_str)
            .map(|s| s.chars().take(8192).collect::<String>())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        // Redact complete records before bounding the tail. Otherwise cutting a
        // leading Authorization label could expose a short trailing value.
        let log = redact(&log, &[]);
        lines.push(
            log.chars()
                .rev()
                .take(65536)
                .collect::<String>()
                .chars()
                .rev()
                .collect(),
        );
    }
    if let Some(id) = game {
        let game = data["games"]
            .as_array()
            .and_then(|rows| rows.iter().find(|g| g["id"] == id))
            .ok_or_else(|| invalid("Game not found for diagnostics"))?;
        lines.push(format!(
            "\n## Selected game\nTitle: {}; product: {}; version: {}; state: {}",
            clean(&game["title"]),
            clean(&game["storeId"]),
            clean(&game["installedVersion"]),
            clean(&game["installState"])
        ));
        let captured = if data["gameOperation"]["gameId"] == id {
            data["gameOperation"]["runtimeRoot"]
                .as_str()
                .and_then(|p| Path::new(p).file_name()?.to_str())
                .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        } else {
            None
        };
        lines.push(format!(
            "Captured runtime build: {}",
            captured.unwrap_or("unavailable in this session")
        ));
        match game_tail(profile, data, id).or_else(|_| crate::core_game_diagnostic_history::read(profile, id)) {
            Ok((text, truncated)) => {
                lines.push(
                    if truncated {
                        "[TRUNCATED: most recent log tail only]"
                    } else {
                        "[Complete available log snapshot]"
                    }
                    .into(),
                );
                lines.push(text);
            }
            Err(_) => {
                lines.push("[No safely readable log has been retained for this game]".into())
            }
        }
    } else {
        lines.push("\n## Game logs\n[No game selected]".into());
    }
    let mut private = vec![profile.to_string_lossy().into_owned()];
    if let Some(home) = std::env::var_os("HOME") {
        private.push(home.to_string_lossy().into_owned());
    }
    for key in ["username", "gamertag", "displayName", "name"] {
        if let Some(value) = data["auth"][key].as_str() {
            private.push(value.into());
        }
    }
    let text = redact(&lines.join("\n"), &private);
    if text.len() > REPORT_LIMIT {
        return Err(invalid(
            "The diagnostic report exceeds its safe export limit",
        ));
    }
    Ok(text)
}
struct Preview {
    token: String,
    name: String,
    content: String,
    expires: Instant,
}
#[derive(Default)]
pub(crate) struct Reports {
    previews: VecDeque<Preview>,
}
fn token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 15) | 64;
    bytes[8] = (bytes[8] & 63) | 128;
    let h = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}
impl Reports {
    pub fn create(
        &mut self,
        profile: &Path,
        data: &Value,
        journal: &Journal,
        game: Option<&str>,
    ) -> io::Result<Value> {
        let content = report(profile, data, journal, game)?;
        let token = token()?;
        let date = Utc::now()
            .to_rfc3339_opts(SecondsFormat::Millis, true)
            .replace([':', '.'], "-");
        let name = format!("nexus-diagnostics-{date}.txt");
        self.previews.retain(|p| p.expires > Instant::now());
        while self.previews.len() >= 4 {
            self.previews.pop_front();
        }
        self.previews.push_back(Preview {
            token: token.clone(),
            name: name.clone(),
            content: content.clone(),
            expires: Instant::now() + Duration::from_secs(300),
        });
        Ok(json!({"name":name,"content":content,"exportToken":token,"redacted":true}))
    }
    pub fn save(&mut self, token: &str, path: &Path) -> io::Result<Saving> {self.save_reviewed(token,path,None)}
    pub fn save_reviewed(&mut self, token:&str,path:&Path,reviewed:Option<&str>)->io::Result<Saving>{
        if reviewed.is_some_and(|text|!valid_report_content(text)){return Err(invalid("Review a non-empty report up to 4 MiB without NUL characters"));}
        if !crate::platform::chooser::valid_path(path.to_str().unwrap_or(""))
            || !path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.to_ascii_lowercase().ends_with(".txt"))
        {
            return Err(invalid("Choose a new .txt file for this report"));
        }
        self.previews.retain(|p| p.expires > Instant::now());
        let index = self
            .previews
            .iter()
            .position(|p| p.token == token)
            .ok_or_else(|| {
                invalid("The reviewed diagnostic preview expired. Create a new report.")
            })?;
        let preview = self.previews.remove(index).unwrap();
        let path = path.to_owned();
        let content=reviewed.unwrap_or(&preview.content).to_owned();
        Ok(Saving(Some(std::thread::spawn(move || {
            save_new(&path, &content)?;
            Ok(json!({"name":preview.name,"savedPath":path,"saved":true}))
        }))))
    }
}
fn save_new(path: &Path, content: &str) -> io::Result<()> {
    if content.is_empty() || content.len() > REPORT_LIMIT || content.contains('\0') {
        return Err(invalid("Invalid diagnostic report content"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| invalid("Choose a report directory"))?
        .canonicalize()?;
    let parent = directory(&parent)?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("Choose a new report file"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(beneath(&parent))?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temporary.write_all(content.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(beneath(&parent).join(name))
        .map_err(|e| e.error)?;
    parent.sync_all()
}
pub(crate) struct Saving(Option<JoinHandle<io::Result<Value>>>);
impl Saving {
    pub fn poll(&mut self) -> Option<io::Result<Value>> {
        if !self.0.as_ref().is_some_and(|j| j.is_finished()) {
            return None;
        }
        Some(
            self.0
                .take()
                .unwrap()
                .join()
                .unwrap_or_else(|_| Err(invalid("The report export worker failed"))),
        )
    }
}
impl Drop for Saving {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            let _ = job.join();
        }
    }
}
#[cfg(test)]
#[path = "core_diagnostics_tests.rs"]
mod tests;
