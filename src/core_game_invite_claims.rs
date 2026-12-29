//! Opt-in MPSD mailbox handoff. No legacy cursor, background acceptance or replay.
use super::*;

pub(super) struct Candidate {
    pub(super) key: Fingerprint,
    pub(super) action_id: String,
    pub(super) handle: String,
    pub(super) receiver: String,
    pub(super) sender: String,
    pub(super) name: String,
    pub(super) binding: String,
    pub(super) action: u64,
    pub(super) expires: u64,
    pub(super) deadline: Instant,
    pub(super) lease: Instant,
}

impl Candidate {
    pub(super) fn valid(&self, now: Instant, wall: u64) -> bool {
        now < self.lease
            && now < self.deadline
            && self.action <= wall
            && wall < self.expires
            && (self.deadline - now)
                .as_millis()
                .abs_diff((self.expires - wall) as u128)
                <= 1000
    }
    fn refresh(
        &mut self,
        rows: &[MailboxRecord],
        receiver: &str,
        title: &str,
        now: Instant,
        wall: u64,
    ) -> bool {
        if self.receiver != receiver
            || !self.valid(now, wall)
            || !Claims::unique(rows, &self.handle)
        {
            return false;
        }
        if !rows.iter().any(|r| {
            r.preview_only
                && r.title == title
                && r.handle.eq_ignore_ascii_case(&self.handle)
                && r.sender == self.sender
                && r.action == Some(self.action)
                && r.expires == self.expires
        }) {
            return false;
        }
        self.lease = now + Duration::from_secs(45);
        true
    }
}

#[derive(Default)]
pub(super) struct Claims {
    ready_until: Option<Instant>,
    pub(super) offers: Vec<Candidate>,
    pub(super) used: std::collections::HashSet<Fingerprint>,
    queued: Option<(Candidate, Option<String>)>,
    pub(super) receipt: Option<(String, Instant)>,
    pub(super) outcome: Option<&'static str>,
}

impl Claims {
    pub(super) fn ready(&self, now: Instant) -> bool {
        self.ready_until.is_some_and(|t| t > now)
    }
    pub(super) fn unique(rows: &[MailboxRecord], handle: &str) -> bool {
        rows.iter()
            .filter(|r| r.preview_only && r.handle.eq_ignore_ascii_case(handle))
            .count()
            == 1
    }
    pub(super) fn reset(&mut self) {
        self.ready_until = None;
        self.offers.clear();
        self.queued = None;
        self.receipt = None;
    }
    pub(super) fn expire(&mut self, now: Instant) {
        if !self.ready(now) {
            self.reset();
            return;
        }
        self.offers.retain(|c| now < c.deadline && now < c.lease);
        if self
            .queued
            .as_ref()
            .is_some_and(|(c, _)| now >= c.deadline || now >= c.lease)
        {
            self.queued = None;
        }
        if self
            .receipt
            .as_ref()
            .is_some_and(|(_, until)| now >= *until)
        {
            self.receipt = None;
            self.outcome = Some("unknown");
        }
    }
    pub(super) fn refresh(
        &mut self,
        rows: &[MailboxRecord],
        receiver: &str,
        title: &str,
        continuous: bool,
        now: Instant,
        wall: u64,
    ) {
        if !continuous {
            self.offers.clear();
            self.queued = None;
            return;
        }
        self.offers
            .retain_mut(|c| c.refresh(rows, receiver, title, now, wall));
        if self
            .queued
            .as_mut()
            .is_some_and(|(c, live)| live.is_none() && !c.refresh(rows, receiver, title, now, wall))
        {
            self.queued = None;
        }
    }
}

impl Incoming {
    pub(in crate::core_game_invite) fn claim_views(
        &self,
        rows: &mut Vec<Value>,
        now: Instant,
        wall: u64,
    ) {
        let claims = &self.claims;
        if !claims.ready(now) || claims.used.len() >= 256 {
            return;
        }
        for c in claims
            .offers
            .iter()
            .filter(|c| c.valid(now, wall))
            .take(MAX_ACTIVE.saturating_sub(rows.len()))
        {
            rows.push(json!({"id":c.action_id,"noticeId":notice_id(c.key),"sender":c.name,"avatarKey":c.binding,
                "expires":c.expires,"mailbox":true}));
        }
    }

    pub(in crate::core_game_invite) fn claim_busy(
        &self,
        id: &str,
        now: Instant,
        wall: u64,
    ) -> bool {
        (self.claims.queued.is_some() || self.claims.receipt.is_some())
            && self
                .claims
                .offers
                .iter()
                .any(|c| c.action_id == id && c.valid(now, wall))
    }

    pub(in crate::core_game_invite) fn confirm_claim(
        &mut self,
        id: &str,
        receiver: &str,
        now: Instant,
        wall: u64,
    ) -> bool {
        let claims = &mut self.claims;
        if !claims.ready(now)
            || claims.queued.is_some()
            || claims.receipt.is_some()
            || claims.used.len() >= 256
        {
            return false;
        }
        let Some(index) = claims.offers.iter().position(|c| {
            c.action_id == id
                && c.receiver == receiver
                && c.valid(now, wall)
                && !self.recent.contains(c.key, now)
                && !self
                    .entries
                    .iter()
                    .any(|e| e.fingerprint == c.key || e.key.eq_ignore_ascii_case(id))
        }) else {
            return false;
        };
        let c = claims.offers.remove(index);
        if !claims.used.insert(c.key) {
            return false;
        }
        self.recent.remember(c.key, c.deadline);
        self.previews.pending.retain(|(key, _, _)| *key != c.key);
        claims.queued = Some((c, None));
        true
    }

    // Validate the full event independently. Before a click the regular live
    // path wins. After consent upgrade the URI without a second acceptance.
    pub(in crate::core_game_invite) fn claimed_notification(
        &mut self,
        args: &[&str],
        receiver: &str,
        now: Instant,
        wall: u64,
    ) -> bool {
        let [id, uri, name, expiry] = args else {
            return false;
        };
        let Some(end) = super::super::decimal::<u64>(expiry, 16) else {
            return false;
        };
        if !valid_id(id)
            || name.encode_utf16().count() > 128
            || name.chars().any(char::is_control)
            || end <= wall
            || end - wall > DAY_MS
        {
            return false;
        }
        let Some((kind @ Capability::Mpsd(_), sender)) = capability(uri, receiver) else {
            return false;
        };
        let key = kind.fingerprint(self.title, receiver, end);
        if !self.claims.used.contains(&key) {
            return false;
        }
        if let Some((c, full)) = &mut self.claims.queued {
            if c.key == key {
                if c.sender != sender || !c.valid(now, wall) {
                    self.claims.queued = None;
                } else if full.is_none() {
                    c.expires = c.expires.min(end);
                    c.deadline = c.deadline.min(now + Duration::from_millis(end - wall));
                    *full = Some((*uri).into());
                }
            }
        }
        true
    }

    pub(in crate::core_game_invite) fn poll_claim(
        &mut self,
        ready: bool,
        ack: &str,
        status: &str,
        receiver: &str,
        now: Instant,
        wall: u64,
    ) -> Vec<String> {
        let claims = &mut self.claims;
        claims.expire(now);
        if claims.receipt.as_ref().is_some_and(|(id, _)| id == ack) {
            claims.outcome = Some(match status {
                "entered" => "entered",
                "none" => "none",
                _ => "unknown",
            });
            claims.receipt = None;
        }
        if !ready {
            claims.reset();
            return vec![];
        }
        claims.ready_until = Some(now + Duration::from_secs(3));
        let Some((c, full)) = claims.queued.take() else {
            return vec![];
        };
        if !c.valid(now, wall) || c.receiver != receiver {
            return vec![];
        }
        // Never synthesize a context or substitute GameTypes for it.
        let uri = full.unwrap_or_else(|| {
            format!(
                "ms-xbl-multiplayer://inviteHandleAccept?handle={}&invitedXuid={}&senderXuid={}",
                c.handle, c.receiver, c.sender
            )
        });
        // Relative lease, conservatively measured from the start of the XGR
        // request. A stalled game queue cannot run this after expiry.
        let ttl = (c.expires - wall)
            .min(3000)
            .min((c.deadline - now).as_millis() as u64)
            .min((c.lease - now).as_millis() as u64);
        if ttl == 0 {
            return vec![];
        }
        claims.receipt = Some((c.action_id.clone(), now + Duration::from_secs(10)));
        claims.outcome = Some("unknown");
        vec!["mailbox-v1".into(), c.action_id, uri, ttl.to_string()]
    }
}
