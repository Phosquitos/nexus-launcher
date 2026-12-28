//! System-triggered, read-only previews scoped to the current owned game and Xbox account.
use super::{Controller, Scope, Value};
use super::super::game_invite_controller::{InviteDestination,InviteNoticeReceipt};
use crate::domain::json::{Fields, Json};
use crate::native_overlay::{AvatarPixels, Notice, NoticeKind, NoticeWorker};
use crate::{generated::App, wire::Wire};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

const MAX_SEEN: usize = 512;
const MAX_QUEUE: usize = 4;
const MAX_LOOKUPS: usize = 32;
const LOOKUP_WAIT: Duration = Duration::from_secs(2);
const AVATAR_WAIT: Duration = Duration::from_millis(850);
const LOOKUP_RETRY: Duration = Duration::from_secs(30);
pub(in crate::controller) const NOTICE_SENDER: &str = "notification-sender";
#[path = "controller_overlay_achievements.rs"]
mod achievements;
pub(crate) use achievements::AchievementNotices;
pub(crate) const NOTICE_ACHIEVEMENTS:&str="game-notice-achievements";
struct SenderRequest {
    id: String,
    peer: String,
    expires: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Incoming(String),
    Party(super::super::party_notice_controller::Key),
    Message { peer: String, id: String },
    Achievement(AchievementKey),
}
impl Key {
    fn passive_invite(&self) -> bool {
        // Only the passive channel uses a 32-digit digest, never an offer GUID.
        matches!(self, Self::Incoming(id) if id.len() == 32)
    }

    fn achievement(&self) -> Option<&AchievementKey> {
        match self {
            Self::Achievement(key) => Some(key),
            _ => None,
        }
    }
}
/// Exact owned session an achievement card belongs to. The card is withdrawn
/// when the operation, game or player is no longer current.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct AchievementKey {
    pub(super) operation: String,
    pub(super) game: String,
    pub(super) player: String,
    pub(super) id: String,
}
#[derive(Default)]
pub(crate) struct GameNotices {
    owner: Option<Scope>,
    since: Option<DateTime<Utc>>,
    inbox_request: Option<String>,
    seen: HashSet<Key>,
    seen_previews: HashSet<Key>,
    sender_names: HashMap<String, String>,
    sender_avatars: HashMap<String, String>,
    avatar_wait: Option<(Key, Instant)>,
    sender_attempted: HashMap<String, Instant>,
    sender_request: Option<SenderRequest>,
    queued: VecDeque<(Key, Notice)>,
    worker: Option<NoticeWorker>,
    // Keep this with the worker even if its game scope has already ended.
    invite_receipt: Option<InviteNoticeReceipt>,
    destination: Option<(Scope,InviteDestination)>,
    released: Option<(Scope,InviteDestination,String)>,
    party_receipt: Option<super::super::party_notice_controller::Key>,
    showing: Option<Key>,
    show: bool,
}
impl GameNotices {
    fn reset(&mut self, owner: Option<Scope>) {
        if let Some(worker) = &self.worker {
            worker.stop();
        }
        self.showing = None;
        self.destination = None;
        self.released = None;
        self.since = owner.as_ref().map(|_| Utc::now());
        self.owner = owner;
        self.inbox_request = None;
        self.seen.clear();
        self.seen_previews.clear();
        self.sender_names.clear();
        self.sender_avatars.clear();
        self.avatar_wait = None;
        self.sender_attempted.clear();
        self.sender_request = None;
        self.queued.clear();
        self.show = false;
    }
    pub(in crate::controller) fn presenting_preview(&self, key: &str) -> bool {
        self.invite_receipt.as_ref().is_some_and(|receipt| receipt.key == key)
    }
    pub(crate) fn owns_invite(&self, id: &str) -> bool {
        let same = |key: &Key| matches!(key, Key::Incoming(current) if current == id);
        self.showing.as_ref().is_some_and(same)
            || (self.show && self.queued.iter().any(|(key, _)| same(key)))
    }
    pub(in crate::controller) fn owns_party_invite(&self, id: &super::super::party_notice_controller::Key) -> bool {
        self.party_receipt.as_ref() == Some(id)
            || (self.show && self.queued.iter().any(|(key, _)| matches!(key, Key::Party(current) if current == id)))
    }
    fn record(&mut self, key: Key, notice: Notice) {
        // Previews occupy only idle space at the tail. Even an undisplayed
        // preview must not consume the history or priority of an actual offer.
        if key.passive_invite() {
            if self.seen_previews.len() < 256 && self.seen_previews.insert(key.clone()) {
                if self.show && self.queued.len() < MAX_QUEUE {
                    self.queued.push_back((key, notice));
                }
            }
            return;
        }
        // Party notices own their own bounded, account-scoped history.
        if (!matches!(&key, Key::Party(_)) && (self.seen.len() >= MAX_SEEN || !self.seen.insert(key.clone()))) || !self.show {
            return;
        }
        if self.queued.len() >= MAX_QUEUE && self.queued.back().is_some_and(|(key, _)| key.passive_invite()) {
            self.queued.pop_back();
        }
        if self.queued.len() >= MAX_QUEUE {
            // An invitation is the most important card. An achievement follows
            // it and may displace an ordinary message; a message never
            // displaces either.
            if notice.kind == NoticeKind::Invitation {
                if let Some(i) = self
                    .queued
                    .iter()
                    .rposition(|(_, item)| item.kind == NoticeKind::Message)
                    .or_else(||self.queued.iter().rposition(|(_,item)|matches!(item.kind,NoticeKind::Achievement {..})))
                {
                    self.queued.remove(i);
                } else {
                    return;
                }
            } else if matches!(notice.kind, NoticeKind::Achievement { .. }) {
                if let Some(i) = self
                    .queued
                    .iter()
                    .rposition(|(_, item)| item.kind == NoticeKind::Message)
                {
                    self.queued.remove(i);
                } else {
                    return;
                }
            } else {
                return;
            }
        }
        if notice.kind == NoticeKind::Invitation {
            // Runtime-delivered invitations also outrank queued achievements.
            let index = self
                .queued
                .iter()
                .position(|(key, row)| key.passive_invite() || row.kind != NoticeKind::Invitation)
                .unwrap_or(self.queued.len());
            self.queued.insert(index, (key, notice));
        } else if matches!(notice.kind, NoticeKind::Achievement { .. }) {
            // Achievements come after any invitation but before plain messages.
            let index = self
                .queued
                .iter()
                .position(|(key, row)| key.passive_invite() || row.kind == NoticeKind::Message)
                .unwrap_or(self.queued.len());
            self.queued.insert(index, (key, notice));
        } else {
            let index = self.queued.iter().position(|(key, _)| key.passive_invite()).unwrap_or(self.queued.len());
            self.queued.insert(index, (key, notice));
        }
    }
}

fn owner(snapshot: &Json) -> Option<Scope> {
    if snapshot.child("gameOperation")?.flag("offline") != Some(false) {
        return None;
    }
    Scope::current(snapshot)
}
// Remote data is never a link or markup. Keep the preview to natural plain
// text, excluding control and explicit bidi layout commands.
pub(super) fn preview(text: &str, limit: usize) -> String {
    let bounded:String=text.chars().take(2048).map(|c|if c.is_control(){' '}else{c})
        .filter(|c| !matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')).collect();
    let mut result = String::new();
    let mut remaining = limit;
    for word in bounded.split_whitespace() {
        if remaining == 0 {
            result.push('…');
            break;
        }
        if !result.is_empty() {
            result.push(' ');
            remaining -= 1;
        }
        let mut letters = word.chars();
        for ch in letters.by_ref().take(remaining) {
            result.push(ch);
            remaining -= 1;
        }
        if letters.next().is_some() {
            if result.ends_with(' ') {
                result.pop();
            }
            result.push('…');
            break;
        }
    }
    result
}
fn display_name(raw: &str) -> Option<String> {
    let name = preview(raw, 56);
    (!matches!(name.as_str(), "" | "Xbox player")).then_some(name)
}
fn incoming_message_identity(row:&Value) -> Option<(&str,&str)> {
    if row["type"] != "OneToOne" {
        return None;
    }
    let peers = row["participants"].as_array().filter(|p| p.len() == 1)?;
    let peer = peers[0]
        .as_str()
        .filter(|peer| crate::core_social::xuid(peer))?;
    let last = &row["lastMessage"];
    if last["mine"] != false || last["sender"].as_str() != Some(peer) {
        return None;
    }
    let id = last["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))?;
    Some((peer,id))
}

fn incoming_message(row:&Value, since:DateTime<Utc>, now:DateTime<Utc>) -> Option<(&str,&str,String)> {
    let (peer,id)=incoming_message_identity(row)?;
    let last = &row["lastMessage"];
    if row["unread"] != true || last["hidden"] != false { return None; }
    let time = DateTime::parse_from_rfc3339(last["timestamp"].as_str()?)
        .ok()?
        .with_timezone(&Utc);
    if time < since || time > now + chrono::TimeDelta::seconds(30) {
        return None;
    }
    let body = preview(last["text"].as_str()?, 180);
    (!body.is_empty()).then_some((peer, id, body))
}

impl Controller {
    pub(crate) fn check_game_notice_scope(&mut self) {
        if self.game_notices.owner.is_some() && self.game_notices.owner != owner(&self.snapshot) {
            self.game_notices.reset(None);
        }
        // Achievement baselines are bound to an exact operation/game/player, so
        // they reset independently of the display-only notice scope above.
        self.check_achievement_notice_scope();
    }
    pub(crate) fn game_notice_inbox_due(&self) -> bool {
        self.guide_display.status.supported()
            && self.game_notices.owner.is_some()
            && self.game_notices.owner == owner(&self.snapshot)
    }
    pub(crate) fn bind_game_notice_inbox(&mut self, request: &str) {
        if self.game_notice_inbox_due() {
            self.game_notices.inbox_request = Some(request.into());
        }
    }
    #[cfg(test)]
    pub(crate) fn receive_game_notice_inbox(&mut self, request: &str, rows: &Value) {
        if self.game_notices.inbox_request.as_deref() != Some(request) {
            return;
        }
        self.game_notices.inbox_request = None;
        if !self.game_notice_inbox_due() {
            return;
        }
        let Some(since) = self.game_notices.since else {
            return;
        };
        let now = Utc::now();
        for row in rows.as_array().into_iter().flatten().take(100) {
            let Some((peer, id, body)) = incoming_message(row, since, now) else {
                continue;
            };
            if !self.message_notice_current(peer, id) {
                continue;
            }
            self.enqueue_message_notice(row, peer, id, body);
        }
    }

    pub(crate) fn offer_message_alerts(&mut self, request: &str, rows: &Value, now: DateTime<Utc>, mut desktop: impl FnMut(&str, &str)) {
        let bound = self.game_notices.inbox_request.as_deref() == Some(request);
        if bound { self.game_notices.inbox_request = None; }
        let Some(rows) = rows.as_array() else { return; };
        if self.notifications.scope.is_none() { return; }
        let Some(since) = self.notifications.message_alerts.since(now) else {
            // Seed identities, not presentation eligibility: provider time
            // or read-state changes must not turn a baseline row into news.
            self.notifications.message_alerts.seed(now, rows.iter().take(100).filter_map(incoming_message_identity)
                .map(|(peer,id)|crate::notifications::message_key(peer,id)));
            return;
        };
        let game_since = (bound && self.game_notice_inbox_due() && self.game_notices.show)
            .then_some(self.game_notices.since).flatten();
        for row in rows.iter().take(100) {
            let Some((peer,id,body)) = incoming_message(row, since, now) else { continue; };
            let key = crate::notifications::message_key(peer,id);
            if !self.notifications.message_alerts.reserve(key.clone(), now)
                || !self.message_notice_current(peer,id) || self.notifications.dismissed.contains(&key) { continue; }
            let overlay=game_since.is_some_and(|start| incoming_message(row, start, now).is_some())
                && self.enqueue_message_notice(row, peer, id, body);
            if !overlay {
                let title=self.lang.t("native.new_xbox_message_bfb8d5e211");
                let body=self.notice_sender(row, peer).map(|name| self.lang.t_values("notifications.xbox_message_from", &[("name", &name)])).unwrap_or_default();
                desktop(&title,&body);
            }
        }
    }

    fn notice_sender(&self, row:&Value, peer:&str)->Option<String> {
            let known = self
                .notifications
                .friends
                .as_ref()
                .and_then(|rows| {
                    rows.items("")
                        .iter()
                        .find(|row| row.text("xuid") == Some(peer))
                })
                .and_then(|row| row.text("gamertag"));
            known
                .and_then(display_name)
                .or_else(|| self.game_notices.sender_names.get(peer).cloned())
                .or_else(|| row["gamertag"].as_str().and_then(display_name))
    }

    fn enqueue_message_notice(&mut self, row:&Value, peer:&str, id:&str, body:String) -> bool {
            let sender = self.notice_sender(row, peer);
            let key=Key::Message { peer:peer.into(),id:id.into() };
            self.game_notices.record(
                key.clone(),
                Notice {
                    kind: NoticeKind::Message,
                    title: sender.unwrap_or_default(),
                    body,
                    avatar: None,
                },
            );
            self.game_notices.showing.as_ref()==Some(&key) || self.game_notices.queued.iter().any(|(queued,_)|queued==&key)
    }
    fn message_notice_current(&self, peer: &str, id: &str) -> bool {
        !self.relationship_blocks_message(peer)
            && !self
                .notifications
                .reads
                .contains(&crate::notifications::message_key(peer, id))
    }
    fn discard_stale_message_notices(&mut self) {
        let still_current = |key: &Key| match key {
            Key::Message { peer, id } => self.message_notice_current(peer, id),
            _ => true,
        };
        if self
            .game_notices
            .showing
            .as_ref()
            .is_some_and(|key| !still_current(key))
        {
            if let Some(worker) = self.game_notices.worker.as_ref() {
                worker.stop();
            }
        }
        let mut queue = std::mem::take(&mut self.game_notices.queued);
        queue.retain(|(key, _)| match key {
            Key::Message { peer, id } => self.message_notice_current(peer, id),
            _ => true,
        });
        self.game_notices.queued = queue;
    }
    fn notice_peer<'a>(&'a self, key: &'a Key) -> Option<&'a str> {
        match key {
            Key::Message { peer, .. } => Some(peer),
            Key::Incoming(_) if key.passive_invite() => None,
            Key::Incoming(id) => self.game_invite_sender_peer(id),
            Key::Party(id) => self.party_notices.sender(id),
            Key::Achievement(_) => None,
        }
    }
    /// An achievement card is valid only for the exact owned session that
    /// produced it: same launch operation, same installed game and the same
    /// signed-in Xbox player.
    fn achievement_notice_current(&self, card: &AchievementKey) -> bool {
        let Some(scope) = Scope::current(&self.snapshot) else { return false };
        let operation = self.snapshot.child("gameOperation");
        if !operation.is_some_and(|op|op.flag("offline")==Some(false) && op.flag("achievementNotices")==Some(true))
            || self.snapshot.child("connectivity").and_then(|op|op.text("state"))!=Some("online") {
            return false;
        }
        let player = scope.player.clone().or_else(|| scope.login.clone());
        scope.operation == card.operation
            && scope.game == card.game
            && player.as_deref() == Some(card.player.as_str())
    }
    fn notice_avatar_url(&self, peer: &str) -> Option<&str> {
        self.notifications.friends.as_ref().and_then(|rows| rows.items("").iter()
            .find(|row| row.text("xuid") == Some(peer)))
            .and_then(|row| row.text("avatarUrl")).filter(|url| crate::images::is_allowed(url))
            .or_else(|| self.game_notices.sender_avatars.get(peer).map(String::as_str))
    }
    /// Allow a short avatar fetch but never hold back the notification if a
    /// picture is missing, rejected, or the CDN is slow.
    fn prepare_notice_avatar(&mut self) -> bool {
        let Some((key, _)) = self.game_notices.queued.front() else { return true };
        let key = key.clone();
        let Some(peer) = self.notice_peer(&key).map(str::to_owned) else { return true };
        let url = self.notice_avatar_url(&peer).map(str::to_owned);
        let avatar = self.peek_avatar(url.as_deref()).and_then(|image| AvatarPixels::from_image(&image));
        if avatar.is_some() {
            if let Some((_, card)) = self.game_notices.queued.front_mut() { card.avatar = avatar; }
            return true;
        }
        if url.is_none() && !self.implemented("xbox-social-profile") { return true; }
        let at = Instant::now();
        if self.game_notices.avatar_wait.as_ref().is_none_or(|(waiting, _)| waiting != &key) {
            self.game_notices.avatar_wait = Some((key, at + AVATAR_WAIT));
        }
        self.game_notices.avatar_wait.as_ref().is_some_and(|(_, until)| at >= *until)
    }
    fn resolve_notice_sender(&mut self, peer: &str, name: Option<String>) {
        let verified = name.is_some();
        let title = name
            .unwrap_or_else(|| self.lang.t("native.new_xbox_message_bfb8d5e211"));
        for (key, card) in &mut self.game_notices.queued {
            if matches!(key,Key::Message{peer: sender,..}if sender==peer)
                && (card.title.is_empty() || verified)
            {
                card.title = title.clone();
            }
        }
    }
    pub(in crate::controller) fn advance_game_notice_sender(&mut self, ui: &App, wire: &Wire) {
        if !self.game_notices.show || !self.game_notice_inbox_due() {
            return;
        }
        let now = Instant::now();
        if let Some(peer) = self
            .game_notices
            .sender_request
            .as_ref()
            .filter(|req| now >= req.expires)
            .map(|req| req.peer.clone())
        {
            // Do not delay this card, but keep response ownership. A slow valid
            // reply can name subsequent messages from this exact peer.
            self.resolve_notice_sender(&peer, None);
        }
        let Some((key, card)) = self.game_notices.queued.front() else { return };
        let Some(peer) = self.notice_peer(key) else { return };
        if (!card.title.is_empty() && self.notice_avatar_url(peer).is_some())
            || self
                .game_notices
                .sender_request
                .as_ref()
                .is_some_and(|req| now < req.expires)
        {
            return;
        }
        let peer = peer.to_owned();
        self.game_notices
            .sender_attempted
            .retain(|_, until| now < *until);
        if self.game_notices.sender_attempted.len() < MAX_LOOKUPS
            && self.game_notices.sender_names.len() < MAX_LOOKUPS
            && self.implemented("xbox-social-profile")
            && self.game_notices.sender_request.is_none()
            && !self
                .pending_labels
                .values()
                .any(|label| label == NOTICE_SENDER)
            && !self.game_notices.sender_attempted.contains_key(&peer)
        {
            self.game_notices
                .sender_attempted
                .insert(peer.clone(), now + LOOKUP_RETRY);
            if let Ok(id) = self.send(
                ui,
                wire,
                "xbox-social-profile",
                vec![serde_json::json!(peer)],
                NOTICE_SENDER,
            ) {
                self.game_notices.sender_request = Some(SenderRequest {
                    id,
                    peer,
                    expires: now + LOOKUP_WAIT,
                });
                return;
            }
        }
        self.resolve_notice_sender(&peer, None);
    }
    pub(in crate::controller) fn game_notice_sender_reply(
        &mut self,
        id: &str,
        ok: bool,
        result: &Value,
    ) {
        if !self
            .game_notices
            .sender_request
            .as_ref()
            .is_some_and(|req| req.id == id)
        {
            return;
        }
        let req = self.game_notices.sender_request.take().unwrap();
        if !self.game_notice_inbox_due() {
            return;
        }
        let verified = ok && result["xuid"].as_str() == Some(req.peer.as_str());
        let name = verified.then(|| result["gamertag"].as_str().and_then(display_name)).flatten();
        if verified && self.game_notices.sender_avatars.len() < MAX_LOOKUPS {
            if let Some(url) = result["avatarUrl"].as_str().filter(|url| crate::images::is_allowed(url)) {
                self.game_notices.sender_avatars.insert(req.peer.clone(), url.to_owned());
            }
        }
        if let Some(name) = name.as_ref() {
            self.game_notices
                .sender_names
                .insert(req.peer.clone(), name.clone());
        }
        self.resolve_notice_sender(&req.peer, name);
    }
    fn remember_presented_game_invite(&mut self) {
        if self.game_notices.worker.as_ref().is_some_and(NoticeWorker::presented) {
            if let Some(receipt) = self.game_notices.invite_receipt.take() {
                self.remember_game_invite_notice(receipt);
            }
            self.finish_party_overlay_notice(true);
        }
    }
    fn finish_party_overlay_notice(&mut self, presented: bool) {
        if let Some(key) = self.game_notices.party_receipt.take() {
            if presented { self.party_notices.presented(&key); }
            else { self.party_notices.overlay_failed(&key); }
        }
    }
    pub(in crate::controller) fn party_invite_notice_context(&self, launcher_visible: bool) -> bool {
        launcher_visible || owner(&self.snapshot).is_some()
    }

    pub(in crate::controller) fn prune_invite_notices(&mut self) {
        let invites = self.overlay_invites();
        self.retain_invite_notices(&invites);
    }

    fn retain_invite_notices(&mut self, invites: &[(String,String)]) {
        self.game_notices.queued.retain(|(key, _)| {
            let stale = matches!(key,Key::Incoming(id) if !invites.iter().any(|(current,_)| current == id));
            !stale
        });
    }

    #[cfg(test)]
    pub(in crate::controller) fn seed_invite_queue_for_test(&mut self) {
        self.game_notices.show = true;
        self.queue_invite_notices();
    }

    fn queue_invite_notices(&mut self) {
        // Unlike the desktop action, this overlay offers no Join shortcut.
        let invites = self.overlay_invites();
        self.retain_invite_notices(&invites);
        for (id, sender) in invites {
            let title = display_name(&sender)
                .unwrap_or_else(|| self.lang.t("notifications.player"));
            let Some(game) = super::super::game_invite_controller::game_title(&self.snapshot) else { continue };
            let body = self.lang.t_values("native.invited_you_to_play_game_e88d19b520", &[("game", &game)]);
            self.game_notices.record(
                Key::Incoming(id),
                Notice {
                    kind: NoticeKind::Invitation,
                    title,
                    body,
                    avatar: None,
                },
            );
        }
    }

    fn notice_destination(&self,key:&Key)->Option<(Scope,InviteDestination)> {
        let Key::Incoming(id)=key else {return None};
        let scope=self.guide_scope()?;
        if self.game_notices.owner.as_ref()!=Some(&scope) || !self.can_reveal_invite(&scope) {return None;}
        Some((scope,self.invite_destination(id)?))
    }

    pub(crate) fn open_released_invitation(&mut self,ui:&App) {
        let Some((scope,dest,id))=self.game_notices.released.take() else {return};
        let token=dest.token;
        if self.game_notices.show && self.notice_destination(&Key::Incoming(id))==Some((scope,dest)) {
            self.reveal_invite(ui,token);
        }
    }

    pub(crate) fn advance_game_notices(&mut self, connected: bool, launcher_foreground: bool) {
        self.game_notices.released=None;
        self.sync_party_notice_scope();
        self.remember_presented_game_invite();
        let next = (connected && self.companion_note.is_empty())
            .then(|| owner(&self.snapshot))
            .flatten();
        if self.game_notices.owner != next {
            self.game_notices.reset(next);
            if self.game_notices.owner.is_some() {
                self.notifications.sync(&self.snapshot);
                self.notifications.next = Some(Instant::now());
            }
        }
        let supported = self.guide_display.status.supported();
        self.game_notices.show =
            supported && self.game_notices.owner.is_some() && !launcher_foreground;
        if !self.game_notices.show {
            self.game_notices.queued.clear();
            if let Some(worker) = &self.game_notices.worker {
                worker.stop();
            }
        }
        if let Some(original)=self.game_notices.destination.as_ref() {
            if self.game_notices.showing.as_ref().and_then(|k|self.notice_destination(k)).as_ref()!=Some(original) {
                if let Some(worker)=&self.game_notices.worker {worker.stop();}
                self.game_notices.destination=None;
            }
        }
        if self.game_notices.worker.as_ref().is_some_and(NoticeWorker::finished)
        {
            self.remember_presented_game_invite();
            self.game_notices.invite_receipt = None;
            self.finish_party_overlay_notice(false);
            let worker = self.game_notices.worker.take().unwrap();
            let clicked=worker.clicked();
            let destination=self.game_notices.destination.take();
            let showing=self.game_notices.showing.take();
            if let Err(error) = worker.reap() {
                eprintln!("[nexus-game-notice] {error}");
            } else if clicked && self.game_notices.show {
                if let (Some((scope,dest)),Some(Key::Incoming(id)))=(destination,showing) {
                    self.game_notices.released=Some((scope,dest,id));
                    return;
                }
            }
        }
        if !supported || self.game_notices.owner.is_none() {
            return;
        }
        self.discard_stale_message_notices();
        // An achievement card belongs to one exact owned session. It is
        // withdrawn if the game, operation or player moved on while it waited.
        if self.game_notices.showing.as_ref().and_then(Key::achievement).is_some_and(|card|!self.achievement_notice_current(card)) {
            if let Some(worker)=&self.game_notices.worker {worker.stop();}
        }
        let mut queued=std::mem::take(&mut self.game_notices.queued);
        queued.retain(|(key,_)|key.achievement().is_none_or(|card|self.achievement_notice_current(card)));
        let now = Instant::now();
        let wall = Utc::now().timestamp_millis();
        queued.retain(|(key, _)| !matches!(key, Key::Party(id) if !self.party_notices.current(id, now, wall)));
        self.game_notices.queued=queued;
        if matches!(self.game_notices.showing.as_ref(), Some(Key::Party(id)) if !self.party_notices.current(id, now, wall)) {
            if let Some(worker) = &self.game_notices.worker { worker.stop(); }
        }
        self.queue_invite_notices();
        if self.game_notices.show {
            for id in self.party_notices.pending(true, now, wall) {
                if self.game_notices.owns_party_invite(&id) { continue; }
                self.game_notices.record(Key::Party(id.clone()), Notice {
                    kind: NoticeKind::Invitation,
                    title: self.lang.t("social.party_invite_notice_title"),
                    body: self.party_invitation_body(&id),
                    avatar: None,
                });
                if !self.game_notices.owns_party_invite(&id) {
                    self.party_notices.overlay_failed(&id);
                }
            }
        }
        if !self.game_notices.show || self.game_notices.worker.is_some(){return;}
        // An achievement card already carries its own title, so it never waits
        // behind a sender name lookup; only its icon may be awaited briefly.
        let achievement = self
            .game_notices
            .queued
            .front()
            .is_some_and(|(key, _)| matches!(key, Key::Achievement(_)));
        let ready = if achievement {
            self.prepare_achievement_avatar()
        } else {
            self.game_notices
                .queued
                .front()
                .is_some_and(|(_, row)| !row.title.is_empty())
                && self.prepare_notice_avatar()
        };
        if self.game_notices.show && self.game_notices.worker.is_none() && ready {
            self.game_notices.avatar_wait = None;
            if let Some((key, notice)) = self.game_notices.queued.pop_front() {
                let process = self
                    .snapshot
                    .child("gameOperation")
                    .and_then(|op| op.child("guideProcess"))
                    .and_then(crate::guide_process::GuideProcess::from_json);
                let destination=self.notice_destination(&key);
                match NoticeWorker::start_card(notice, self.guide_display.status, process,destination.is_some()) {
                    Ok(worker) => {
                        self.game_notices.destination=destination;
                        self.game_notices.invite_receipt = match &key {
                            Key::Incoming(id) => self.game_invite_notice_receipt(id),
                            _ => None,
                        };
                        self.game_notices.party_receipt = match &key {
                            Key::Party(id) => Some(id.clone()),
                            _ => None,
                        };
                        self.game_notices.showing = Some(key);
                        self.game_notices.worker = Some(worker);
                    }
                    Err(error) => {
                        if let Key::Party(id) = key { self.party_notices.overlay_failed(&id); }
                        eprintln!("[nexus-game-notice] {error}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn game(login: &str, op: &str) -> Value {
        json!({"gameOperation":{"kind":"launch","status":"running","id":op,"gameId":"fixture","offline":false},"auth":{"stored":true,"username":login,"player":"fixture-player"}})
    }
    fn inbox(id: &str) -> Value {
        json!([{"id":"fake-conversation","type":"OneToOne","participants":["123"],"gamertag":"Friend","unread":true,"lastMessage":{"id":id,"sender":"123","mine":false,"hidden":false,"timestamp":Utc::now().to_rfc3339(),"text":"Fixture\n line"}}])
    }
    fn fixture() -> Controller {
        let mut c = Controller::new(crate::i18n::Lang::new("en"));
        c.snapshot = Json::from_value(&game("fixture-store", "first"));
        c.guide_display.status = crate::native_overlay::DisplayCapability::Ready;
        c.game_notices.reset(owner(&c.snapshot));
        c.game_notices.show = true;
        c
    }
    #[test]
    fn notice_click_mailbox_only_current_bound_unique_destination() {
        let mut c=fixture(); c.has_snapshot=true;
        c.implemented.extend([crate::core_game_invite::ACCEPT.into(),super::super::FRIENDS.into()]);
        let now=Utc::now().timestamp_millis();
        let id="a".repeat(32); let key=Key::Incoming(id.clone());
        let guid="12345678-1234-1234-1234-123456789abc";
        let binding=crate::core_game_invite::preview_avatar_key("fixture-player",&id,"123");
        let mut state=game("fixture-store","first");
        state["gameOperation"]["invitePreviews"]=json!([{"noticeId":id,"sender":"Same","avatarKey":binding,"until":now+30000,"expires":now+600000}]);
        let sync=|c:&mut Controller,s:&Value| { c.snapshot=Json::from_value(s);c.game_invites.sync(&c.snapshot); };
        sync(&mut c,&state);assert!(c.notice_destination(&key).is_none());
        let row=json!({"id":guid,"mailbox":true,"noticeId":id,"avatarKey":binding,"sender":"Same","expires":now+600000});
        state["gameOperation"]["incomingInvites"]=json!([row]);sync(&mut c,&state);
        let original=c.notice_destination(&key).unwrap();
        assert!(c.notice_destination(&Key::Message{peer:"123".into(),id:id.clone()}).is_none());
        let receipt=c.game_invite_notice_receipt(&id).unwrap();c.remember_game_invite_notice(receipt);
        assert!(c.overlay_invites().is_empty());assert_eq!(c.notice_destination(&key).as_ref(),Some(&original));
        for case in ["duplicate","expired","mismatch","operation","account","missing"] {
            let mut changed=state.clone();let op=&mut changed["gameOperation"];
            match case {
                "duplicate"=>op["incomingInvites"]=json!([row,row]),
                "expired"=>op["incomingInvites"][0]["expires"]=json!(now-1),
                "mismatch"=>op["invitePreviews"][0]["avatarKey"]=json!("b".repeat(32)),
                "operation"=>op["id"]=json!("second"),
                "account"=>changed["auth"]["player"]=json!("other"),
                _=>op["incomingInvites"]=json!([]),
            }
            sync(&mut c,&changed);assert!(c.notice_destination(&key).is_none(),"{case}");sync(&mut c,&state);
        }
        state["gameOperation"]["invitePreviews"]=json!([]);
        state["gameOperation"]["incomingInvites"]=json!([{"id":guid,"noticeId":id,"sender":"Same","senderXuid":"123","expires":now+600000}]);
        sync(&mut c,&state);assert_eq!(c.notice_destination(&key),Some(original));
        c.game_notices.reset(None);assert!(c.notice_destination(&key).is_none());
    }
    #[test]
    fn invitation_avatar_matches_only_the_current_sender() {
        let mut c = fixture();
        let mut snapshot = game("fixture-store", "first");
        snapshot["gameOperation"]["incomingInvites"] = json!([{"id":"offer","senderXuid":"123"}]);
        snapshot["partyVoice"] = json!({"phase":"idle","session":"4"});
        c.snapshot = Json::from_value(&snapshot);
        c.has_snapshot = true;
        c.implemented.extend(
            crate::core_party::METHODS
                .iter()
                .copied()
                .chain([
                    crate::core_social::PARTY_ACTIVE,
                    crate::core_social::PARTY_INVITES,
                ])
                .map(str::to_owned),
        );
        let url = "https://gamerpic.xboxlive.com/sender.png";
        c.notifications.friends = Some(Json::from_value(&json!([
            {"xuid":"456","gamertag":"Same","avatarUrl":"https://gamerpic.xboxlive.com/other.png"},
            {"xuid":"123","gamertag":"Same","avatarUrl":url}
        ])));
        let image = slint::Image::from_rgba8(slint::SharedPixelBuffer::new(4, 4));
        c.images
            .insert_fixture(format!("nexus-thumb:nexus-avatar:{url}"), image);
        let wall = Utc::now().timestamp_millis();
        c.observe_party_invites(Some(&[]));
        let mut offer = json!({"selection":"a".repeat(64),"expiresAt":wall+60000,"gamertag":"Same","senderXuid":"123"});
        c.observe_party_invites(Some(std::slice::from_ref(&offer)));
        let id = c
            .party_notices
            .pending(true, Instant::now(), wall)
            .pop()
            .unwrap();
        for key in [Key::Party(id.clone()), Key::Incoming("offer".into())] {
            assert_eq!(c.notice_peer(&key), Some("123"));
            c.game_notices.record(
                key,
                Notice {
                    kind: NoticeKind::Invitation,
                    title: "Xbox Party".into(),
                    body: "Same".into(),
                    avatar: None,
                },
            );
            assert!(c.prepare_notice_avatar());
            assert!(
                c.game_notices
                    .queued
                    .pop_front()
                    .unwrap()
                    .1
                    .avatar
                    .is_some()
            );
        }
        c.party_notices.sync(Some("another".into()));
        assert!(c.notice_peer(&Key::Party(id)).is_none());
        offer["senderXuid"] = json!("me");
        c.observe_party_invites(Some(&[]));
        c.observe_party_invites(Some(&[offer]));
        let id = c
            .party_notices
            .pending(true, Instant::now(), wall)
            .pop()
            .unwrap();
        assert!(c.notice_peer(&Key::Party(id)).is_none());
    }

    #[test]
    fn party_invitation_overlay_prefers_one_delivery_and_only_falls_back_before_presentation() {
        for presented in [true, false] {
            let mut c = fixture();
            let mut snapshot = game("fixture-store", "first");
            snapshot["partyVoice"] = json!({"phase":"idle","session":"4"});
            c.snapshot = Json::from_value(&snapshot);
            c.has_snapshot = true;
            c.implemented.extend(crate::core_party::METHODS.iter().copied().chain([
                crate::core_social::PARTY_ACTIVE, crate::core_social::PARTY_INVITES,
            ]).map(str::to_owned));
            c.observe_party_invites(Some(&[]));
            let wall = Utc::now().timestamp_millis();
            c.observe_party_invites(Some(&[json!({"selection":"a".repeat(64),"expiresAt":wall + 60_000})]));
            let id = c.party_notices.pending(true, Instant::now(), wall).pop().unwrap();
            c.game_notices.record(Key::Party(id.clone()), Notice {
                kind: NoticeKind::Invitation, title: "Party invitation".into(), body: "Fixture".into(), avatar: None,
            });
            assert!(c.game_notices.seen.is_empty(), "Party receipt must not consume game notice history");
            c.notify_party_invites(false, |_, _| panic!("queued overlay owns delivery"));
            c.game_notices.queued.pop_front();
            c.game_notices.party_receipt = Some(id);
            c.notify_party_invites(false, |_, _| panic!("in-flight overlay owns delivery"));
            c.finish_party_overlay_notice(presented);
            let mut desktop = 0;
            c.notify_party_invites(false, |_, _| { desktop += 1; None });
            assert_eq!(desktop, usize::from(!presented));
            c.notify_party_invites(false, |_, _| panic!("no repeat after presentation or fallback"));
        }
    }

    #[test]
    fn game_notice_sender_lookup_pins_request_account_and_xuid() {
        let mut c = fixture();
        let mut rows = inbox("unlisted");
        rows[0]["gamertag"] = "Xbox player".into();
        rows[0]["lastMessage"]["text"] = "První řádek\nAhoj\u{202e} světe!".into();
        c.bind_game_notice_inbox("read-inbox");
        c.receive_game_notice_inbox("read-inbox", &rows);
        assert_eq!(c.game_notices.queued[0].1.body, "První řádek Ahoj světe!");
        assert!(c.game_notices.queued[0].1.title.is_empty());
        c.game_notices.sender_request = Some(SenderRequest {
            id: "request".into(),
            peer: "123".into(),
            expires: Instant::now() + LOOKUP_WAIT,
        });
        c.game_notice_sender_reply(
            "unrelated",
            true,
            &json!({"xuid":"123","gamertag":"Wrong request"}),
        );
        assert!(c.game_notices.queued[0].1.title.is_empty());
        c.game_notice_sender_reply(
            "request",
            true,
            &json!({"xuid":"123","gamertag":"Actual player#12","avatarUrl":"https://gamerpic.xboxlive.com/fixture.png"}),
        );
        assert_eq!(c.game_notices.queued[0].1.title, "Actual player#12");
        assert_eq!(c.notice_avatar_url("123"), Some("https://gamerpic.xboxlive.com/fixture.png"));
        assert!(c.notifications.reads.is_empty());
        rows[0]["lastMessage"]["id"] = "second".into();
        c.game_notices.sender_names.clear();
        c.bind_game_notice_inbox("second");
        c.receive_game_notice_inbox("second", &rows);
        c.game_notices.sender_request = Some(SenderRequest {
            id: "other-player".into(),
            peer: "123".into(),
            expires: Instant::now() + LOOKUP_WAIT,
        });
        c.game_notice_sender_reply(
            "other-player",
            true,
            &json!({"xuid":"999","gamertag":"Wrong player","avatarUrl":"https://gamerpic.xboxlive.com/wrong.png"}),
        );
        assert_eq!(c.notice_avatar_url("123"), Some("https://gamerpic.xboxlive.com/fixture.png"));
        assert!(c.notice_avatar_url("999").is_none());
        assert_eq!(c.game_notices.queued[1].1.title, "New Xbox message");
        assert!(c.game_notices.sender_names.is_empty());
        c.game_notices.sender_request = Some(SenderRequest {
            id: "outdated".into(),
            peer: "123".into(),
            expires: Instant::now() + LOOKUP_WAIT,
        });
        c.snapshot = Json::from_value(&game("new-store", "first"));
        c.check_game_notice_scope();
        c.game_notice_sender_reply(
            "outdated",
            true,
            &json!({"xuid":"123","gamertag":"Old account sender"}),
        );
        assert!(c.game_notices.queued.is_empty() && c.game_notices.sender_names.is_empty());
    }
    #[test]
    fn game_notice_late_verified_sender_is_cached_but_read_previews_are_discarded() {
        let mut c = fixture();
        let mut rows = inbox("first");
        rows[0]["gamertag"] = "Xbox player".into();
        c.bind_game_notice_inbox("first");
        c.receive_game_notice_inbox("first", &rows);
        c.game_notices.sender_request = Some(SenderRequest {
            id: "late".into(),
            peer: "123".into(),
            expires: Instant::now() - Duration::from_secs(1),
        });
        c.resolve_notice_sender("123", None);
        c.notifications
            .remember([crate::notifications::message_key("123", "first")]);
        c.discard_stale_message_notices();
        assert!(c.game_notices.queued.is_empty());
        c.game_notice_sender_reply(
            "late",
            true,
            &json!({"xuid":"123","gamertag":"Late verified name"}),
        );
        rows[0]["lastMessage"]["id"] = "second".into();
        c.bind_game_notice_inbox("second");
        c.receive_game_notice_inbox("second", &rows);
        assert_eq!(c.game_notices.queued[0].1.title, "Late verified name");
    }

    #[test]
    fn game_notice_body_is_bounded_plain_text() {
        assert_eq!(preview("\t A\n B \r C ", 10), "A B C");
        assert_eq!(preview("Červená louka", 7), "Červená…");
        assert!(preview(&"č".repeat(4096), 180).chars().count() <= 181);
    }

    fn preview_priority(count: usize, last_slot: bool, hidden: bool) {
        let mut c = fixture();
        let wall = Utc::now().timestamp_millis();
        let mut state = game("fixture-store", "first");
        state["games"] = json!([{"id":"fixture","title":"Inert game"}]);
        state["partyVoice"] = json!({"phase":"idle","session":"4"});
        c.has_snapshot = true;
        c.implemented.extend(crate::core_party::METHODS.iter().copied().chain([
            crate::core_social::PARTY_ACTIVE, crate::core_social::PARTY_INVITES, crate::core_game_invite::ACCEPT,
        ]).map(str::to_owned));
        let previews = (0..count).map(|i|json!({"noticeId":format!("{i:032x}"),"sender":"Friend","until":wall+30000,"expires":wall+600000})).collect::<Vec<_>>();
        state["gameOperation"]["invitePreviews"] = json!(previews);
        c.snapshot = Json::from_value(&state);
        c.game_invites.sync(&c.snapshot);
        c.observe_party_invites(Some(&[]));
        c.observe_party_invites(Some(&[json!({"selection":"a".repeat(64),"expiresAt":wall+60000})]));
        let party = c.party_notices.pending(true, Instant::now(), wall).pop().unwrap();
        let initial = if last_slot { MAX_SEEN - 1 } else { 0 };
        c.game_notices.seen.extend((0..initial).map(|i| Key::Message { peer:"fixture".into(), id:i.to_string() }));
        // Simulate a busy worker: accumulate two ticks without draining the queue.
        c.game_notices.show = !hidden;
        c.queue_invite_notices();
        c.game_notices.show = true;
        let live = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        // A dropped preview must not suppress a live offer with that same hash.
        let key = if count > MAX_QUEUE { format!("{MAX_QUEUE:032x}") } else { "f".repeat(32) };
        state["gameOperation"]["incomingInvites"] = json!([{"id":live,"noticeId":key,"sender":"Friend","expires":wall+600000}]);
        c.snapshot = Json::from_value(&state);
        c.game_invites.sync(&c.snapshot);
        c.queue_invite_notices();
        c.game_notices.record(Key::Party(party.clone()), Notice {
            kind: NoticeKind::Invitation, title:"Party".into(), body:"Fixture".into(), avatar:None,
        });
        assert!(c.game_notices.owns_invite(live));
        assert!(c.game_notices.owns_party_invite(&party));
        assert_eq!(c.game_notices.queued[0].0, Key::Incoming(live.into()));
        assert_eq!(c.game_notices.queued[1].0, Key::Party(party));
        assert_eq!(c.game_notices.seen.len(), initial + 1);
        assert!(c.game_notices.queued.len() <= MAX_QUEUE);
        c.notify_incoming_invites(|_, _| panic!("real invite lost the native route"));
        c.notify_party_invites(false, |_, _| panic!("party lost the native route"));
    }

    #[test] fn game_notice_invite_partial_priority() { preview_priority(2, false, false); }
    #[test] fn game_notice_invite_full_priority() { preview_priority(MAX_QUEUE, false, false); }
    #[test] fn game_notice_invite_hidden_budget() { preview_priority(1, true, true); }
    #[test] fn game_notice_invite_full_budget() { preview_priority(MAX_QUEUE + 1, true, false); }

    #[test]
    fn game_notice_invite_preview_history_is_bounded_and_reset_separately() {
        let mut c = fixture();
        for i in 0..300 {
            c.game_notices.record(Key::Incoming(format!("{i:032x}")), Notice {
                kind: NoticeKind::Invitation, title:"Preview".into(), body:"Fixture".into(), avatar:None,
            });
        }
        assert_eq!(c.game_notices.seen_previews.len(), 256);
        assert!(c.game_notices.seen.is_empty());
        assert_eq!(c.game_notices.queued.len(), MAX_QUEUE);
        let mut enqueue = |key, kind| c.game_notices.record(key, Notice {
            kind, title:"Fixture".into(), body:"Fixture".into(), avatar:None,
        });
        enqueue(Key::Message { peer:"fixture".into(), id:"message".into() }, NoticeKind::Message);
        enqueue(Key::Achievement(AchievementKey { operation:"op".into(), game:"game".into(), player:"player".into(), id:"award".into() }),
            NoticeKind::Achievement { score:Some(10), header:"Fixture".into() });
        enqueue(Key::Incoming("live".into()), NoticeKind::Invitation);
        assert!(matches!(c.game_notices.queued[0].0, Key::Incoming(ref id) if id == "live"));
        assert!(matches!(c.game_notices.queued[1].0, Key::Achievement(_)));
        assert!(matches!(c.game_notices.queued[2].0, Key::Message { .. }));
        assert!(c.game_notices.queued[3].0.passive_invite());
        c.game_notices.reset(None);
        assert!(c.game_notices.seen_previews.is_empty());
    }

    #[test]
    fn game_notice_invite_passive_preview_upgrades_before_during_and_after_display() {
        let key = "0123456789abcdef0123456789abcdef";
        let id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        for stage in ["queued", "drawing", "presented", "withdrawn"] {
            let mut c = fixture();
            c.implemented.push(crate::core_game_invite::ACCEPT.into());
            let mut state = game("fixture-store", "first");
            state["games"] = json!([{"id":"fixture","title":"Inert game"}]);
            let now = Utc::now().timestamp_millis();
            state["gameOperation"]["invitePreviews"] = json!([{"noticeId":key,"sender":"Friend","until":now+30000,"expires":now+600000}]);
            c.snapshot = Json::from_value(&state);
            c.game_invites.sync(&c.snapshot);
            c.queue_invite_notices(); c.queue_invite_notices();
            assert_eq!(c.game_notices.queued.len(), 1);
            assert!(c.game_notices.owns_invite(key));
            assert!(c.incoming_invite_rows().is_empty());
            c.notify_incoming_invites(|_, _| panic!("preview has no desktop action"));
            if matches!(stage, "drawing" | "presented") {
                c.game_notices.queued.clear();
                let receipt = c.game_invite_notice_receipt(key).unwrap();
                if stage == "drawing" { c.game_notices.invite_receipt = Some(receipt); }
                else { c.remember_game_invite_notice(receipt); }
            }
            state["gameOperation"]["invitePreviews"] = json!([]);
            if stage != "withdrawn" {
                state["gameOperation"]["incomingInvites"] = json!([{"id":id,"noticeId":key,"sender":"Friend","expires":now+600000}]);
            }
            c.snapshot = Json::from_value(&state);
            c.game_invites.sync(&c.snapshot);
            c.queue_invite_notices();
            assert!(!c.game_notices.owns_invite(key));
            assert_eq!(c.incoming_invite_rows().len(), usize::from(stage != "withdrawn"));
            assert_eq!(c.game_notices.owns_invite(id), stage == "queued");
            c.notify_incoming_invites(|_, _| panic!("no duplicate"));
            if stage == "drawing" {
                c.game_notices.invite_receipt = None; // worker failed before presentation
                c.queue_invite_notices();
                assert!(c.game_notices.owns_invite(id));
            }
        }
    }

    #[test]
    fn game_notice_invite_routes_to_native_or_desktop_once() {
        let mut c = fixture();
        let id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let mut state = game("fixture-store", "first");
        state["games"] = json!([{"id":"fixture","title":"Inert game"}]);
        state["gameOperation"]["incomingInvites"] = json!([{"id":id,"sender":"Inert player","expires":Utc::now().timestamp_millis()+60000}]);
        c.snapshot = Json::from_value(&state);
        c.game_invites.sync(&c.snapshot);
        c.implemented.push(crate::core_game_invite::ACCEPT.into());
        let make = || Notice {
            kind: NoticeKind::Invitation,
            title: "Invitation".into(),
            body: "Test fixture".into(),
            avatar: None,
        };
        let mut desktop = 0;
        assert_eq!(c.game_notice_invites().len(), 1);
        c.game_notices.record(Key::Incoming(id.into()), make());
        c.notify_incoming_invites(|_, _| {
            desktop += 1;
            Some(5)
        });
        assert_eq!(desktop, 0);
        // Stopping a drawing worker does not release its route until it settles.
        c.game_notices.queued.clear();
        c.game_notices.showing = Some(Key::Incoming(id.into()));
        c.game_notices.show = false;
        c.notify_incoming_invites(|_, _| {
            desktop += 1;
            Some(5)
        });
        assert_eq!(desktop, 0);
        // An unpresented, settled worker now releases it for desktop fallback.
        c.game_notices.showing = None;
        c.notify_incoming_invites(|_, _| {
            desktop += 1;
            Some(5)
        });
        c.notify_incoming_invites(|_, _| {
            desktop += 1;
            Some(5)
        });
        assert_eq!(desktop, 1);
        assert!(c.game_notice_invites().is_empty());
        state["gameOperation"]["id"] = "second".into();
        c.snapshot = Json::from_value(&state);
        c.game_invites.sync(&c.snapshot);
        c.remember_game_invite_notice(c.game_invite_notice_receipt(id).unwrap()); // Submitted frame, not just a render request.
        c.notify_incoming_invites(|_, _| {
            desktop += 1;
            Some(6)
        });
        assert_eq!(desktop, 1);
    }

    #[test]
    fn game_notice_invite_does_not_popup_again_after_game_restart() {
        const FIRST: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        const REPLAY: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeef";
        for desktop in [false, true] {
            let mut c = fixture();
            c.implemented.push(crate::core_game_invite::ACCEPT.into());
            let mut state = game("fixture-store", "first");
            state["games"] = json!([{"id":"fixture","title":"Inert game"}]);
            state["gameOperation"]["incomingInvites"] = json!([{
                "id": FIRST, "noticeId": "0123456789abcdef0123456789abcdef", "sender": "Friend",
                "expires": Utc::now().timestamp_millis() + 600_000,
            }]);
            c.snapshot = Json::from_value(&state);
            c.game_invites.sync(&c.snapshot);
            assert_eq!(c.game_notice_invites().len(), 1);
            let late_receipt = if desktop {
                c.notify_incoming_invites(|_, _| Some(1));
                assert!(c.game_notice_invites().is_empty());
                None
            } else {
                c.game_invite_notice_receipt(FIRST)
            };

            c.game_invites.sync(&Json::from_value(&json!({}))); // Game stopped.
            state["gameOperation"]["id"] = "second".into();
            state["gameOperation"]["incomingInvites"][0]["id"] = REPLAY.into();
            c.snapshot = Json::from_value(&state);
            c.game_invites.sync(&c.snapshot);
            if let Some(receipt) = late_receipt {
                // The old rendering worker can report its final frame after
                // the new launch has supplied different Join row IDs.
                c.remember_game_invite_notice(receipt);
            }
            assert!(c.game_notice_invites().is_empty());
            c.notify_incoming_invites(|_, _| panic!("a shown invite must not use desktop fallback after restart"));
            let rows = c.incoming_invite_rows();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id.as_str(), REPLAY);
            assert!(rows[0].enabled);

            state["gameOperation"]["incomingInvites"][0]["id"] = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeed".into();
            state["gameOperation"]["incomingInvites"][0]["noticeId"] = "abcdef0123456789abcdef0123456789".into();
            c.snapshot = Json::from_value(&state);
            c.game_invites.sync(&c.snapshot);
            assert_eq!(c.game_notice_invites().len(), 1);
        }
    }
    #[test]
    fn message_alerts_seed_silently_then_route_fresh_unread_exactly_once() {
        let mut c = fixture();
        c.notifications.sync(&c.snapshot);
        let now=Utc::now();
        let at=|id,date:DateTime<Utc>| {
            let mut rows=inbox(id);
            rows[0]["lastMessage"]["timestamp"]=json!(date.to_rfc3339());
            rows
        };
        let mut desktop=Vec::new();
        let mut sink=|heading:&str,body:&str|desktop.push((heading.to_owned(),body.to_owned()));
        let skewed=at("baseline", now+chrono::TimeDelta::seconds(1));
        c.bind_game_notice_inbox("seed");
        c.offer_message_alerts("seed", &skewed, now, &mut sink);
        assert!(c.game_notices.queued.is_empty());
        let next=now+chrono::TimeDelta::seconds(2);
        c.game_notices.show=false;
        c.offer_message_alerts("duplicate-baseline",&skewed,next,&mut sink);
        let visible=at("new",next);
        let mut hidden=at("hidden",next);
        hidden[0]["lastMessage"]["hidden"]=json!(true);
        c.offer_message_alerts("restricted",&hidden,next,&mut sink);
        c.notifications.reads.push(crate::notifications::message_key("123","read-in-chat"));
        c.offer_message_alerts("read",&at("read-in-chat",next),next,&mut sink);
        c.offer_message_alerts("normal",&visible,next,&mut sink);
        c.game_notices.show=true;
        c.bind_game_notice_inbox("repeat");
        c.offer_message_alerts("repeat",&visible,next,&mut sink);
        assert!(c.game_notices.queued.is_empty(),"Desktop delivery must not repeat in the overlay");
        c.bind_game_notice_inbox("in-game");
        c.offer_message_alerts("in-game",&at("other",next),next,&mut sink);
        assert_eq!(c.game_notices.queued.len(),1);
        assert_eq!(c.game_notices.queued[0].1.body,"Fixture line");
        c.game_notices.show=false;
        c.offer_message_alerts("repeat-desktop",&at("other",next),next,&mut sink);
        c.snapshot=Json::from_value(&game("new-store","second"));
        c.notifications.sync(&c.snapshot);
        c.offer_message_alerts("new-scope-baseline",&at("different-account",next),next,&mut sink);
        assert_eq!(desktop,vec![("New Xbox message".to_owned(),"From Friend".to_owned())]);
    }

    #[test]
    fn message_alerts_baseline_never_replays_after_clock_or_unread_changes() {
        let mut c = fixture();
        c.notifications.sync(&c.snapshot);
        c.game_notices.show=false;
        let now=Utc::now();
        let row=|id,seconds| {
            let mut rows=inbox(id);
            rows[0]["lastMessage"]["timestamp"]=json!((now+chrono::TimeDelta::seconds(seconds)).to_rfc3339());
            rows[0].clone()
        };
        let future=row("future-clock",60);
        let long_future=row("long-future-clock",240);
        let mut formerly_read=row("formerly-read",5);
        formerly_read["unread"]=json!(false);
        let mut invalid_sender=row("invalid-sender",60);
        invalid_sender["lastMessage"]["sender"]=json!("456");
        let mut outgoing=row("outgoing",60);
        outgoing["lastMessage"]["mine"]=json!(true);
        let delivered=std::cell::Cell::new(0);
        let sink=|_:&str,_:&str| delivered.set(delivered.get()+1);
        c.offer_message_alerts("seed",&json!([future,long_future,formerly_read,invalid_sender,outgoing]),now,sink);
        assert_eq!(delivered.get(),0);
        formerly_read["unread"]=json!(true);
        let soon=now+chrono::TimeDelta::seconds(45);
        c.offer_message_alerts("second",&json!([future,formerly_read,invalid_sender,outgoing]),soon,sink);
        assert_eq!(delivered.get(),0,"Time and unread changes are not new messages");
        let much_later=now+chrono::TimeDelta::seconds(225);
        c.offer_message_alerts("later",&json!([long_future]),much_later,sink);
        assert_eq!(delivered.get(),0,"The initial identities outlast rolling recent dedup");
        let fresh=json!([row("actually-new",225)]);
        c.offer_message_alerts("fresh",&fresh,much_later,sink);
        c.offer_message_alerts("repeat",&fresh,much_later,sink);
        assert_eq!(delivered.get(),1,"A genuinely new valid inbound message is offered exactly once");
    }

    #[test]
    fn game_notice_admits_only_fresh_unread_incoming_and_never_duplicates() {
        let mut c = fixture();
        let mut rows = inbox("first");
        c.bind_game_notice_inbox("read-one");
        c.receive_game_notice_inbox("wrong-id", &rows);
        assert!(c.game_notices.queued.is_empty());
        c.receive_game_notice_inbox("read-one", &rows);
        assert_eq!(c.game_notices.queued[0].1.body, "Fixture line");
        assert!(c.notifications.reads.is_empty());
        assert_eq!(c.game_notices.queued[0].1.title, "Friend");
        c.bind_game_notice_inbox("duplicate");
        c.receive_game_notice_inbox("duplicate", &rows);
        assert_eq!(c.game_notices.queued.len(), 1);
        for (flag, value) in [
            ("hidden", json!(true)),
            ("mine", json!(true)),
            ("sender", json!("456")),
            ("timestamp", json!("2001-01-01T00:00:00Z")),
        ] {
            rows = inbox(flag);
            rows[0]["lastMessage"][flag] = value;
            c.bind_game_notice_inbox("rejected");
            c.receive_game_notice_inbox("rejected", &rows);
            assert_eq!(c.game_notices.queued.len(), 1);
        }
        c.bind_game_notice_inbox("expired-owner");
        c.snapshot = Json::from_value(&game("another-store", "first"));
        c.check_game_notice_scope();
        c.receive_game_notice_inbox("expired-owner", &inbox("late"));
        assert!(c.game_notices.queued.is_empty() && c.game_notices.owner.is_none());
    }
    #[test]
    fn game_notice_queue_is_bounded_and_keeps_invitation_priority() {
        let mut c = fixture();
        for i in 0..10 {
            c.bind_game_notice_inbox("fixture");
            c.receive_game_notice_inbox("fixture", &inbox(&i.to_string()));
        }
        assert_eq!(c.game_notices.queued.len(), MAX_QUEUE);
        c.game_notices.record(
            Key::Incoming("offer".into()),
            Notice {
                kind: NoticeKind::Invitation,
                title: "Offer".into(),
                body: "Test".into(),
                avatar: None,
            },
        );
        assert_eq!(c.game_notices.queued.len(), MAX_QUEUE);
        assert_eq!(
            c.game_notices.queued.front().unwrap().1.kind,
            NoticeKind::Invitation
        );
        c.advance_game_notices(false, false);
        assert!(c.game_notices.queued.is_empty());
    }
}
