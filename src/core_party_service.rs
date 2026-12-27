//! Fixed private Party service calls through the existing hash-pinned SDK.
//! No UI, SDP, invitation handle or challenge is serialized to launcher IPC.
use crate::{core_account, core_party_signal::Identity, core_social};
use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine};
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(super) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Private diagnostic categories. No payload, identifier or OS error can be stored here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AllocationFailure {
    Timeout,
    RpcUnconfirmed,
    ReplyTooLarge,
    ReplyJson,
    ReplyEnvelope,
    ReplyDocument,
    ReplyMetadata,
    ReplyTransportEmpty,
    ReplyTransportField,
    TargetMismatch,
    SelfUnconfirmed,
}
impl AllocationFailure {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::RpcUnconfirmed => "rpc-unconfirmed",
            Self::ReplyTooLarge => "reply-too-large",
            Self::ReplyJson => "reply-json",
            Self::ReplyEnvelope => "reply-envelope",
            Self::ReplyDocument => "reply-document",
            Self::ReplyMetadata => "reply-metadata",
            Self::ReplyTransportEmpty => "reply-transport-empty",
            Self::ReplyTransportField => "reply-transport-field",
            Self::TargetMismatch => "target-mismatch",
            Self::SelfUnconfirmed => "self-unconfirmed",
        }
    }

    fn error(self, message: &'static str) -> io::Error {
        let kind = if self == Self::Timeout {
            io::ErrorKind::TimedOut
        } else {
            io::ErrorKind::InvalidData
        };
        io::Error::new(kind, RequestFailure(self, message))
    }

    pub(super) fn from_error(error: &io::Error) -> Option<Self> {
        error
            .get_ref()?
            .downcast_ref::<RequestFailure>()
            .map(|failure| failure.0)
    }
}

#[derive(Debug)]
struct RequestFailure(AllocationFailure, &'static str);
impl std::fmt::Display for RequestFailure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.1)
    }
}
impl std::error::Error for RequestFailure {}

fn bounded(value: &Value, cap: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= cap && !s.chars().any(char::is_control))
}
const MAX_REPLY: usize = 2 * 1024 * 1024;
const SDK_LIMIT: Duration = Duration::from_secs(47);
const TICK: Duration = Duration::from_millis(8);

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PartyId(String);
impl PartyId {
    pub(super) fn parse(value: &Value) -> Option<Self> {
        bounded(value, 128)
            .filter(|s| {
                s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            })
            .map(|s| Self(s.to_owned()))
    }
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
    pub(crate) fn selection(&self) -> String {
        // Only a UI correlation key, never an authorization capability. Core
        // resolves it against fresh server evidence for the exact account.
        let mut digest = Sha256::new();
        digest.update(b"nexus.active-party.v1\0");
        digest.update(self.0.as_bytes());
        format!("{:x}", digest.finalize())
    }
}

pub(crate) fn valid_selection(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn active_ids(result: &Value) -> io::Result<Vec<PartyId>> {
    let error = || invalid("Xbox returned an invalid active Party list");
    let items = result["ids"]
        .as_array()
        .filter(|ids| ids.len() <= 16)
        .ok_or_else(error)?;
    let mut seen = HashSet::new();
    items
        .iter()
        .map(|item| {
            let id = PartyId::parse(item).ok_or_else(error)?;
            if !seen.insert(id.0.clone()) {
                return Err(error());
            }
            Ok(id)
        })
        .collect()
}
fn existing_selection(ids: Vec<PartyId>, key: &str) -> io::Result<PartyId> {
    if !valid_selection(key) {
        return Err(invalid("Choose a current Xbox Party"));
    }
    ids.into_iter()
        .find(|id| id.selection() == key)
        .ok_or_else(|| invalid("That Xbox Party is no longer active on this account"))
}

// Account lists are discovery hints, not proof of current membership. Only
// a complete matching roster can disprove membership. An unavailable or
// malformed read must not silently turn into either membership or absence.
pub(super) fn confirmed_memberships(
    ids: Vec<PartyId>,
    own: &str,
    mut details: impl FnMut(&PartyId) -> io::Result<Value>,
) -> io::Result<Vec<PartyId>> {
    if !core_social::xuid(own) {
        return Err(invalid("Invalid Xbox player"));
    }
    let mut confirmed = Vec::new();
    for id in ids {
        // Voice transport is not membership evidence. A valid cross-device
        // roster may have no local WebRTC answer or an empty one.
        let doc = Document::parse_reply(&details(&id)?, true)?;
        if doc.id != id {
            return Err(invalid("Xbox returned a different Party"));
        }
        if doc.has_member(own) {
            confirmed.push(id);
        }
    }
    Ok(confirmed)
}

fn check_invitation_membership(
    active: &Value,
    xuid: &str,
    details: impl FnMut(&PartyId) -> io::Result<Value>,
) -> io::Result<()> {
    if !confirmed_memberships(active_ids(active)?, xuid, details)?.is_empty() {
        return Err(invalid(
            "Leave the current Xbox Party before accepting an invitation",
        ));
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Member {
    pub(crate) xuid: String,
    pub(crate) role: Option<String>,
}
pub(crate) struct Document {
    pub(crate) id: PartyId,
    pub(crate) owner: Option<String>,
    pub(crate) members: Vec<Member>,
    pub(crate) change: Option<u64>,
    pub(crate) answer: Option<String>,
    /// Explicit-empty transport from Create, Accept or a scoped read.
    pub(crate) empty_setup_transport: bool,
}
impl Document {
    fn parse(value: &Value) -> io::Result<Self> {
        Self::parse_reply(value, false)
    }

    pub(crate) fn parse_pending_setup(value: &Value) -> io::Result<Self> {
        Self::parse_reply(value, true)
    }

    fn parse_reply(value: &Value, allow_empty_setup: bool) -> io::Result<Self> {
        let error =
            || AllocationFailure::ReplyDocument.error("Xbox returned an invalid Party document");
        let id = PartyId::parse(&value["id"]).ok_or_else(error)?;
        let rows = value["members"]
            .as_array()
            .filter(|xs| xs.len() <= 128)
            .ok_or_else(error)?;
        let mut ids = HashSet::new();
        let mut members = Vec::with_capacity(rows.len());
        for row in rows {
            let xuid = row["xuid"]
                .as_str()
                .filter(|s| core_social::xuid(s) && ids.insert(*s))
                .ok_or_else(error)?
                .into();
            let role = nullable(&row["role"], AllocationFailure::ReplyMetadata, |v| {
                bounded(v, 64).map(str::to_owned)
            })?;
            members.push(Member { xuid, role });
        }
        let owner = nullable(&value["owner"], AllocationFailure::ReplyMetadata, |v| {
            v.as_str()
                .filter(|s| core_social::xuid(s))
                .map(str::to_owned)
        })?;
        let change = nullable(
            &value["changeNumber"],
            AllocationFailure::ReplyMetadata,
            |v| v.as_u64().filter(|n| *n <= 9_007_199_254_740_991),
        )?;
        let transport = &value["transportResponse"];
        let empty = transport.as_str() == Some("");
        let empty_setup_transport = allow_empty_setup && empty;
        let answer = if empty_setup_transport {
            None
        } else {
            let category = if empty {
                AllocationFailure::ReplyTransportEmpty
            } else {
                AllocationFailure::ReplyTransportField
            };
            nullable(transport, category, |v| {
                v.as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 128 * 1024)
                    .map(str::to_owned)
            })?
        };
        Ok(Self {
            id,
            owner,
            members,
            change,
            answer,
            empty_setup_transport,
        })
    }
    pub(crate) fn has_member(&self, xuid: &str) -> bool {
        self.members.iter().any(|row| row.xuid == xuid)
    }
}
fn nullable<T>(
    v: &Value,
    category: AllocationFailure,
    f: impl FnOnce(&Value) -> Option<T>,
) -> io::Result<Option<T>> {
    if v.is_null() {
        Ok(None)
    } else {
        f(v).map(Some)
            .ok_or_else(|| category.error("Xbox returned an invalid Party value"))
    }
}

fn create_fields(offer: &str, identity: &Identity) -> io::Result<Value> {
    if !offer.starts_with("v=0\r\n")
        || offer.len() > 100 * 1024
        || offer.contains('\0')
        || !offer.is_ascii()
    {
        return Err(invalid("Invalid local Party offer"));
    }
    let mut random = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let reference = format!("{}.0", STANDARD_NO_PAD.encode(random));
    let offer =
        json!({"messageType":"transportConnectionRequestMessage", "sdp":offer,"cv":reference,
        "configuration":{"control":{"minVersion":1,"maxVersion":1}}})
        .to_string();
    Ok(
        json!({"connectionId":identity.connection_id,"serverNonce":identity.server_nonce,"offer":offer}),
    )
}
fn envelope(bytes: &[u8], owner: &str, operation: &str) -> io::Result<Value> {
    let message = "The SDK returned a different Xbox account or Party operation";
    let mut v: Value =
        serde_json::from_slice(bytes).map_err(|_| AllocationFailure::ReplyJson.error(message))?;
    if v["schema"] != 1
        || v["kind"] != "party"
        || v["account"] != owner
        || v["operation"] != operation
        || !v["result"].is_object()
    {
        return Err(AllocationFailure::ReplyEnvelope.error(message));
    }
    Ok(v["result"].take())
}

fn join_document(reply: &Value, id: &PartyId) -> io::Result<Document> {
    let doc = Document::parse(reply)?;
    if doc.id != *id {
        return Err(AllocationFailure::TargetMismatch.error("Xbox returned a different Party"));
    }
    Ok(doc)
}

// Older backends return only a Party document. Newer ones may also
// explicitly report a dead handle before attempting the membership PUT.
fn accepted_document(reply: &Value) -> io::Result<Option<Document>> {
    if reply == &json!({"inviteGone":true}) { return Ok(None); }
    Document::parse_pending_setup(reply).map(Some)
}

fn live_document(reply: &Value, id: &PartyId) -> io::Result<Option<Document>> {
    if reply == &json!({"partyGone":true,"id":id.as_str()}) { return Ok(None); }
    let doc = Document::parse_pending_setup(reply)?;
    if doc.id != *id { return Err(invalid("Xbox returned a different Party")); }
    Ok(Some(doc))
}
fn accept_selection(
    bytes: &[u8],
    owner: &str,
    xuid: &str,
    key: &str,
    now: i64,
) -> io::Result<core_social::PartyInvite> {
    let error = || invalid("That Xbox Party invitation is no longer available");
    let value: Value = serde_json::from_slice(bytes).map_err(|_| error())?;
    if value["schema"] != 1 || value["kind"] != "invites" || value["account"] != owner {
        return Err(error());
    }
    core_social::party_invites(&value, now, Some(xuid))?
        .into_iter()
        .find(|row| row.selection == key)
        .ok_or_else(error)
}
fn inviteable_friend(bytes: &[u8], owner: &str, peer: &str) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    value["schema"] == 1
        && value["kind"] == "people"
        && value["operation"] == "relationship"
        && value["account"] == owner
        && value["result"]["xuid"] == peer
        && value["result"]["isFriend"] == true
        && value["result"]["blocked"] == false
}
fn cancelled() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "Xbox Party operation was cancelled",
    )
}
fn check(deadline: Instant, stop: &impl Fn() -> bool) -> io::Result<()> {
    if stop() {
        return Err(cancelled());
    }
    if Instant::now() >= deadline {
        return Err(AllocationFailure::Timeout.error("Xbox Party request timed out"));
    }
    Ok(())
}

fn exchange(
    command: &mut Command,
    input: &[u8],
    deadline: Instant,
    stop: impl Fn() -> bool,
) -> io::Result<Vec<u8>> {
    check(deadline, &stop)?;
    let failure = || {
        AllocationFailure::RpcUnconfirmed.error("The pinned SDK did not confirm the Party request")
    };
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| failure())?;
    let result = (|| {
        let mut stdin = child.stdin.take().ok_or_else(failure)?;
        let mut stdout = child.stdout.take().ok_or_else(failure)?;
        for fd in [stdin.as_raw_fd(), stdout.as_raw_fd()] {
            fcntl(fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).map_err(|_| failure())?;
        }
        let mut written = 0;
        // The fixed CLI reads its bounded request until EOF before producing any output.
        while written < input.len() {
            check(deadline, &stop)?;
            match stdin.write(&input[written..]) {
                Ok(n) if n > 0 => written += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(TICK),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                _ => return Err(failure()),
            }
        }
        drop(stdin);
        let mut out = Vec::new();
        let mut buffer = [0; 8192];
        let mut eof = false;
        loop {
            check(deadline, &stop)?;
            if !eof {
                match stdout.read(&mut buffer) {
                    Ok(0) => eof = true,
                    Ok(n) if out.len() + n <= MAX_REPLY => {
                        out.extend_from_slice(&buffer[..n]);
                        continue;
                    }
                    Ok(_) => {
                        return Err(AllocationFailure::ReplyTooLarge
                            .error("The SDK Party reply was too large"))
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        ()
                    }
                    Err(_) => return Err(failure()),
                }
            }
            if let Some(status) = child.try_wait().map_err(|_| failure())? {
                if !status.success() {
                    return Err(failure());
                }
                if eof {
                    return Ok(out);
                }
            }
            thread::sleep(TICK);
        }
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    result
}

pub(crate) struct Service {
    profile: PathBuf,
    owner: String,
    cli: File,
}
impl Service {
    pub(crate) fn new(profile: &Path, owner: &str) -> io::Result<Self> {
        if owner.is_empty()
            || owner.len() > 128
            || owner.trim() != owner
            || owner.chars().any(char::is_control)
        {
            return Err(invalid("Invalid Xbox Party account scope"));
        }
        let cli = core_account::cli(fs::metadata("/proc/self")?.uid())?;
        Ok(Self {
            profile: profile.to_owned(),
            owner: owner.into(),
            cli,
        })
    }
    fn request(
        &self,
        operation: &str,
        mut fields: Value,
        limit: Duration,
        stop: impl Fn() -> bool,
    ) -> io::Result<Value> {
        fields["operation"] = operation.into();
        fields["account"] = self.owner.as_str().into();
        let input = fields.to_string();
        if input.len() > 160 * 1024 {
            return Err(invalid("Xbox Party request is too large"));
        }
        let mut child = core_account::portable_command(&self.profile, &self.cli);
        child.args(["native-social", "party"]);
        let bytes = exchange(
            &mut child,
            input.as_bytes(),
            Instant::now() + limit.min(SDK_LIMIT),
            stop,
        )?;
        envelope(&bytes, &self.owner, operation)
    }
    pub(crate) fn create(
        &self,
        offer: &str,
        identity: &Identity,
        revoked: impl Fn() -> bool,
    ) -> io::Result<Document> {
        Document::parse_pending_setup(&self.request(
            "create",
            create_fields(offer, identity)?,
            SDK_LIMIT,
            revoked,
        )?)
    }
    pub(crate) fn invitation(
        &self,
        key: &str,
        xuid: &str,
        stop: impl Fn() -> bool,
    ) -> io::Result<core_social::PartyInvite> {
        if !valid_selection(key) || !core_social::xuid(xuid) {
            return Err(invalid("Choose a current Xbox Party invitation"));
        }
        let active = self.request("active", json!({}), Duration::from_secs(8), &stop)?;
        // The notification socket already bound this XUID to the account.
        let deadline = Instant::now() + Duration::from_secs(8);
        check_invitation_membership(&active, xuid, |id| {
            check(deadline, &stop)?;
            self.request("get", json!({"partyId":id.as_str()}),
                deadline.saturating_duration_since(Instant::now()), &stop)
        })?;
        let mut child = core_account::portable_command(&self.profile, &self.cli);
        child.args(["native-social", "invites"]);
        let bytes = exchange(
            &mut child,
            b"",
            Instant::now() + Duration::from_secs(8),
            stop,
        )?;
        accept_selection(
            &bytes,
            &self.owner,
            xuid,
            key,
            chrono::Utc::now().timestamp_millis(),
        )
    }
    pub(crate) fn accept(
        &self,
        invite: &core_social::PartyInvite,
        offer: &str,
        identity: &Identity,
        revoked: impl Fn() -> bool,
    ) -> io::Result<Option<Document>> {
        if invite.expires <= chrono::Utc::now().timestamp_millis() {
            return Ok(None);
        }
        let mut fields = create_fields(offer, identity)?;
        fields["inviteId"] = invite.handle.as_str().into();
        fields["inviteExpiresAt"] = invite.expires.into();
        fields["expectedPlayer"] = identity.xuid.as_str().into();
        accepted_document(&self.request(
            "accept-invite",
            fields,
            SDK_LIMIT,
            revoked,
        )?)
    }
    pub(crate) fn invite(
        &self,
        id: &PartyId,
        peer: &str,
        stop: impl Fn() -> bool,
    ) -> io::Result<()> {
        if !core_social::xuid(peer) {
            return Err(invalid("Choose an Xbox friend"));
        }
        let mut child = core_account::portable_command(&self.profile, &self.cli);
        child.args(["native-social", "people"]);
        let input =
            json!({"operation":"relationship","account":self.owner,"xuid":peer}).to_string();
        let bytes = exchange(
            &mut child,
            input.as_bytes(),
            Instant::now() + Duration::from_secs(8),
            &stop,
        )?;
        if !inviteable_friend(&bytes, &self.owner, peer) {
            return Err(invalid(
                "The selected player is not a confirmed Xbox friend",
            ));
        }
        let result = self.request(
            "invite",
            json!({"partyId":id.as_str(),"xuid":peer}),
            Duration::from_secs(8),
            stop,
        )?;
        if result["success"] != true {
            return Err(invalid("Xbox did not confirm the Party invitation"));
        }
        Ok(())
    }
    pub(crate) fn memberships(&self, ids: Vec<PartyId>, stop: impl Fn() -> bool) -> io::Result<Vec<PartyId>> {
        if ids.is_empty() {
            return Ok(ids);
        }
        self.memberships_with_player(ids, stop).map(|(ids, _)| ids)
    }
    fn memberships_with_player(&self, ids: Vec<PartyId>, stop: impl Fn() -> bool) -> io::Result<(Vec<PartyId>, String)> {
        // One deadline for the entire lookup, not one timeout per candidate.
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut child = core_account::portable_command(&self.profile, &self.cli);
        child.args(["native-social", "profile", "me"]);
        let bytes = exchange(&mut child, b"", deadline, &stop)?;
        let own = core_social::party_self_xuid(&bytes, &self.owner)?;
        let verified = confirmed_memberships(ids, &own, |id| {
            check(deadline, &stop)?;
            self.request("get", json!({"partyId":id.as_str()}),
                deadline.saturating_duration_since(Instant::now()), &stop)
        })?;
        Ok((verified, own))
    }

    pub(crate) fn existing(&self, key: &str, stop: impl Fn() -> bool) -> io::Result<PartyId> {
        self.existing_with_player(key, stop).map(|(id, _)| id)
    }
    pub(crate) fn existing_with_player(&self, key: &str, stop: impl Fn() -> bool) -> io::Result<(PartyId, String)> {
        if !valid_selection(key) {
            return Err(invalid("Choose a current Xbox Party"));
        }
        let result = self.request("active", json!({}), Duration::from_secs(8), &stop)?;
        let candidate = existing_selection(active_ids(&result)?, key)?;
        // Both explicit Connect and Leave must recheck the selected Party,
        // even if the earlier overview contained a valid membership.
        let (verified, own) = self.memberships_with_player(vec![candidate], stop)?;
        Ok((existing_selection(verified, key)?, own))
    }
    pub(crate) fn join(
        &self,
        id: &PartyId,
        offer: &str,
        identity: &Identity,
        revoked: impl Fn() -> bool,
    ) -> io::Result<Document> {
        let mut fields = create_fields(offer, identity)?;
        fields["partyId"] = id.as_str().into();
        join_document(&self.request("join", fields, SDK_LIMIT, revoked)?, id)
    }
    pub(crate) fn get(
        &self,
        id: &PartyId,
        limit: Duration,
        stop: impl Fn() -> bool,
    ) -> io::Result<Document> {
        self.get_document(id, limit, stop, Document::parse)
    }

    pub(crate) fn live_roster(&self, id: &PartyId, own: &str, stop: impl Fn() -> bool) -> io::Result<Option<Document>> {
        let fields = json!({"partyId":id.as_str(),"liveRoster":true,"expectedPlayer":own});
        live_document(&self.request("get", fields, Duration::from_secs(8), stop)?, id)
    }

    /// Read only the Party identified by the original verified Create or Accept reply.
    pub(crate) fn get_pending_setup(
        &self,
        id: &PartyId,
        limit: Duration,
        stop: impl Fn() -> bool,
    ) -> io::Result<Document> {
        self.get_document(id, limit, stop, Document::parse_pending_setup)
    }

    fn get_document(
        &self,
        id: &PartyId,
        limit: Duration,
        stop: impl Fn() -> bool,
        parse: fn(&Value) -> io::Result<Document>,
    ) -> io::Result<Document> {
        let doc = parse(&self.request("get", json!({"partyId":id.as_str()}), limit, stop)?)?;
        if doc.id != *id {
            return Err(invalid("Xbox returned a different Party"));
        }
        Ok(doc)
    }
    pub(crate) fn voice_allowed(&self, xuid: &str, stop: impl Fn() -> bool) -> io::Result<bool> {
        if !core_social::xuid(xuid) {
            return Err(invalid("Invalid Xbox voice-policy player"));
        }
        let reply = self.request(
            "voice-policy",
            json!({"xuid":xuid}),
            Duration::from_secs(8),
            stop,
        )?;
        reply["isAllowed"]
            .as_bool()
            .ok_or_else(|| invalid("Xbox did not confirm the voice policy"))
    }
    pub(crate) fn leave(&self, id: &PartyId, revoked: impl Fn() -> bool) -> io::Result<()> {
        let reply = self.request("leave", json!({"partyId":id.as_str()}), SDK_LIMIT, revoked)?;
        if reply["success"] != true {
            return Err(invalid("Xbox did not confirm leaving the Party"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn party_live_roster_requires_matching_gone_or_complete_document() {
        let id = PartyId::parse(&json!("here")).unwrap();
        assert!(live_document(&json!({"id":"here","partyGone":true}), &id).unwrap().is_none());
        for bad in [json!({"id":"there","partyGone":true}),json!({"id":"here"}),
                    json!({"id":"there","members":[]}), json!({"id":"here","members":[{}]})] {
            assert!(live_document(&bad,&id).is_err());
        }
        assert!(live_document(&json!({"id":"here","members":[],"transportResponse":""}),&id).unwrap().unwrap().members.is_empty());
    }

    #[test]
    fn party_invitation_only_explicit_gone_is_terminal_without_membership() {
        assert!(accepted_document(&json!({"inviteGone":true})).unwrap().is_none());
        for bad in [json!({}), json!({"inviteGone":false}), json!({"inviteGone":true,"error":"timeout"})] {
            assert!(accepted_document(&bad).is_err());
        }
        let accepted = json!({"id":"here","members":[{"xuid":"42"}],"transportResponse":""});
        assert!(accepted_document(&accepted).unwrap().unwrap().has_member("42"));
    }

    #[test]
    fn party_invitation_allows_only_disproved_stale_membership_before_valid_selection() {
        let inbox = json!({"schema":1,"kind":"invites","account":"player","recipient":"42","items":[
            {"id":"notice","kind":"party","gamertag":"Friend","sender":"43","handle":"server-handle","handleType":"mpsd","expiration":"2030-01-01T00:00:00Z"}
        ]});
        let key = core_social::party_invites(&inbox, 0, Some("42")).unwrap()[0].selection.clone();
        let resolve = |doc: Option<Value>| {
            check_invitation_membership(&json!({"ids":["ended"]}), "42", |id| {
                assert_eq!(id.as_str(), "ended");
                doc.clone().ok_or_else(|| invalid("fixture read failed"))
            })?;
            accept_selection(inbox.to_string().as_bytes(), "player", "42", &key, 0)
        };
        let stale = json!({"id":"ended","members":[{"xuid":"43"}]});
        assert_eq!(resolve(Some(stale)).unwrap().handle.as_str(), "server-handle");
        assert!(resolve(Some(json!({"id":"ended","members":[{"xuid":"42"}]}))).is_err());
        assert!(resolve(Some(json!({"id":"different","members":[{"xuid":"43"}]}))).is_err());
        assert!(resolve(Some(json!({"id":"ended"}))).is_err());
        assert!(resolve(None).is_err());
        assert!(check_invitation_membership(&json!({"ids":[]}), "42", |_| panic!("empty index")).is_ok());
    }

    #[test]
    fn party_invitation_revalidates_account_recipient_expiry_and_the_same_private_handle() {
        let mut inbox = json!({"schema":1,"kind":"invites","account":"player","recipient":"42","items":[
            {"id":"notice","kind":"party","gamertag":"Friend","sender":"43","handle":"server-handle","handleType":"mpsd","expiration":"2030-01-01T00:00:00Z"}
        ]});
        let key = core_social::party_invites(&inbox, 0, Some("42")).unwrap()[0]
            .selection
            .clone();
        let pick = |v: &Value, owner, recipient, now| {
            accept_selection(v.to_string().as_bytes(), owner, recipient, &key, now)
        };
        assert_eq!(
            pick(&inbox, "player", "42", 0).unwrap().handle.as_str(),
            "server-handle"
        );
        assert!(pick(&inbox, "other", "42", 0).is_err());
        assert!(pick(&inbox, "player", "44", 0).is_err());
        assert!(pick(&inbox, "player", "42", i64::MAX).is_err());
        inbox["items"][0]["handle"] = "new-server-handle".into();
        assert!(pick(&inbox, "player", "42", 0).is_err());
        inbox["items"][0]["kind"] = "game".into();
        assert!(pick(&inbox, "player", "42", 0).is_err());
    }

    #[test]
    fn party_invite_dispatch_checks_relationship_then_sends_exact_party_and_peer() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("portable-sdk/sdk/home");
        fs::create_dir_all(&home).unwrap();
        let fixture = tmp.path().join("offline-cli");
        fs::write(&fixture, r#"#!/bin/sh
set -eu
test "$5" = native-social
IFS= read -r request || :
printf '%s\n' "$request" >> "$HOME/requests"
case "$6" in
  people) case "$request" in
            *'"target":'*) exit 1 ;;
            *'"xuid":"43"'*|*'"xuid":"44"'*) ;;
            *) exit 1 ;;
          esac
          printf '%s' '{"schema":1,"kind":"people","operation":"relationship","account":"fixture","result":{"xuid":"43","isFriend":true,"blocked":false}}' ;;
  party) test -f "$HOME/allow" && success=true || success=false
         printf '{"schema":1,"kind":"party","operation":"invite","account":"fixture","result":{"success":%s}}' "$success" ;;
  *) exit 1 ;;
esac
"#).unwrap();
        fs::set_permissions(&fixture, fs::Permissions::from_mode(0o700)).unwrap();
        let cli = File::open(fixture).unwrap();
        // The script interpreter must reopen this test-only descriptor after exec.
        fcntl(cli.as_raw_fd(), FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty())).unwrap();
        let service = Service { profile: tmp.path().into(), owner: "fixture".into(), cli };
        let id = PartyId("fixture-party".into());
        let log = home.join("requests");
        assert!(service.invite(&id,"me",||false).is_err());
        assert!(service.invite(&id,"43",||true).is_err());
        assert!(!log.exists());
        assert!(service.invite(&id,"44",||false).is_err());
        assert_eq!(fs::read_to_string(&log).unwrap().lines().count(),1);
        assert!(service.invite(&id,"43",||false).is_err());
        fs::write(home.join("allow"),b"").unwrap();
        service.invite(&id,"43",||false).unwrap();
        let calls: Vec<Value> = fs::read_to_string(log).unwrap().lines().map(|line|serde_json::from_str(line).unwrap()).collect();
        assert_eq!(calls[0],json!({"account":"fixture","operation":"relationship","xuid":"44"}));
        let relationship = json!({"account":"fixture","operation":"relationship","xuid":"43"});
        let invite = json!({"account":"fixture","operation":"invite","partyId":"fixture-party","xuid":"43"});
        assert_eq!(&calls[1..], &[relationship.clone(),invite.clone(),relationship,invite]);
    }

    #[test]
    fn party_invite_requires_confirmed_friendship_and_same_account_on_the_sdk_reply() {
        let mut reply = json!({"schema":1,"kind":"people","account":"player","operation":"relationship","result":{"xuid":"43","isFriend":true,"blocked":false}});
        let check =
            |r: &Value, owner, peer| inviteable_friend(r.to_string().as_bytes(), owner, peer);
        assert!(check(&reply, "player", "43"));
        assert!(!check(&reply, "other", "43"));
        assert!(!check(&reply, "player", "44"));
        reply["result"]["blocked"] = true.into();
        assert!(!check(&reply, "player", "43"));
        reply["result"]["blocked"] = false.into();
        reply["result"]["isFriend"] = false.into();
        assert!(!check(&reply, "player", "43"));
    }

    #[test]
    fn party_existing_action_rechecks_self_on_exact_selected_roster() {
        let current = || active_ids(&json!({"ids":["same-party"]})).unwrap();
        let key = current()[0].selection();
        let resolve = |doc: Value| {
            let candidate = existing_selection(current(), &key)?;
            let verified = confirmed_memberships(vec![candidate], "42", |_| Ok(doc.clone()))?;
            existing_selection(verified, &key)
        };
        assert!(resolve(json!({"id":"same-party","members":[{"xuid":"42"}],"transportResponse":""})).is_ok());
        for doc in [json!({"id":"same-party","members":[{"xuid":"43"}]}),
            json!({"id":"other-party","members":[{"xuid":"42"}]}),
            json!({"id":"same-party","members":[]}), json!({"id":"same-party"}),
            json!({"id":"same-party","members":[{"xuid":"42"},{"xuid":"42"}]})] {
            assert!(resolve(doc).is_err());
        }
    }

    #[test]
    fn party_existing_selection_resolves_only_the_exact_id_on_the_fresh_active_list() {
        let old = active_ids(&json!({"ids":["same-party","left-party"]})).unwrap();
        let (same, stale) = (old[0].selection(), old[1].selection());
        let current = active_ids(&json!({"ids":["new-party","same-party"]})).unwrap();
        assert_eq!(
            existing_selection(current.clone(), &same).unwrap().as_str(),
            "same-party"
        );
        assert!(existing_selection(current.clone(), &stale).is_err());
        assert!(
            existing_selection(current, "same-party").is_err(),
            "a backend ID is not a UI selection"
        );
        assert!(active_ids(&json!({"ids":["same-party","same-party"]})).is_err());
        assert!(active_ids(&json!({"ids":["../same-party"]})).is_err());
    }

    #[test]
    fn party_service_validates_the_real_sdk_envelope_and_retains_no_foreign_fields() {
        let value = json!({"schema":1,"kind":"party","account":"player","operation":"create","result":{
            "id":"new-session","owner":"42","members":[{"xuid":"42","role":"owner","token":"inert"}],
            "changeNumber":1,"transportResponse":null}});
        let check = |v: &Value, owner, op| envelope(v.to_string().as_bytes(), owner, op);
        let doc = Document::parse(&check(&value, "player", "create").unwrap()).unwrap();
        assert_eq!(doc.id.as_str(), "new-session");
        assert!(doc.has_member("42") && !doc.has_member("43"));
        assert_eq!(doc.members[0].role.as_deref(), Some("owner"));
        assert!(check(&value, "another-player", "create").is_err());
        assert!(check(&value, "player", "leave").is_err());
        let mut duplicate = value.clone();
        duplicate["result"]["members"]
            .as_array_mut()
            .unwrap()
            .push(json!({"xuid":"42"}));
        assert!(Document::parse(&check(&duplicate, "player", "create").unwrap()).is_err());
        let fields = create_fields(
            "v=0\r\ns=-\r\n",
            &Identity {
                xuid: "42".into(),
                connection_id: "connection".into(),
                server_nonce: "nonce".into(),
            },
        )
        .unwrap();
        let offer: Value = serde_json::from_str(fields["offer"].as_str().unwrap()).unwrap();
        assert_eq!(fields["connectionId"], "connection");
        assert_eq!(fields["serverNonce"], "nonce");
        assert_eq!(offer["messageType"], "transportConnectionRequestMessage");
        assert_eq!(
            offer["configuration"]["control"],
            json!({"minVersion":1,"maxVersion":1})
        );
        assert!(offer["cv"].as_str().unwrap().ends_with(".0"));
    }

    #[test]
    fn party_service_writes_private_input_to_an_owned_child_and_rejects_unconfirmed_exit() {
        let input =
            json!({"operation":"leave","account":"fixture-player","partyId":"fixture-owned"})
                .to_string();
        // Child returns exactly what it got on stdin; no profile, SDK, shell interpolation or network.
        let command = || {
            let mut cmd = Command::new("/bin/sh");
            cmd.env_clear().args(["-c", "exec /bin/cat"]);
            cmd
        };
        let deadline = || Instant::now() + Duration::from_secs(2);
        let output = exchange(&mut command(), input.as_bytes(), deadline(), || false).unwrap();
        assert_eq!(output, input.as_bytes());
        assert_eq!(
            exchange(&mut command(), input.as_bytes(), deadline(), || true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        let timeout = exchange(&mut command(), b"", Instant::now(), || false).unwrap_err();
        assert_eq!(
            AllocationFailure::from_error(&timeout),
            Some(AllocationFailure::Timeout)
        );
        let interrupted = exchange(&mut command(), b"", Instant::now(), || true).unwrap_err();
        assert_eq!(AllocationFailure::from_error(&interrupted), None);
        let mut uncertain = Command::new("/bin/sh");
        uncertain
            .env_clear()
            .args(["-c", "/bin/cat; echo PRIVATE-STDERR >&2; exit 1"]);
        let error = exchange(&mut uncertain, input.as_bytes(), deadline(), || false).unwrap_err();
        assert_eq!(
            AllocationFailure::from_error(&error),
            Some(AllocationFailure::RpcUnconfirmed)
        );
        assert_eq!(
            error.to_string(),
            "The pinned SDK did not confirm the Party request"
        );
    }

    #[test]
    fn party_join_classifies_invalid_envelope_document_and_wrong_target_without_payload() {
        let target = PartyId::parse(&json!("selected-party")).unwrap();
        let reply = |bytes: &[u8]| {
            envelope(bytes, "fixture-owner", "join")
                .and_then(|value| join_document(&value, &target))
        };
        let code =
            |result: io::Result<Document>| AllocationFailure::from_error(&result.err().unwrap());
        assert_eq!(
            code(reply(b"not JSON PRIVATE-SDP")),
            Some(AllocationFailure::ReplyJson)
        );
        let mut wire = json!({"schema":1,"kind":"party","account":"fixture-owner","operation":"join",
            "result":{"id":"other-party","members":[]}});
        let parse = |value: &Value| reply(value.to_string().as_bytes());
        assert_eq!(code(parse(&wire)), Some(AllocationFailure::TargetMismatch));
        wire["result"]["id"] = "selected-party".into();
        wire["account"] = "different-fixture".into();
        assert_eq!(code(parse(&wire)), Some(AllocationFailure::ReplyEnvelope));
        wire["account"] = "fixture-owner".into();
        wire["result"]["members"] = json!([{"xuid":"42"},{"xuid":"42"}]);
        assert_eq!(code(parse(&wire)), Some(AllocationFailure::ReplyDocument));
        wire["result"]["members"] = json!([{"xuid":"42","role":42}]);
        assert_eq!(code(parse(&wire)), Some(AllocationFailure::ReplyMetadata));
        wire["result"]["members"][0]["role"] = Value::Null;
        assert!(parse(&wire).unwrap().has_member("42"));
    }

    #[test]
    fn party_allocation_sdk_v024_accept_and_join_contract_preserves_null_as_pending() {
        use AllocationFailure::{ReplyMetadata, ReplyTransportEmpty, ReplyTransportField};
        let target = PartyId::parse(&json!("selected-party")).unwrap();
        // Shape of the public v0.2.24 projector, with wholly synthetic values.
        for operation in ["accept-invite", "join"] {
            let mut wire = json!({"schema":1,"kind":"party","account":"fixture-owner","operation":operation,
                "result":{"id":"selected-party","owner":"43","members":[{"xuid":"42","role":null},
                    {"xuid":"43","role":"owner"}],"changeNumber":17,"transportResponse":null,"joinability":"inviteOnly"}});
            let parse = |value: &Value| {
                let result = envelope(value.to_string().as_bytes(), "fixture-owner", operation)?;
                if operation == "join" {
                    join_document(&result, &target)
                } else {
                    Document::parse_pending_setup(&result)
                }
            };
            let category =
                |value: &Value| AllocationFailure::from_error(&parse(value).err().unwrap());
            let doc = parse(&wire).unwrap();
            assert!(doc.id == target && doc.has_member("42"));
            assert_eq!(doc.owner.as_deref(), Some("43"));
            assert_eq!(doc.change, Some(17));
            assert!(
                doc.answer.is_none(),
                "Null enters the existing exact-Party read path"
            );

            wire["result"]["transportResponse"] = "".into();
            if operation == "join" {
                assert_eq!(category(&wire), Some(ReplyTransportEmpty));
            } else {
                let pending = parse(&wire).unwrap();
                assert!(pending.empty_setup_transport && pending.answer.is_none());
            }
            wire["result"]["transportResponse"] = json!({"not":"a string"});
            assert_eq!(category(&wire), Some(ReplyTransportField));
            wire["result"]["transportResponse"] = "X".repeat(128 * 1024 + 1).into();
            assert_eq!(category(&wire), Some(ReplyTransportField));
            wire["result"]["transportResponse"] = "synthetic nonempty answer".into();
            assert_eq!(
                parse(&wire).unwrap().answer.as_deref(),
                Some("synthetic nonempty answer")
            );
            wire["result"]["members"][0]["role"] = "".into();
            assert_eq!(category(&wire), Some(ReplyMetadata));
            wire["result"]["members"][0]["role"] = Value::Null;
            wire["result"]["changeNumber"] = 9_007_199_254_740_992_u64.into();
            assert_eq!(category(&wire), Some(ReplyMetadata));
        }
    }

    #[test]
    fn party_exchange_distinguishes_oversized_reply_before_json_decoding() {
        let mut child = Command::new("/usr/bin/head");
        child
            .env_clear()
            .arg("-c")
            .arg((MAX_REPLY + 1).to_string())
            .arg("/dev/zero");
        let error = exchange(
            &mut child,
            b"",
            Instant::now() + Duration::from_secs(5),
            || false,
        )
        .unwrap_err();
        assert_eq!(
            AllocationFailure::from_error(&error),
            Some(AllocationFailure::ReplyTooLarge)
        );
    }

    #[test]
    fn party_create_exact_empty_transport_is_pending_only_on_bound_reply() {
        let mut wire=json!({"schema":1,"kind":"party","operation":"create","account":"player",
            "result":{"id":"party","owner":"42","members":[{"xuid":"42"}],"transportResponse":""}});
        let parse=|wire:&Value| Document::parse_pending_setup(&envelope(
            wire.to_string().as_bytes(),"player","create")?);
        let strict=Document::parse(&wire["result"]).err().unwrap();
        assert_eq!(AllocationFailure::from_error(&strict),Some(AllocationFailure::ReplyTransportEmpty));
        assert!(parse(&wire).unwrap().empty_setup_transport);
        for (field,wrong) in [("account","other"),("operation","join"),("kind","invites")] {
            let mut mismatch=wire.clone(); mismatch[field]=wrong.into(); assert!(parse(&mismatch).is_err());
        }
        wire["result"]["transportResponse"]=Value::Null;
        assert!(!parse(&wire).unwrap().empty_setup_transport);
        wire["result"].as_object_mut().unwrap().remove("transportResponse");
        assert!(!parse(&wire).unwrap().empty_setup_transport);
        wire["result"]["transportResponse"]=json!({});
        assert!(parse(&wire).is_err());
    }

    #[test]
    fn party_accept_pending_exact_empty_is_distinct_from_null_and_other_invalid_fields() {
        let fresh = |field: Value| {
            json!({"id":"selected-party","owner":"43","members":[{"xuid":"42"},{"xuid":"43"}],
            "changeNumber":17,"transportResponse":field})
        };
        let explicit = fresh(json!(""));
        let doc = Document::parse_pending_setup(&explicit).unwrap();
        assert!(doc.empty_setup_transport && doc.answer.is_none());
        assert!(Document::parse(&explicit).is_err());
        let id = PartyId::parse(&json!("selected-party")).unwrap();
        assert!(join_document(&explicit, &id).is_err());
        let null = Document::parse_pending_setup(&fresh(Value::Null)).unwrap();
        assert!(!null.empty_setup_transport && null.answer.is_none());
        // Nonempty malformed text follows the original answer validation, not
        // the exact-empty path. The parser must not silently normalize it.
        let whitespace = Document::parse_pending_setup(&fresh(json!(" \n\t"))).unwrap();
        assert!(!whitespace.empty_setup_transport);
        assert_eq!(whitespace.answer.as_deref(), Some(" \n\t"));
        for field in [json!({"not":"a string"}), json!("X".repeat(128 * 1024 + 1))] {
            assert!(Document::parse_pending_setup(&fresh(field)).is_err());
        }
        let mut malformed = explicit;
        malformed["members"] = json!([{"xuid":"42"},{"xuid":"42"}]);
        assert!(Document::parse_pending_setup(&malformed).is_err());
    }
}
