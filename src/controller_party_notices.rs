//! Passive, account-scoped notifications from the existing Party inbox.
use super::*;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(30);
const FRESH: Duration = Duration::from_secs(45);
const MAX_ROWS: usize = 100;
const MAX_SEEN: usize = 256;
const MAX_NEW_PER_READ: usize = 3;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct Key {
    generation: u64,
    selection: String,
}

struct Entry {
    key: Key,
    inviter: Option<String>,
    sender: Option<String>,
    expires: i64,
    current: bool,
    pending: bool,
    overlay_failed: bool,
    desktop: Option<u64>,
}

#[derive(Default)]
pub(super) struct PartyNotices {
    history: OfferHistory,
    scope: Option<String>,
    generation: u64,
    entries: VecDeque<Entry>,
    seeded: bool,
    last_read: Option<Instant>,
    next: Option<Instant>,
    failures: u8,
}

// Persist only the existing recipient-bound selection digest and deadlines.
// Keep an expired UI offer suppressed until service expiry, including after
// reopening the panel, restarting the UI or receiving the same row again.
#[derive(Default)]
struct OfferHistory {
    deadlines: std::collections::BTreeMap<String, (i64, i64)>,
    loaded: bool,
}
const HISTORY: &str = ".nexus-party-offers-v1.json";
impl OfferHistory {
    fn load(&mut self, profile: &std::path::Path) -> std::io::Result<()> {
        use std::{fs, io::Read, os::unix::fs::{MetadataExt, OpenOptionsExt}};
        let uid = fs::metadata("/proc/self")?.uid();
        let dir = crate::core::profile_directory(profile, uid)?;
        let file = fs::OpenOptions::new().read(true).custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
            .open(crate::core::beneath(&dir).join(HISTORY))?;
        let m = file.metadata()?;
        if m.is_file() && m.uid() == uid && m.nlink() == 1 && m.mode() & 0o077 == 0 && m.len() <= 524288 {
            let saved: std::collections::BTreeMap<String, (i64,i64)> = serde_json::from_reader(file.take(524289))?;
            for (key, times) in saved.into_iter().filter(|(k,_)| crate::core_party_service::valid_selection(k)).take(4096) {
                self.deadlines.entry(key).or_insert(times);
            }
        }
        Ok(())
    }
    fn save(&self, profile: &std::path::Path) -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let dir = crate::core::profile_directory(profile, std::fs::metadata("/proc/self")?.uid())?;
        let mut file = tempfile::NamedTempFile::new_in(crate::core::beneath(&dir))?;
        serde_json::to_writer(&mut file, &self.deadlines)?;
        file.persist(crate::core::beneath(&dir).join(HISTORY)).map_err(|e| e.error)?;
        Ok(())
    }
    fn project(&mut self, rows: &[Value], wall: i64, profile: Option<&std::path::Path>) -> Vec<Value> {
        if let Some(path) = profile.filter(|_| !self.loaded) {
            self.loaded = true;
            let _ = self.load(path);
        }
        let before = self.deadlines.len();
        self.deadlines.retain(|_, (_, expiry)| *expiry > wall);
        let mut changed = self.deadlines.len() != before;
        let mut result = Vec::new();
        for row in rows {
            let Some(expiry) = row["expiresAt"].as_i64().filter(|n| *n > wall) else { continue };
            let sent = row["sentAt"].as_i64().filter(|v| *v > 0 && *v <= wall).unwrap_or(wall);
            let mut deadline = expiry.min(sent.saturating_add(60_000));
            if let Some(key) = row["selection"].as_str().filter(|k| crate::core_party_service::valid_selection(k)) {
                if let Some((old,retain_until)) = self.deadlines.get_mut(key) {
                    deadline = deadline.min(*old);
                    changed |= *old != deadline || *retain_until < expiry;
                    *retain_until = (*retain_until).max(expiry);
                    *old = deadline;
                } else {
                    if self.deadlines.len() >= 4096 { continue; }
                    self.deadlines.insert(key.into(),(deadline,expiry));
                    changed = true;
                }
            }
            if deadline > wall {
                let mut offer = row.clone();
                offer["expiresAt"] = deadline.into();
                result.push(offer);
            }
        }
        if let Some(path) = profile.filter(|_| changed) { let _ = self.save(path); }
        result
    }
}

impl PartyNotices {
    pub(super) fn sync(&mut self, scope: Option<String>) {
        if self.scope != scope {
            *self = Self {
                history: std::mem::take(&mut self.history),
                scope,
                generation: self.generation.wrapping_add(1),
                ..Self::default()
            };
        }
    }

    fn due(&self, now: Instant) -> bool {
        self.scope.is_some() && self.next.is_none_or(|next| now >= next)
    }

    fn read(&mut self, rows: Option<&[Value]>, now: Instant, wall: i64) {
        if self.scope.is_none() {
            return;
        }
        self.entries.retain(|entry| entry.expires > wall);
        self.entries
            .iter_mut()
            .for_each(|entry| entry.current = false);
        let Some(rows) = rows else {
            self.failures = self.failures.saturating_add(1);
            self.next = Some(now + INTERVAL * (1 << self.failures.min(2)));
            self.last_read = None;
            return;
        };
        self.failures = 0;
        self.next = Some(now + INTERVAL);
        self.last_read = Some(now);
        let mut budget = if self.seeded { MAX_NEW_PER_READ } else { 0 };
        self.seeded = true;
        for row in rows.iter().take(MAX_ROWS) {
            let Some(selection) = row["selection"]
                .as_str()
                .filter(|v| crate::core_party_service::valid_selection(v))
            else {
                continue;
            };
            // The validated Core projection carries the service expiry.
            // Missing or malformed projected rows are not admitted.
            let Some(expires) = row["expiresAt"].as_i64().filter(|v| *v > wall) else {
                continue;
            };
            if let Some(entry) = self
                .entries
                .iter_mut()
                .find(|entry| entry.key.selection == selection)
            {
                entry.current = true;
                entry.expires = entry.expires.min(expires);
            } else if self.entries.len() < MAX_SEEN {
                // Never evict unexpired history to admit more notifications.
                let pending = budget > 0;
                budget = budget.saturating_sub(1);
                self.entries.push_back(Entry {
                    sender: row["senderXuid"].as_str().filter(|s| crate::core_social::xuid(s)).map(str::to_owned),
                    inviter: row["gamertag"].as_str().map(str::trim).filter(|s| !s.is_empty() && s.chars().count() <= 64
                        && !s.chars().any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))).map(str::to_owned),
                    key: Key {
                        generation: self.generation,
                        selection: selection.into(),
                    },
                    expires,
                    current: true,
                    pending,
                    overlay_failed: false,
                    desktop: None,
                });
            }
        }
    }

    pub(super) fn sender(&self, key: &Key) -> Option<&str> {
        self.entries.iter().find(|e| e.key == *key && e.current)?.sender.as_deref()
    }

    fn fresh(&self, now: Instant) -> bool {
        self.last_read
            .is_some_and(|last| now.saturating_duration_since(last) <= FRESH)
    }

    fn live(entry: &Entry, wall: i64) -> bool {
        entry.current && entry.expires > wall
    }

    pub(super) fn invalidate(&mut self) {
        // Invalidation discards the presented read, not the service offer or
        // its pending notification. Currentness returns with a fresh read.
        for entry in &mut self.entries {
            entry.current = false;
        }
        self.last_read = None;
    }

    pub(super) fn current(&self, key: &Key, now: Instant, wall: i64) -> bool {
        self.fresh(now)
            && self
                .entries
                .iter()
                .any(|entry| entry.key == *key && Self::live(entry, wall))
    }

    pub(super) fn pending(&self, overlay: bool, now: Instant, wall: i64) -> Vec<Key> {
        if !self.fresh(now) {
            return Vec::new();
        }
        self.entries
            .iter()
            .filter(|entry| {
                entry.pending && Self::live(entry, wall) && (!overlay || !entry.overlay_failed)
            })
            .take(MAX_NEW_PER_READ)
            .map(|entry| entry.key.clone())
            .collect()
    }

    pub(super) fn presented(&mut self, key: &Key) {
        self.settle(key, None);
    }

    pub(super) fn overlay_failed(&mut self, key: &Key) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == *key) {
            entry.overlay_failed = true;
        }
    }

    fn settle(&mut self, key: &Key, desktop: Option<u64>) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.key == *key && entry.pending)
        {
            entry.pending = false;
            entry.desktop = desktop;
        }
    }

    fn activate(&mut self, id: u64, now: Instant, wall: i64) -> bool {
        let fresh = self.fresh(now);
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.desktop == Some(id))
        else {
            return false;
        };
        entry.desktop = None;
        fresh && Self::live(entry, wall)
    }
}

impl Controller {
    pub(super) fn current_offers(&mut self, rows: &[Value]) -> Vec<Value> {
        let mut visible = self.party_notices.history.project(rows, chrono::Utc::now().timestamp_millis(), self.local_ui_profile.as_deref());
        if let Some(key) = self.party_voice().and_then(|v|v.text("retiredOffer"))
            .filter(|key| visible.iter().any(|row| row["selection"] == **key)).map(str::to_owned) {
            self.dismiss_offer(&key);
            visible.retain(|row| row["selection"] != key);
        }
        visible
    }

    pub(super) fn dismiss_offer(&mut self, key: &str) {
        if let Some((deadline,_)) = self.party_notices.history.deadlines.get_mut(key).filter(|(deadline,_)| *deadline != 0) {
            *deadline = 0;
            if let Some(profile) = &self.local_ui_profile { let _ = self.party_notices.history.save(profile); }
        }
        self.party_notices.entries.retain(|entry| entry.key.selection != key);
        if let Some(Json::List(rows)) = &mut self.party_reads.invites {
            rows.retain(|row| row.text("selection") != Some(key));
        }
    }

    pub(super) fn party_invitation_body(&self, key: &Key) -> String {
        let name = self.party_notices.entries.iter().find(|e| e.key == *key).and_then(|e| e.inviter.as_deref());
        match name {
            Some(name) => self.lang.t_values("social.party_invite_named", &[("name", name)]),
            None => self.lang.t("social.party_invite_notice_body"),
        }
    }
    pub(super) fn sync_party_notice_scope(&mut self) {
        let scope = self
            .party_voice()
            .and_then(|_| Self::home_history_owner(&self.snapshot));
        self.party_notices.sync(scope);
    }

    pub(super) fn observe_party_invites(&mut self, rows: Option<&[Value]>) {
        self.sync_party_notice_scope();
        self.party_notices
            .read(rows, Instant::now(), chrono::Utc::now().timestamp_millis());
    }

    pub(crate) fn advance_party_invite_poll(&mut self, ui: &App, wire: &Wire, visible: bool) {
        self.sync_party_notice_scope();
        if !self.party_invite_notice_context(visible) || !self.party_notices.due(Instant::now()) {
            return;
        }
        self.request_party_read(ui, wire, 1);
    }

    pub(crate) fn notify_party_invites(
        &mut self,
        visible: bool,
        mut send: impl FnMut(&str, &str) -> Option<u64>,
    ) {
        self.sync_party_notice_scope();
        if !self.party_invite_notice_context(visible) {
            return;
        }
        let title = self.lang.t("social.party_invite_notice_title");
        for key in
            self.party_notices
                .pending(false, Instant::now(), chrono::Utc::now().timestamp_millis())
        {
            if !self.game_notices.owns_party_invite(&key) {
                // Like the game fallback, attempt once. An uncertain portal
                // acknowledgement must not cause a duplicate toast.
                let body = self.party_invitation_body(&key);
                self.party_notices.settle(&key, send(&title, &body));
            }
        }
    }

    pub(crate) fn open_party_for_notice(&mut self, ui: &App, wire: &Wire, id: u64) -> bool {
        self.sync_party_notice_scope();
        if !self
            .party_notices
            .activate(id, Instant::now(), chrono::Utc::now().timestamp_millis())
        {
            return false;
        }
        self.expanded_profile = false;
        self.notifications_open = false;
        self.search_open = false;
        self.social_open = true;
        self.social.tab = "party".into();
        self.social.choosing_chat = false;
        self.social.selected = None;
        self.social.conversation = None;
        self.social.problem = None;
        self.social_refresh(ui, wire);
        self.paint(ui);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(char: char, expires: i64) -> Value {
        json!({"selection":char.to_string().repeat(64),"expiresAt":expires,"gamertag":"Fixture#42"})
    }

    #[test]
    fn party_offer_lifetime_uses_sent_or_first_seen_and_never_renews() {
        let mut h = OfferHistory::default();
        let mut old = offer('a', 1_000_000);
        old["sentAt"] = json!(1_000);
        let fresh = offer('b', 1_000_000);
        let rows = [old, fresh];
        let visible = h.project(&rows, 60_000, None);
        assert_eq!(visible[0]["expiresAt"], 61_000);
        assert_eq!(visible[1]["expiresAt"], 120_000);
        assert_eq!(h.project(&rows, 61_001, None).len(), 1);
        assert!(h.project(&rows, 120_000, None).is_empty());
        assert!(h.project(&rows, 180_000, None).is_empty());
        assert_eq!(h.project(&[offer('c', 1_000_000)], 180_000, None).len(), 1);
    }

    #[test]
    fn party_notices_seed_silently_then_bound_and_deduplicate_fresh_offers() {
        let now = Instant::now();
        let mut notices = PartyNotices::default();
        notices.sync(Some("fixture".into()));
        notices.read(None, now, 0);
        assert!(!notices.due(now + INTERVAL));
        assert!(notices.due(now + INTERVAL * 2));
        notices.read(Some(&[offer('a', 100)]), now, 0);
        assert!(notices.pending(false, now, 0).is_empty());
        let rows = [
            offer('a', 100),
            offer('b', 100),
            offer('b', 100),
            offer('c', 100),
            offer('d', 100),
            offer('e', 100),
            offer('f', 0),
            offer('?', 100),
        ];
        notices.read(Some(&rows), now, 0);
        let pending = notices.pending(true, now, 0);
        assert_eq!(pending.len(), 3);
        notices.presented(&pending[0]);
        notices.settle(&pending[1], Some(33));
        notices.overlay_failed(&pending[2]);
        assert!(notices.pending(true, now, 0).is_empty());
        assert_eq!(notices.pending(false, now, 0), [pending[2].clone()]);
        notices.settle(&pending[2], Some(44));
        assert!(notices.activate(33, now, 0));
        assert!(!notices.activate(33, now, 0));
        assert!(!notices.activate(44, now, 100));
        notices.read(Some(&rows), now, 0);
        assert!(notices.pending(false, now, 0).is_empty());
    }

    #[test]
    fn party_notices_retire_stale_removed_and_previous_account_actions() {
        let now = Instant::now();
        let mut notices = PartyNotices::default();
        notices.sync(Some("fixture A".into()));
        notices.read(Some(&[]), now, 0);
        notices.read(Some(&[offer('a', 100), offer('b', 100)]), now, 0);
        let offers = notices.pending(false, now, 0);
        notices.settle(&offers[0], Some(7));
        notices.settle(&offers[1], Some(8));
        notices.read(Some(&[offer('b', 100)]), now, 0);
        assert!(!notices.activate(7, now, 0));
        assert!(!notices.activate(8, now + FRESH + INTERVAL, 0));
        notices.sync(Some("fixture B".into()));
        notices.read(Some(&[offer('b', 100)]), now, 0);
        assert!(!notices.current(&offers[1], now, 0));
        assert!(notices.pending(false, now, 0).is_empty());
    }

    #[test]
    fn party_notice_uses_single_passive_read_and_desktop_click_only_opens_party() {
        use crate::core_social::{PARTY_ACTIVE, PARTY_INVITES};
        use slint::platform::{
            software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
            Platform, PlatformError, WindowAdapter,
        };
        use std::rc::Rc;
        struct Offscreen(Rc<MinimalSoftwareWindow>);
        impl Platform for Offscreen {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(self.0.clone())
            }
        }
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(window))).unwrap();
        let ui = App::new().unwrap();
        let (wire, requests) = Wire::capturing_for_tests();
        let mut ctrl = Controller::new(Lang::new("cs"));
        ctrl.implemented.extend(
            crate::core_party::METHODS
                .iter()
                .copied()
                .chain([PARTY_ACTIVE, PARTY_INVITES])
                .map(str::to_owned),
        );
        let mut snapshot = json!({"settings":{"firstRunCompleted":true,"interfaceLanguage":"cs"},
            "auth":{"stored":true,"username":"fixture-store","player":"fixture-player"},"partyVoice":{"phase":"idle","session":"4"}});
        ctrl.apply_snapshot(&ui, &snapshot);
        let request = |method: &str| {
            let frame = requests.try_recv().unwrap();
            let req: Value = serde_json::from_slice(&frame[4..]).unwrap();
            assert_eq!(req["method"], method);
            assert_eq!(req["args"], json!([]));
            req["id"].as_str().unwrap().to_owned()
        };
        let respond = |ctrl: &mut Controller, id: &str, value: &Value| {
            wire.complete_request(id);
            ctrl.response(&ui, &wire, id, true, value, None);
        };
        ctrl.advance_party_invite_poll(&ui, &wire, false);
        assert!(
            requests.try_recv().is_err(),
            "No polling while hidden and not playing"
        );
        ctrl.advance_party_invite_poll(&ui, &wire, true);
        let initial = request(PARTY_INVITES);
        assert!(
            !ctrl.party_reads.loading(),
            "Passive read does not block existing controls"
        );
        ctrl.advance_party_invite_poll(&ui, &wire, true);
        ctrl.request_party_reads(&ui, &wire);
        let active = request(PARTY_ACTIVE);
        assert!(
            requests.try_recv().is_err(),
            "Manual and passive reads share one in-flight inbox request"
        );
        respond(&mut ctrl, &active, &json!({"count":0,"choices":[]}));
        respond(&mut ctrl, &initial, &json!([]));
        ctrl.notify_party_invites(true, |_, _| panic!("initial baseline is silent"));
        ctrl.party_notices.next = None;
        ctrl.advance_party_invite_poll(&ui, &wire, true);
        let invite = request(PARTY_INVITES);
        let expires = chrono::Utc::now().timestamp_millis() + 60_000;
        respond(&mut ctrl, &invite, &json!([offer('a', expires)]));
        let mut delivered = 0;
        ctrl.notify_party_invites(true, |title, body| {
            assert_eq!(title, "Pozvánka do Xbox Party");
            assert_eq!(body, "Uživatel Fixture#42 tě pozval do Party.");
            delivered += 1;
            Some(55)
        });
        ctrl.notify_party_invites(true, |_, _| panic!("duplicate notice"));
        assert_eq!(delivered, 1);
        assert!(ctrl.open_party_for_notice(&ui, &wire, 55));
        assert_eq!(ctrl.social.tab, "party");
        assert!(!ctrl.open_party_for_notice(&ui, &wire, 55));
        assert!(
            requests.try_recv().is_err(),
            "Navigation while hidden emits no Party or game mutations"
        );

        ctrl.party_notices.next = None;
        ctrl.advance_party_invite_poll(&ui, &wire, true);
        let stale = request(PARTY_INVITES);
        snapshot["auth"]["username"] = "different-store".into();
        ctrl.apply_snapshot(&ui, &snapshot);
        respond(&mut ctrl, &stale, &json!([offer('b', expires)]));
        ctrl.notify_party_invites(true, |_, _| panic!("late reply from previous scope"));
    }

    #[test]
    fn party_notices_admit_only_invitations_with_valid_service_expiry() {
        let now = Instant::now();
        let mut notices = PartyNotices::default();
        notices.sync(Some("fixture".into()));
        notices.read(Some(&[]), now, 0);
        for row in [
            json!({"selection":"a".repeat(64),"gamertag":"Missing expiry"}),
            json!({"selection":"b".repeat(64),"gamertag":"Null expiry","expiresAt":null}),
            json!({"selection":"c".repeat(64),"gamertag":"Malformed expiry","expiresAt":"later"}),
        ] {
            notices.read(Some(&[row]), now, 0);
            assert!(notices.pending(false, now, 0).is_empty());
        }
        notices.read(Some(&[offer('d', 100)]), now, 0);
        assert_eq!(notices.pending(false, now, 0).len(), 1);
    }

    #[test]
    fn party_notice_invalidation_suppresses_presentation_until_a_fresh_read() {
        let now = Instant::now();
        let mut notices = PartyNotices::default();
        notices.sync(Some("fixture".into()));
        notices.read(Some(&[]), now, 0);
        notices.read(Some(&[offer('a', 100)]), now, 0);
        let pending = notices.pending(false, now, 0);
        assert_eq!(pending.len(), 1);
        notices.invalidate();
        assert!(notices.pending(false, now, 0).is_empty());
        assert!(!notices.current(&pending[0], now, 0));
        notices.read(Some(&[offer('a', 100)]), now, 0);
        assert_eq!(notices.pending(false, now, 0), pending);
    }
}
