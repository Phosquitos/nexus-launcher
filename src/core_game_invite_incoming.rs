//! Private, launch-scoped invitation capabilities. The projection has no URI.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DAY_MS: u64 = 86_400_000;
const MAX_ACTIVE: usize = 32;
const MAX_TRACKED: usize = 128;
const MAX_RECENT_ACCEPTS: usize = 256;

type Fingerprint = [u8; 32];

/// A Core-owned, in-memory history shared by successive games. Neither the
/// invitation URI nor any other usable join data leaves its launch.
#[derive(Clone, Default)]
pub(crate) struct RecentAccepts(Arc<Mutex<Vec<(Fingerprint, Instant)>>>);

impl RecentAccepts {
    fn contains(&self, key: Fingerprint, now: Instant) -> bool {
        self.0.lock().is_ok_and(|mut entries| {
            entries.retain(|(_, deadline)| *deadline > now);
            entries.iter().any(|(entry, _)| *entry == key)
        })
    }

    fn remember(&self, key: Fingerprint, deadline: Instant) {
        if let Ok(mut entries) = self.0.lock() {
            if entries.len() == MAX_RECENT_ACCEPTS {
                entries.remove(0);
            }
            entries.push((key, deadline));
        }
    }
}

pub(crate) fn valid_id(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

pub(super) fn wall_millis() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

enum Capability {
    Mpsd([u8; 32]),
    Activity([u8; 32]),
}

impl Capability {
    fn mpsd(handle: &str) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"nexus-mpsd-invite-v1\0");
        hash.update(handle.to_ascii_lowercase());
        Self::Mpsd(hash.finalize().into())
    }

    fn fingerprint(&self, title: u32, receiver: &str, expires: u64) -> Fingerprint {
        let mut hash = Sha256::new();
        hash.update(b"nexus-recent-game-invite-v1\0");
        hash.update(title.to_be_bytes());
        hash.update(receiver.as_bytes());
        hash.update(b"\0");
        match self {
            Self::Mpsd(handle) => {
                hash.update(b"mpsd");
                hash.update(handle);
            }
            Self::Activity(lobby) => {
                hash.update(b"mpa");
                hash.update(lobby);
                // The runtime reports whole seconds; the inbox retains the
                // fraction. Use their shared precision only for matching.
                hash.update((expires / 1000).to_be_bytes());
            }
        }
        hash.finalize().into()
    }
}

// Identity of the underlying accept capability, independent of display ID or
// query encoding. Retired entries retain only this digest, not the URI.
fn capability(text: &str, receiver: &str) -> Option<(Capability, String)> {
    if text.len() > 4096 || text.bytes().any(|b| b <= b' ' || b == 0x7f) || text.contains('#') {
        return None;
    }
    let (scheme, rest) = text.split_once("://")?;
    let (authority, _) = rest.split_once('?')?;
    if !scheme.eq_ignore_ascii_case("ms-xbl-multiplayer") {
        return None;
    }
    let handle = authority.eq_ignore_ascii_case("inviteHandleAccept");
    if !handle && !authority.eq_ignore_ascii_case("inviteAccept") {
        return None;
    }
    let uri = url::Url::parse(text).ok()?;
    let allowed = if handle {
        &["handle", "invitedXuid", "senderXuid", "context"][..]
    } else {
        &["invitedUser", "sender", "connectionString"][..]
    };
    let mut values = std::collections::HashMap::new();
    for (key, value) in uri.query_pairs() {
        if !allowed.contains(&key.as_ref())
            || value.bytes().any(|b| b < b' ' || b == 0x7f)
            || values.insert(key, value).is_some()
        {
            return None;
        }
    }
    let get = |key| values.get(key).map_or("", |value| value.as_ref());
    if handle {
        if !valid_id(get("handle")) || get("invitedXuid") != receiver
            || !crate::core_social::xuid(get("senderXuid"))
        {
            return None;
        }
        Some((Capability::mpsd(get("handle")), get("senderXuid").into()))
    } else {
        // A connection identifies a lobby. Collapse repeated offers from the
        // same player to that lobby, whether from the runtime or the mailbox.
        if get("invitedUser") != receiver || !crate::core_social::xuid(get("sender"))
            || get("connectionString").is_empty() {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(b"nexus-mpa-invite-v1\0");
        hash.update(get("sender"));
        hash.update(b"\0");
        hash.update(get("connectionString"));
        Some((Capability::Activity(hash.finalize().into()), get("sender").into()))
    }
}

enum Phase {
    Offered { sender: String, uri: String },
    Queued { sequence: u64, uri: String },
    Retired,
}
struct Entry {
    key: String,
    capability: Option<[u8; 32]>,
    activity: Option<[u8; 32]>,
    sender_xuid: Option<String>,
    expires: u64,
    deadline: Instant,
    fingerprint: Fingerprint,
    phase: Phase,
}
fn notice_id(key: Fingerprint) -> String {
    format!("{:032x}", u128::from_be_bytes(key[..16].try_into().unwrap()))
}

// Per-notice cache association only. Not an identity proof or action token.
pub(crate) fn preview_avatar_key(player: &str, notice: &str, peer: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"nexus/invite-avatar/v1\0");
    hash.update(player);
    hash.update([0]);
    hash.update(notice);
    hash.update([0]);
    hash.update(peer);
    notice_id(hash.finalize().into())
}

// ActionTime describes the action, not delivery. Never infer a time zone or
// accept a potentially truncated backend string (64 character limit).
fn action_ms(value: &Value) -> Option<u64> {
    let s = text(value, 63)?;
    if !s.is_ascii() || s.as_bytes().get(10) != Some(&b'T') || s.ends_with("-00:00") { return None; }
    let date = chrono::DateTime::parse_from_rfc3339(s).ok()?;
    if date.timestamp_subsec_nanos() >= 1_000_000_000 { return None; }
    date.timestamp_millis().try_into().ok()
}

#[derive(Default)]
struct Previews {
    baseline: Option<(Instant, u64)>,
    seen: std::collections::HashSet<Fingerprint>,
    pending: Vec<(Fingerprint, Instant, Value)>,
}

#[derive(Default)]
pub(super) struct Incoming {
    claims: Claims,
    previews: Previews,
    entries: Vec<Entry>,
    title: u32,
    recent: RecentAccepts,
}
impl Incoming {
    pub(super) fn for_launch(title: u32, recent: RecentAccepts) -> Self {
        Self { title, recent, ..Self::default() }
    }

    pub(super) fn expire(&mut self, now: Instant) {
        self.claims.expire(now);
        self.previews.pending.retain(|(_, deadline, _)| *deadline > now);
        // Keep a consumed or revoked MPSD handle for this launch, even if a
        // later notification claims a different expiry. Storage stays bounded.
        self.entries.retain(|entry| {
            entry.deadline > now
                || entry.capability.is_some() && matches!(entry.phase, Phase::Retired)
        });
    }

    pub(super) fn revoke(&mut self) {
        self.pause_previews();
        for entry in &mut self.entries {
            entry.phase = Phase::Retired;
        }
    }

    pub(super) fn offer(
        &mut self,
        args: &[&str],
        receiver: &str,
        now: Instant,
        wall_ms: u64,
    ) -> bool {
        self.expire(now);
        let [key, uri, sender, expires] = args else {
            return false;
        };
        let Some(expires) = super::decimal::<u64>(expires, 16) else {
            return false;
        };
        let Some(remaining) = expires
            .checked_sub(wall_ms)
            .filter(|ms| (1..=DAY_MS).contains(ms))
        else {
            return false;
        };
        let Some((parsed, sender_xuid)) = capability(uri, receiver) else { return false };
        let fingerprint = parsed.fingerprint(self.title, receiver, expires);
        let (capability, activity) = match parsed {
            Capability::Mpsd(hash) => (Some(hash), None),
            Capability::Activity(hash) => (None, Some(hash)),
        };
        if !valid_id(key)
            || sender.encode_utf16().count() > 128
            || sender.bytes().any(|b| b < b' ' || b == 0x7f)
        {
            return false;
        }
        // A retransmission can have a different UI identifier or URI encoding.
        // Do not let it create a second activation or extend its lifetime.
        if self
            .entries
            .iter()
            .any(|offer| offer.key.eq_ignore_ascii_case(key)
                || capability.is_some() && offer.capability == capability
                || activity.is_some() && offer.activity == activity)
        {
            return true;
        }
        if self.recent.contains(fingerprint, now) {
            return false;
        }
        if self.entries.len() >= MAX_TRACKED
            || self
                .entries
                .iter()
                .filter(|e| !matches!(e.phase, Phase::Retired))
                .count()
                >= MAX_ACTIVE
        {
            return false;
        }
        let sender = if sender.trim().is_empty() {
            "Xbox player"
        } else {
            sender
        };
        self.previews.pending.retain(|(key, _, _)| {
            *key != fingerprint
        });
        // Keep the exact existing UI action valid if a matching live offer
        // arrives between the rendered frame and its click.
        let action_id = self.claims.offers.iter().find(|c|c.key==fingerprint && c.sender==sender_xuid && c.valid(now,wall_ms))
            .map_or_else(||key.to_ascii_lowercase(),|c|c.action_id.clone());
        self.entries.push(Entry {
            key: action_id,
            capability,
            activity,
            // Keep the offer actionable, but never resolve our own avatar as a peer.
            sender_xuid: (sender_xuid != receiver).then_some(sender_xuid),
            expires,
            deadline: now + Duration::from_millis(remaining),
            fingerprint,
            phase: Phase::Offered {
                sender: sender.into(),
                uri: (*uri).into(),
            },
        });
        self.claims.offers.retain(|c|c.key!=fingerprint);
        true
    }

    pub(super) fn pause_previews(&mut self) {
        self.claims.reset();
        self.previews.baseline = None;
        self.previews.pending.clear();
    }

    pub(super) fn preview_notices(&self) -> Vec<Value> {
        self.previews.pending.iter().map(|(_, _, row)| row.clone()).collect()
    }

    // Only the delta between consecutive successful, verified polls is eligible.
    // Even stale and undated handles are remembered. Never evict to make room
    // for a replay, and never allocate an activation slot for a preview.
    pub(super) fn observe_previews(&mut self, raw: &Value, receiver: &str, player: &str, now: Instant, wall: u64) {
        let previous = self.previews.baseline.take();
        self.previews.pending.clear();
        if raw["recipient"].as_str() != Some(receiver) || !crate::core_social::xuid(receiver)
            || !raw["items"].as_array().is_some_and(|rows| rows.len() <= 100) { self.claims.reset(); return; }
        self.previews.baseline = Some((now, wall));
        let since = previous.and_then(|(at, start)| {
            let elapsed = now.checked_duration_since(at)?.as_millis();
            let delta = wall.checked_sub(start)?;
            (delta <= 60_000 && elapsed.abs_diff(u128::from(delta)) <= 1000).then_some(start)
        });
        let title = self.title.to_string();
        let rows = mailbox_records(raw, receiver, wall);
        self.claims.refresh(&rows,receiver,&title,since.is_some(),now,wall);
        for row in rows.iter().filter(|r| r.preview_only && r.title == title) {
            let key = Capability::mpsd(row.handle).fingerprint(self.title, receiver, row.expires);
            if self.previews.seen.len() >= 256 { continue; }
            if !self.previews.seen.insert(key) { continue; }
            let (Some(start), Some(action)) = (since, row.action) else { continue };
            if action <= start || action > wall { continue; }
            if self.previews.pending.len() >= MAX_ACTIVE || self.entries.iter().any(|e| e.fingerprint == key)
                || self.recent.contains(key, now) { continue; }
            let until = row.expires.min(action + 60_000);
            let id = notice_id(key);
            let mut view = json!({"noticeId":id, "sender":row.sender_name, "until":until, "expires":row.expires});
            if !rows.iter().any(|other| other.preview_only && other.title == title
                && other.handle.eq_ignore_ascii_case(row.handle) && other.sender != row.sender) {
                view["avatarKey"] = json!(preview_avatar_key(player, &id, row.sender));
                if self.claims.ready(now) && self.claims.offers.len()<MAX_ACTIVE && self.claims.used.len()<256
                    && Claims::unique(&rows,row.handle) {
                    if let Ok(action_id) = super::guid() {
                        self.claims.offers.push(Candidate {
                            key, action_id, handle:row.handle.into(), receiver:receiver.into(), sender:row.sender.into(),
                            name:row.sender_name.into(), binding:preview_avatar_key(player,&id,row.sender),
                            action, expires:row.expires, deadline:now+Duration::from_millis(row.expires-wall),
                            lease:now+Duration::from_secs(45),
                        });
                    }
                }
            }
            self.previews.pending.push((key, now + Duration::from_millis(until - wall), view));
        }
    }

    /// Admit MPA inbox offers from the pinned social backend only. Party and
    /// MPSD rows are not converted here; their activation contracts differ.
    pub(super) fn offer_activity_inbox(&mut self, raw: &Value, receiver: &str, title: &str, now: Instant, wall_ms: u64) {
        for row in mailbox_records(raw, receiver, wall_ms).into_iter().filter(|r| !r.preview_only && r.title == title) {
            let mut url = url::Url::parse("ms-xbl-multiplayer://inviteAccept").expect("fixed protocol");
            url.query_pairs_mut().append_pair("invitedUser", receiver).append_pair("sender", row.sender).append_pair("connectionString", row.handle);
            let mut hash = Sha256::new();
            hash.update(b"nexus-mpa-inbox-id-v1\0");
            hash.update(json!([row.id, row.sender, row.handle, row.expires]).to_string());
            let hex = format!("{:x}", hash.finalize());
            let key = format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32]);
            // Match the runtime's RFC3986 spelling, including spaces as %20.
            let uri = url.as_str().replace('+', "%20");
            self.offer(&[&key, &uri, row.sender_name, &row.expires.to_string()], receiver, now, wall_ms);
        }
    }

    pub(super) fn project(&self) -> Vec<Value> {
        self.entries
            .iter()
            .filter_map(|entry| {
                let Phase::Offered { sender, .. } = &entry.phase else {
                    return None;
                };
                // Stable across launches and delivery sources, but not a join capability.
                let notice = notice_id(entry.fingerprint);
                Some(json!({"id":entry.key,"noticeId":notice,"sender":sender,"senderXuid":entry.sender_xuid,"expires":entry.expires}))
            })
            .collect()
    }

    pub(super) fn accept(&mut self, key: &str, by_uri: bool, sequence: &mut u64) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| {
            matches!(&entry.phase, Phase::Offered { uri, .. } if if by_uri { uri == key } else { entry.key == key })
        }) else { return false; };
        let Some(next) = sequence.checked_add(1) else {
            return false;
        };
        let Phase::Offered { uri, .. } = std::mem::replace(&mut entry.phase, Phase::Retired) else {
            unreachable!()
        };
        entry.phase = Phase::Queued {
            sequence: next,
            uri,
        };
        // A runtime event may have dropped the mailbox timestamp's fraction.
        // Keep only the fingerprint through the end of that UTC second.
        let fraction = if entry.activity.is_some() { 999 - entry.expires % 1000 } else { 0 };
        self.recent.remember(entry.fingerprint, entry.deadline + Duration::from_millis(fraction));
        *sequence = next;
        true
    }

    pub(super) fn next(&self, cursor: u64) -> Option<u64> {
        self.entries
            .iter()
            .filter_map(|entry| match entry.phase {
                Phase::Queued { sequence, .. } if sequence > cursor => Some(sequence),
                _ => None,
            })
            .min()
    }

    pub(super) fn consume(&mut self, sequence: u64) -> Vec<String> {
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| matches!(entry.phase, Phase::Queued { sequence: n, .. } if n == sequence))
            .unwrap();
        let Phase::Queued { uri, .. } = std::mem::replace(&mut entry.phase, Phase::Retired) else {
            unreachable!()
        };
        vec![sequence.to_string(), "accepted".into(), uri]
    }
}

struct MailboxRecord<'a> {
    id: &'a str,
    sender: &'a str,
    sender_name: &'a str,
    title: &'a str,
    title_name: &'a str,
    handle: &'a str,
    preview_only: bool,
    action: Option<u64>,
    expires: u64,
}

fn text(value: &Value, n: usize) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty() && s.len() <= n && !s.chars().any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')))
}

fn mailbox_records<'a>(raw: &'a Value, receiver: &str, wall: u64) -> Vec<MailboxRecord<'a>> {
    if raw["recipient"].as_str() != Some(receiver) || !crate::core_social::xuid(receiver) { return Vec::new(); }
    let Some(rows) = raw["items"].as_array().filter(|rows| rows.len() <= 100) else { return Vec::new() };
    rows.iter().filter_map(|row| {
        if row["kind"] != "game" { return None; }
        let handle = row["handle"].as_str()?;
        // GameTypes is not an invitation context. This parser alone never
        // authorizes activation; only a verified delta can become a candidate.
        let preview_only = match row["handleType"].as_str()? {
            "activity" if row.get("gameInvite").is_none() && !handle.trim().is_empty() && handle.len() <= 2048 && !handle.chars().any(char::is_control) => false,
            "mpsd" if row["gameInvite"] == true && valid_id(handle) && handle != "00000000-0000-0000-0000-000000000000" => true,
            _ => return None,
        };
        let title = row["titleId"].as_str().filter(|s| !s.starts_with('0') && super::decimal::<u32>(s, 10).is_some())?;
        let expires = chrono::DateTime::parse_from_rfc3339(text(&row["expiration"], 64)?).ok()?.timestamp_millis().try_into().ok()?;
        if !(1..=DAY_MS).contains(&u64::checked_sub(expires, wall)?) { return None; }
        Some(MailboxRecord {
            id: text(&row["id"], 256)?, title, expires,
            sender: row["sender"].as_str().filter(|s| *s != receiver && crate::core_social::xuid(s))?,
            sender_name: text(&row["gamertag"], 512).filter(|s| s.encode_utf16().count() <= 128).unwrap_or("Xbox player"),
            title_name: text(&row["titleName"], 256).unwrap_or(""),
            handle, preview_only, action: action_ms(&row["timestamp"]),
        })
    }).collect()
}

/// The launcher can show these rows even without a game. A preview is not an
/// activation capability; no handle, connection string or URI crosses IPC.
pub(crate) fn mailbox_previews(raw: &Value, wall: u64) -> Value {
    let Some(receiver) = raw["recipient"].as_str() else { return json!([]) };
    let mut records = mailbox_records(raw, receiver, wall);
    records.sort_by_key(|row| std::cmp::Reverse(row.expires));
    let mut seen = std::collections::HashSet::new();
    Value::Array(records.into_iter().filter(|r| seen.insert((r.sender, r.title, r.preview_only, if r.preview_only {r.handle.to_ascii_lowercase()} else {r.handle.to_owned()}))).take(MAX_ACTIVE)
        .map(|r| {
            let mut view = json!({"senderXuid":r.sender,"sender":r.sender_name,"titleId":r.title,"title":r.title_name,"expires":r.expires});
            if r.preview_only { view["previewOnly"] = json!(true); }
            view
        }).collect())
}

#[path = "core_game_invite_claims.rs"]
mod claims;
use claims::{Candidate, Claims};

#[cfg(test)]
mod inbox_tests {
    use super::*;

    const EXPIRES: &str = "2026-11-30T12:00:00Z";
    fn expiry() -> u64 { chrono::DateTime::parse_from_rfc3339(EXPIRES).unwrap().timestamp_millis() as u64 }
    fn mailbox() -> Value {
        json!({"recipient":"42","items":[{"id":"inbox event","kind":"game","handleType":"activity","titleId":"123",
            "sender":"88","gamertag":"A friend","handle":"opaque + text&?","expiration":EXPIRES}]})
    }
    const OFFER_ID: &str = "11111111-2222-3333-4444-555555555555";
    fn preview_fixture() -> Value {
        let mut raw = mailbox();
        let row = &mut raw["items"][0];
        row["handleType"] = json!("mpsd");
        row["gameInvite"] = json!(true);
        row["handle"] = json!("12345678-1234-1234-1234-123456789abc");
        row["timestamp"] = json!("2026-11-30T12:58:30+01:00");
        raw
    }

    #[test]
    fn mailbox_v1_callback_ttl_respects_monotonic_deadline_after_wall_backstep() {
        let t=Instant::now();let wall=expiry()-80000;
        let mut i=Incoming::for_launch(123,Default::default());
        i.observe_previews(&json!({"recipient":"42","items":[]}),"42","owner",t-Duration::from_secs(30),wall-30000);
        i.poll_claim(true,"","","42",t,wall);
        let mut raw=preview_fixture();raw["items"][0]["expiration"]=json!("2026-11-30T11:58:41Z");
        i.observe_previews(&raw,"42","owner",t,wall);
        let mut rows=vec![];i.claim_views(&mut rows,t,wall);
        assert!(i.confirm_claim(rows[0]["id"].as_str().unwrap(),"42",t,wall));
        let msg=i.poll_claim(true,"","","42",t+Duration::from_millis(900),wall+100);
        assert_eq!(msg[3],"100");
    }

    #[test]
    fn mailbox_v1_callback_receipt_is_not_a_retry_or_a_join() {
        let t=Instant::now();let wall=expiry()-80000;
        for result in ["entered","none","unknown"] {
            let mut i=Incoming::for_launch(123,Default::default());
            i.observe_previews(&json!({"recipient":"42","items":[]}),"42","owner",t-Duration::from_secs(30),wall-30000);
            i.poll_claim(true,"","","42",t,wall);
            let mut raw=preview_fixture();
            raw["items"][0]["expiration"]=json!("2026-11-30T11:58:41Z");
            i.observe_previews(&raw,"42","owner",t,wall);
            let mut rows=vec![];i.claim_views(&mut rows,t,wall);
            let id=rows[0]["id"].as_str().unwrap();
            assert!(!i.confirm_claim(id,"43",t,wall));assert!(i.confirm_claim(id,"42",t,wall));
            let claim=i.poll_claim(true,"","","42",t,wall);assert_eq!(claim[3],"1000");
            assert!(i.poll_claim(true,OFFER_ID,"entered","42",t,wall).is_empty());
            assert!(i.claims.receipt.is_some());
            assert!(i.poll_claim(true,id,result,"42",t,wall).is_empty());
            assert!(i.claims.receipt.is_none());assert_eq!(i.claims.outcome,Some(result));
            assert!(!i.confirm_claim(id,"42",t,wall));assert!(i.next(0).is_none());
        }
    }

    #[test]
    fn mailbox_v1_withdraws_stale_or_ambiguous_offers() {
        let t=Instant::now();let wall=expiry()-80000;
        let empty=json!({"recipient":"42","items":[]});
        for mode in ["baseline","duplicate","disappear","read-error","sender","time","expiry","clock","scope","lease","valid"] {
            let mut i=Incoming::for_launch(123,Default::default());
            let mut raw=preview_fixture();
            i.observe_previews(if mode=="baseline"{&raw}else{&empty},"42","owner",t-Duration::from_secs(30),wall-30000);
            i.poll_claim(true,"","","42",t,wall);
            if mode=="duplicate" {let copy=raw["items"][0].clone();raw["items"].as_array_mut().unwrap().push(copy);}
            i.observe_previews(&raw,"42","owner",t,wall);
            let mut view=vec![];i.claim_views(&mut view,t,wall);
            if matches!(mode,"duplicate"|"baseline") {assert!(view.is_empty());continue;}
            let id=view[0]["id"].as_str().unwrap();let at=t+Duration::from_secs(1);
            match mode {
                "read-error"=>i.pause_previews(),"scope"=>i.revoke(),"lease"=>i.expire(t+Duration::from_secs(4)),
                _=>{
                    match mode {
                        "disappear"=>raw=empty.clone(),"sender"=>raw["items"][0]["sender"]=json!("89"),
                        "time"=>raw["items"][0]["timestamp"]=json!("bad"),
                        "expiry"=>raw["items"][0]["expiration"]=json!("2026-11-30T12:09:00Z"),_=>()
                    }
                    i.observe_previews(&raw,"42","owner",at,if mode=="clock"{wall-1000}else{wall+1000});
                }
            }
            assert_eq!(i.confirm_claim(id,"42",at,wall+1000),mode=="valid","{mode}");
            assert!(i.poll_claim(true,"","","42",at+Duration::from_secs(80),wall+81000).is_empty());
        }
    }

    #[test]
    fn game_inbox_preview_clocks_and_failed_or_delayed_baselines() {
        let wall = expiry() - 120_000;
        let now = Instant::now();
        let empty = json!({"recipient":"42","items":[]});
        let raw = preview_fixture();
        let poll = |inbox: &mut Incoming, value: &Value, elapsed, delta| {
            inbox.observe_previews(value,"42","fixture-player",now+Duration::from_millis(elapsed),wall+delta);
            inbox.preview_notices().len()
        };
        for (elapsed, delta, count) in [(30_000,29_999,0),(30_000,30_000,1),(30_001,30_001,1),
            (60_000,60_000,1),(60_001,60_001,0),(15_000,30_000,0),(50_000,30_000,0)] {
            let mut inbox = Incoming::for_launch(123,Default::default());
            assert_eq!(poll(&mut inbox,&empty,0,0),0);
            assert_eq!(poll(&mut inbox,&raw,elapsed,delta),count);
            assert_eq!(poll(&mut inbox,&raw,60_005,60_005),0);
        }
        for invalid in [json!(null),json!(123),json!("11/30/2026 11:58:30 AM"),json!("2026-11-30T11:58:30"),
            json!("2026-11-30T11:58:30-00:00"),json!("2026-11-30T11:58:00Z"),json!("2026-11-30T11:57:59Z")] {
            let mut inbox = Incoming::for_launch(123,Default::default());
            let mut bad = raw.clone(); bad["items"][0]["timestamp"] = invalid;
            poll(&mut inbox,&empty,0,0);
            assert_eq!(poll(&mut inbox,&bad,30_000,30_000),0);
            assert_eq!(mailbox_previews(&bad,wall).as_array().unwrap().len(),1);
        }
        let mut inbox = Incoming::for_launch(123,Default::default());
        assert_eq!(poll(&mut inbox,&raw,31_000,31_000),0);
        assert_eq!(poll(&mut inbox,&raw,61_000,61_000),0);
        for fail in [true,false] {
            let mut inbox = Incoming::for_launch(123,Default::default());
            poll(&mut inbox,&empty,0,0);
            if fail { inbox.pause_previews(); } else { poll(&mut inbox,&json!({"recipient":"43","items":[]}),1,1); }
            assert_eq!(poll(&mut inbox,&raw,30_000,30_000),0);
        }
    }

    #[test]
    fn game_inbox_preview_avatar_is_scoped_and_conflicts_fall_back() {
        let id = "a".repeat(32);
        let key = preview_avatar_key("fixture-player", &id, "123");
        assert_eq!(key,"ef138122d27d07d9a1afbe13dbfc255e");
        assert_ne!(key,preview_avatar_key("other", &id, "123"));
        assert_ne!(key,preview_avatar_key("fixture-player", &"b".repeat(32), "123"));
        assert_ne!(key,preview_avatar_key("fixture-player", &id, "456"));
        let mut raw = preview_fixture();
        let mut other = raw["items"][0].clone();
        other["sender"] = json!("89");
        other["handle"] = json!("12345678-1234-1234-1234-123456789ABC");
        raw["items"].as_array_mut().unwrap().push(other);
        let mut inbox = Incoming::for_launch(123,Default::default());
        let now = Instant::now();
        let wall = expiry()-120_000;
        inbox.observe_previews(&json!({"recipient":"42","items":[]}),"42","fixture-player",now,wall);
        inbox.observe_previews(&raw,"42","fixture-player",now+Duration::from_secs(30),wall+30_000);
        let [view]: [Value;1] = inbox.preview_notices().try_into().unwrap();
        assert!(view.get("avatarKey").is_none());
        assert!(inbox.project().is_empty());
    }

    #[test]
    fn game_inbox_preview_same_timestamp_live_owns_activation_in_both_orders() {
        let wall = expiry() - 120_000;
        let now = Instant::now();
        let mut raw = preview_fixture();
        let mut old = raw["items"][0].clone(); old["handle"] = json!(OFFER_ID);
        let baseline = json!({"recipient":"42","items":[old]});
        raw["items"].as_array_mut().unwrap().push(old);
        let uri = "ms-xbl-multiplayer://inviteHandleAccept?handle=12345678-1234-1234-1234-123456789ABC&invitedXuid=42&senderXuid=88&context=real";
        for first in [false,true] {
            let mut inbox = Incoming::for_launch(123,Default::default());
            inbox.observe_previews(&baseline,"42","fixture-player",now,wall);
            let at = now+Duration::from_secs(30);
            let offer = |inbox: &mut Incoming| assert!(inbox.offer(&[OFFER_ID,uri,"Friend",&expiry().to_string()],"42",at,wall+30_000));
            if first { offer(&mut inbox); }
            inbox.observe_previews(&raw,"42","fixture-player",at,wall+30_000);
            let mut seq = 0;
            if !first {
                let [preview]: [Value;1] = inbox.preview_notices().try_into().unwrap();
                let id = preview["noticeId"].as_str().unwrap();
                assert_eq!(preview, json!({"noticeId":id,"sender":"A friend","until":wall+90000,
                    "expires":expiry(),"avatarKey":preview_avatar_key("fixture-player",id,"88")}));
                assert!(!preview.to_string().contains("12345678-"));
                assert!(!inbox.accept(preview["noticeId"].as_str().unwrap(),false,&mut seq));
                assert!(inbox.project().is_empty());
                offer(&mut inbox);
                assert_eq!(preview["noticeId"],inbox.project()[0]["noticeId"]);
            }
            assert!(inbox.preview_notices().is_empty());
            assert!(inbox.accept(OFFER_ID,false,&mut seq));
            assert_eq!(inbox.consume(seq)[2],uri);
            assert_eq!(inbox.next(0),None);
            assert!(!inbox.accept(OFFER_ID,false,&mut seq));
        }
    }
    const URI: &str = "ms-xbl-multiplayer://inviteAccept?invitedUser=42&sender=88&connectionString=opaque%20%2B%20text%26%3F";

    #[test]
    fn game_invite_self_sender_is_not_an_avatar_peer() {
        let mut inbox = Incoming::default();
        let uri = URI.replace("sender=88", "sender=42");
        assert!(inbox.offer(
            &[OFFER_ID, &uri, "Player", &expiry().to_string()],
            "42",
            Instant::now(),
            expiry() - 1000
        ));
        assert!(inbox.project()[0]["senderXuid"].is_null());
    }

    #[test]
    fn game_inbox_filters_owner_title_transport_and_expiry() {
        let now = Instant::now(); let wall = expiry() - 1000;
        let mut inbox = Incoming::default();
        inbox.offer_activity_inbox(&mailbox(), "41", "123", now, wall);
        inbox.offer_activity_inbox(&mailbox(), "42", "1234", now, wall);
        inbox.offer_activity_inbox(&mailbox(), "42", "123", now, expiry());
        for (field, value) in [("handleType", "mpsd"), ("kind", "party"), ("sender", "42"), ("handle", "\0bad")] {
            let mut raw = mailbox(); raw["items"][0][field] = json!(value);
            inbox.offer_activity_inbox(&raw, "42", "123", now, wall);
        }
        assert!(inbox.project().is_empty());
        inbox.offer_activity_inbox(&mailbox(), "42", "123", now, wall);
        let value = inbox.project().pop().unwrap();
        assert_eq!(value["sender"], "A friend");
        assert_eq!(value["senderXuid"], "88");
        assert_eq!(value.as_object().unwrap().len(), 5);
        assert_eq!(value["noticeId"].as_str().unwrap().len(), 32);
        assert!(!value.to_string().contains("opaque"));
    }

    #[test]
    fn game_inbox_typed_game_preview_never_masks_a_live_invitation() {
        let wall = expiry() - 1000;
        let now = Instant::now();
        let mut raw = mailbox();
        let handle = "12345678-1234-1234-1234-123456789abc";
        raw["items"][0]["handleType"] = json!("mpsd");
        raw["items"][0]["handle"] = json!(handle);
        raw["items"][0]["activationInfo"] = json!("not-a-context");
        assert_eq!(mailbox_previews(&raw, wall), json!([]));
        raw["items"][0]["gameInvite"] = json!(true);
        let preview = mailbox_previews(&raw, wall);
        assert_eq!(preview[0]["previewOnly"],true);
        assert!(!preview.to_string().contains(handle) && !preview.to_string().contains("not-a-context"));
        for (field, bad) in [("handle","bad"),("sender","42"),("titleId","0123"),("kind","party"),("handleType","activity")] {
            let mut invalid = raw.clone(); invalid["items"][0][field] = json!(bad);
            assert_eq!(mailbox_previews(&invalid, wall), json!([]));
        }
        assert_eq!(mailbox_previews(&raw,expiry()),json!([]));
        let mut inbox = Incoming::default();
        inbox.offer_activity_inbox(&raw,"42","123",now,wall);
        assert!(inbox.project().is_empty());
        let uri = format!("ms-xbl-multiplayer://inviteHandleAccept?handle={handle}&invitedXuid=42&senderXuid=88&context=real");
        assert!(inbox.offer(&[OFFER_ID,&uri,"A friend",&expiry().to_string()],"42",now,wall));
        inbox.offer_activity_inbox(&raw,"42","123",now,wall);
        assert_eq!(inbox.project().len(),1);
        assert!(inbox.accept(&uri,true,&mut 0));
    }

    #[test]
    fn game_inbox_preview_groups_resends_and_does_not_expose_join_data() {
        let mut raw = mailbox();
        raw["items"][0]["titleName"] = json!("Fixture game");
        let mut duplicate = raw["items"][0].clone();
        duplicate["id"] = json!("another send");
        duplicate["expiration"] = json!("2026-11-30T12:01:00Z");
        let mut different_lobby = duplicate.clone();
        different_lobby["handle"] = json!("second lobby secret");
        raw["items"].as_array_mut().unwrap().extend([duplicate, different_lobby]);
        let preview = mailbox_previews(&raw, expiry() - 1000);
        assert_eq!(preview.as_array().unwrap().len(), 2);
        assert_eq!(preview[0]["title"], "Fixture game");
        assert_eq!(preview[0]["senderXuid"], "88");
        assert!(preview[0]["expires"].as_u64().unwrap() > expiry());
        let visible = preview.to_string();
        for private in ["opaque", "another send", "second lobby secret", "ms-xbl-multiplayer"] { assert!(!visible.contains(private)); }
    }

    #[test]
    fn game_inbox_and_runtime_deliver_one_activation_in_either_order() {
        let now = Instant::now(); let wall = expiry() - 1000;
        let expired_at = expiry().to_string();
        for inbox_first in [true, false] {
            let mut inbox = Incoming::default();
            if inbox_first { inbox.offer_activity_inbox(&mailbox(), "42", "123", now, wall); }
            assert!(inbox.offer(&[OFFER_ID, URI, "A friend", &expired_at], "42", now, wall));
            inbox.offer_activity_inbox(&mailbox(), "42", "123", now, wall);
            let [row]: [Value; 1] = inbox.project().try_into().unwrap();
            let mut seq = 0;
            assert!(inbox.accept(row["id"].as_str().unwrap(), false, &mut seq));
            assert_eq!(inbox.consume(1)[2], URI);
            inbox.offer_activity_inbox(&mailbox(), "42", "123", now, wall);
            assert!(inbox.offer(&[OFFER_ID, URI, "A friend", &expired_at], "42", now, wall));
            assert!(inbox.project().is_empty());
            assert!(inbox.next(0).is_none());
            // A fresh send of the same lobby is still a duplicate during the
            // original invitation's lifetime. A different lobby is preserved.
            assert!(inbox.offer(&["11111111-2222-3333-4444-666666666666", URI, "A friend", &(expiry()+1000).to_string()], "42", now, wall));
            assert!(inbox.project().is_empty());
            let other_uri = URI.replace("opaque", "another");
            assert!(inbox.offer(&["11111111-2222-3333-4444-666666666666", &other_uri, "A friend", &(expiry()+1000).to_string()], "42", now, wall));
            assert_eq!(inbox.project().len(), 1);
        }
    }

    #[test]
    fn game_invite_notice_identity_survives_different_transport_and_launch() {
        let now = Instant::now();
        let wall = expiry() - 1000;
        let mut runtime = Incoming::for_launch(123, RecentAccepts::default());
        assert!(runtime.offer(&[OFFER_ID, URI, "Friend", &expiry().to_string()], "42", now, wall));
        let mut mailbox_launch = Incoming::for_launch(123, RecentAccepts::default());
        let mut replay = mailbox();
        replay["items"][0]["expiration"] = json!("2026-11-30T12:00:00.500Z");
        mailbox_launch.offer_activity_inbox(&replay, "42", "123", now, wall);
        assert_ne!(runtime.project()[0]["id"], mailbox_launch.project()[0]["id"]);
        assert_eq!(runtime.project()[0]["noticeId"], mailbox_launch.project()[0]["noticeId"]);

        let mut new_launch = Incoming::for_launch(123, RecentAccepts::default());
        replay["items"][0]["expiration"] = json!("2026-11-30T12:01:00Z");
        new_launch.offer_activity_inbox(&replay, "42", "123", now, wall);
        assert_ne!(runtime.project()[0]["noticeId"], new_launch.project()[0]["noticeId"]);
    }

    #[test]
    fn game_inbox_does_not_restore_accepted_invite_after_game_restart() {
        let now = Instant::now();
        let wall = expiry() - 1000;
        let expiration = expiry().to_string();
        let recent = RecentAccepts::default();
        let mut first = Incoming::for_launch(123, recent.clone());
        assert!(first.offer(&[OFFER_ID, URI, "Friend", &expiration], "42", now, wall));
        assert!(first.accept(OFFER_ID, false, &mut 0));
        assert_eq!(first.consume(1)[2], URI);
        drop(first);

        let mut restarted = Incoming::for_launch(123, recent.clone());
        let later = now + Duration::from_millis(100);
        let mut replay = mailbox();
        replay["items"][0]["expiration"] = json!("2026-11-30T12:00:00.500Z");
        restarted.offer_activity_inbox(&replay, "42", "123", later, wall + 100);
        assert!(!restarted.offer(&[OFFER_ID, URI, "Friend", &expiration], "42", later, wall + 100));
        assert!(restarted.project().is_empty());
        assert!(!restarted.accept(OFFER_ID, false, &mut 0));
        restarted.offer_activity_inbox(&replay, "42", "123", now + Duration::from_millis(1200), wall + 1200);
        assert!(restarted.project().is_empty());

        let mut other_title = Incoming::for_launch(124, recent.clone());
        assert!(other_title.offer(&[OFFER_ID, URI, "Friend", &expiration], "42", later, wall + 100));
        let mut other_receiver = Incoming::for_launch(123, recent);
        let other_uri = URI.replace("invitedUser=42", "invitedUser=43");
        assert!(other_receiver.offer(&[OFFER_ID, &other_uri, "Friend", &expiration], "43", later, wall + 100));

        let mut fresh = mailbox();
        fresh["items"][0]["id"] = json!("fresh event");
        fresh["items"][0]["expiration"] = json!("2026-11-30T12:01:00Z");
        restarted.offer_activity_inbox(&fresh, "42", "123", later, wall + 100);
        assert_eq!(restarted.project().len(), 1);
    }
}
