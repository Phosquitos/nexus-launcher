//! Main Social UI for incoming invitations. Only opaque IDs reach IPC.
use super::*;
use crate::core_game_invite::{valid_id, ACCEPT};
use std::collections::VecDeque;

const MAX_ROWS: usize = 32;
const MAX_IDS_PER_LAUNCH: usize = 128;
const MAX_SHOWN_NOTICES: usize = 256;
const FIRST_FOCUS: i32 = 14400;
const FIRST_MAILBOX_FOCUS: i32 = 27000;
const MAX_MAILBOX_IDS: usize = 256;
const FAILURE: &str = "ui.the_invitation_could_not_be_processed_check_that_0e251ae";
pub(super) const CHAT_INBOX: &str = "chat-game-invite-inbox";

#[cfg(test)]
mod mailbox_regressions {
    use super::*;
    use slint::ComponentHandle;

    fn setup() -> (Controller, App, Value) {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        struct TestPlatform(std::rc::Rc<MinimalSoftwareWindow>);
        impl slint::platform::Platform for TestPlatform {
            fn create_window_adapter(&self) -> Result<std::rc::Rc<dyn slint::platform::WindowAdapter>,slint::PlatformError> { Ok(self.0.clone()) }
        }
        slint::platform::set_platform(Box::new(TestPlatform(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer)))).unwrap();
        let ui=App::new().unwrap();ui.show().unwrap();
        let mut c=Controller::new(crate::i18n::Lang::new("en"));
        c.implemented.push(ACCEPT.into());
        let data=json!({"settings":{"firstRunCompleted":true},"auth":{"stored":true,"username":"fixture"},
            "games":[{"id":"demo","title":"Fixture"}],"gameOperation":{"kind":"launch","status":"running","id":"demo-run","gameId":"demo","offline":false}});
        c.apply_snapshot(&ui,&data);
        (c,ui,data)
    }
    fn offer(n:usize,mailbox:bool,expires:i64)->Value {
        let key=format!("{n:032x}");
        let mut row=json!({"id":format!("11111111-2222-3333-4444-{n:012x}"),"sender":"Fixture","expires":expires,"noticeId":key});
        if mailbox {
            row["mailbox"]=json!(true);
            row["avatarKey"]=json!(crate::core_game_invite::preview_avatar_key("fixture",&key,"45"));
        } else {row["senderXuid"]=json!("45");}
        row
    }
    fn apply(c:&mut Controller,data:&mut Value,rows:Vec<Value>) {
        data["gameOperation"]["incomingInvites"]=json!(rows);
        c.snapshot=Json::from_value(data);c.game_invites.sync(&c.snapshot);
    }
    #[test]
    fn mailbox_v1_withdrawn_batches_preserve_full_live_capacity() {
        let (mut c,ui,mut data)=setup();let (wire,frames)=Wire::capturing_for_tests();
        let end=chrono::Utc::now().timestamp_millis()+600000;
        let mut tokens=std::collections::HashSet::new();
        for batch in 0..8 {
            apply(&mut c,&mut data,(0..32).map(|i|offer(batch*32+i,true,end)).collect());
            let rows=c.incoming_invite_rows();assert_eq!(rows.len(),32);
            for row in rows {assert!(tokens.insert(row.focus_id));}
            apply(&mut c,&mut data,vec![]);assert!(c.incoming_invite_rows().is_empty());
            if batch==3 {
                let first=offer(256,false,end);let id=first["id"].as_str().unwrap();
                apply(&mut c,&mut data,vec![first.clone()]);
                assert_eq!(c.incoming_invite_rows().len(),1,"first live after 4 x 32 withdrawn mailbox IDs");
                assert_eq!(c.game_notice_invites()[0].0,id);
                assert_eq!(c.friend_invitations(["45"].into_iter())["45"].id,id);
                let stale=offer(0,true,end);c.queue_incoming_invite(&ui,&wire,stale["id"].as_str().unwrap(),"demo-run");
                assert!(frames.try_recv().is_err());
                c.queue_incoming_invite(&ui,&wire,id,"demo-run");let frame=frames.try_recv().unwrap();
                let sent:Value=serde_json::from_slice(&frame[4..]).unwrap();assert_eq!(sent["args"][2],id);
                let request=sent["id"].as_str().unwrap();wire.complete_request(request);
                c.response(&ui,&wire,request,true,&json!({"queued":true}),None);
                apply(&mut c,&mut data,vec![first]);assert!(c.incoming_invite_rows().is_empty());
            }
        }
        for n in 257..384 {
            apply(&mut c,&mut data,vec![offer(n,false,end)]);
            let rows=c.incoming_invite_rows();assert_eq!(rows.len(),1);assert!(rows[0].enabled);
            assert!(tokens.insert(rows[0].focus_id));assert_eq!(rows[0].focus_id,FIRST_FOCUS+(n-256) as i32);
        }
        assert!(frames.try_recv().is_err());
    }
    fn check_upgrade(earlier:bool) {
        let (mut c,ui,mut data)=setup();let now=chrono::Utc::now().timestamp_millis();
        let old=now+120000;let full=if earlier {now+60000}else{now+240000};
        let preview=offer(1,true,old);let live=offer(1,false,full);
        apply(&mut c,&mut data,vec![preview.clone()]);let token=c.incoming_invite_rows()[0].focus_id;
        apply(&mut c,&mut data,vec![live.clone()]);assert_eq!(c.incoming_invite_rows()[0].focus_id,token);
        assert_eq!(c.game_invites.pins[0].expires,full);assert!(!c.game_invites.pins[0].mailbox);
        assert_eq!(c.game_invites.slots[0].notice_until,full+999-full%1000);
        if earlier {apply(&mut c,&mut data,vec![]);}
        c.expire_friend_invites(&ui,old.min(full)+1);
        assert_eq!(c.friend_invitations(["45"].into_iter()).is_empty(),earlier);
        apply(&mut c,&mut data,vec![preview]);assert!(c.incoming_invite_rows().is_empty());
    }
    #[test] fn mailbox_v1_shorter_live_upgrade(){check_upgrade(true);}
    #[test] fn mailbox_v1_longer_live_upgrade(){check_upgrade(false);}

    #[test]
    fn mailbox_v1_pressed_id_requires_exact_notice_and_sender() {
        let (mut c,ui,mut data)=setup();let (wire,frames)=Wire::capturing_for_tests();
        let end=chrono::Utc::now().timestamp_millis()+60000;
        let live=offer(1,false,end);let id=live["id"].as_str().unwrap();
        apply(&mut c,&mut data,vec![offer(1,true,end)]);
        let token=c.incoming_invite_rows()[0].focus_id;
        for (field,value) in [("senderXuid",json!("46")),("noticeId",json!("a".repeat(32)))] {
            let mut other=live.clone();other[field]=value;
            apply(&mut c,&mut data,vec![other]);assert!(c.incoming_invite_rows().is_empty());
            c.queue_incoming_invite(&ui,&wire,id,"demo-run");assert!(frames.try_recv().is_err());
        }
        apply(&mut c,&mut data,vec![live.clone()]);assert_eq!(c.incoming_invite_rows()[0].focus_id,token);
        c.queue_incoming_invite(&ui,&wire,id,"demo-run");assert!(frames.try_recv().is_ok());
        apply(&mut c,&mut data,vec![live]);assert!(c.incoming_invite_rows().is_empty());
    }
}

#[derive(Default)]
pub(super) struct ChatMailbox {
    account: Option<(String, String)>,
    request: Option<String>,
    next: Option<std::time::Instant>,
    rows: Option<Json>,
}

fn chat_account(snapshot: &Json) -> Option<(String, String)> {
    let auth = snapshot.child("auth")?;
    if auth.flag("stored") != Some(true) || auth.flag("running") == Some(true) { return None; }
    let valid = |s: &&str| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control);
    let store = auth.text("username").filter(valid)?;
    let player = Some(auth.text("player").unwrap_or(store)).filter(valid)?;
    Some((store.to_owned(), player.to_owned()))
}

pub(super) fn join_label(lang: &crate::i18n::Lang) -> String {
    lang.t("native.join_fd30fe681b")
}

#[derive(PartialEq, Eq)]
pub(super) struct Owner {
    pub(super) operation: String,
    store: String,
    pub(super) player: String,
}

pub(super) fn owner(snapshot: &Json) -> Option<Owner> {
    let op = snapshot.child("gameOperation")?;
    let auth = snapshot.child("auth")?;
    if op.text("kind") != Some("launch")
        || op.text("status") != Some("running")
        || op.flag("offline") != Some(false)
        || auth.flag("stored") != Some(true)
        || auth.flag("running") == Some(true)
    {
        return None;
    }
    let store = auth.text("username").filter(|name| !name.is_empty())?;
    // As in Core: an absent dedicated role uses the signed-in Store account.
    // A present, invalid role is not permission to fall back to another user.
    let player = auth.text("player").unwrap_or(store);
    if player.is_empty() || player.len() > 512 || player.chars().any(char::is_control) {
        return None;
    }
    Some(Owner {
        operation: op.text("id").filter(|id| !id.is_empty())?.to_owned(),
        store: store.to_owned(),
        player: player.to_owned(),
    })
}

fn invite_rows(snapshot: &Json) -> impl Iterator<Item = (&str, &str, i64, Option<&str>)> {
    let now = chrono::Utc::now().timestamp_millis() as f64;
    snapshot
        .child("gameOperation")
        .into_iter()
        .flat_map(|op| op.items("incomingInvites"))
        .take(MAX_ROWS)
        .filter_map(move |row| {
            let id = row.text("id").filter(|id| valid_id(id))?;
            let expires = row
                .number("expires")
                .filter(|value| value.is_finite() && value.fract() == 0.0)?;
            if expires <= now {
                return None;
            }
            let sender = row
                .text("sender")
                .filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))?;
            let notice_key = row.text("noticeId")
                .filter(|key| key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit()));
            Some((id, sender, expires as i64, notice_key))
        })
}

fn choices(snapshot: &Json) -> impl Iterator<Item = (&str, &str)> {
    invite_rows(snapshot).map(|(id, sender, _, _)| (id, sender))
}

pub(super) fn game_title(snapshot: &Json) -> Option<&str> {
    let id = snapshot.child("gameOperation")?.text("gameId")?;
    snapshot
        .items("games")
        .iter()
        .find(|game| game.text("id") == Some(id))?
        .text("title")
        .filter(|title| {
            !title.trim().is_empty() && title.len() <= 1024 && !title.chars().any(char::is_control)
        })
}

struct Slot {
    id: String,
    focus_id: i32,
    binding: Option<String>,
    mailbox: bool,
    present: bool,
    // UI consumption on dispatch is not confirmation from the game.
    consumed: bool,
    notice_key: String,
    notice_until: i64,
    // None: not attempted. Some(None): desktop fallback unavailable or used.
    notice: Option<Option<u64>>,
}

pub(super) struct InviteNoticeReceipt {
    pub(super) key: String,
    until: i64,
}

#[derive(Debug,PartialEq,Eq)]
pub(super) struct InviteDestination {
    pub(super) token: i32,
    id: String,
    key: String,
    binding: Option<String>,
}

// Presentation only: a pin outlives a toast, not the verified operation.
struct FriendPin {
    key: String,
    binding: String,
    expires: i64,
    live: Option<String>,
    mailbox: bool,
    peer: std::cell::OnceCell<String>,
    missed_roster: std::cell::Cell<Option<u64>>,
}

#[derive(Default)]
pub(super) struct IncomingInvites {
    owner: Option<Owner>,
    // Keep button identity stable when another invite disappears above it.
    slots: Vec<Slot>,
    pins: Vec<FriendPin>,
    shown: VecDeque<(String, i64)>,
    pending: Option<(String, String)>,
    failed: bool,
}

impl IncomingInvites {
    pub(super) fn sync(&mut self, snapshot: &Json) {
        let next = owner(snapshot);
        if next != self.owner {
            *self = Self {
                owner: next,
                shown: std::mem::take(&mut self.shown),
                ..Self::default()
            };
        }
        let now = chrono::Utc::now().timestamp_millis();
        self.shown.retain(|(_, until)| *until > now);
        let Some(owner) = self.owner.as_ref() else { return };
        if let Some(op) = snapshot.child("gameOperation") {
            for row in op.items("invitePreviews").iter().take(MAX_ROWS) {
                let Some((key,_,expires)) = preview_row(row, now as f64) else { continue };
                let Some(binding) = row.text("avatarKey").filter(|s| s.len()==32 && s.bytes().all(|b| b.is_ascii_hexdigit())) else { continue };
                if self.pins.len() < MAX_SHOWN_NOTICES + self.slots.len() && !self.pins.iter().any(|p| p.key == key) {
                    self.pins.push(FriendPin { key:key.into(), binding:binding.into(), expires, live:None, mailbox:false, peer:Default::default(), missed_roster:Default::default() });
                }
            }
        }
        for slot in &mut self.slots { slot.present = false; }
        // Never recycle a pressed token. Promotion changes metadata, not the
        // original allocation band, and cannot displace an ordinary live ID.
        let mut mail_count = self.slots.iter().filter(|s| s.focus_id >= FIRST_MAILBOX_FOCUS).count();
        for (id, _, expires, notice_key) in invite_rows(snapshot) {
            let proof = mailbox_binding(snapshot, id);
            let mailbox = proof.is_some();
            let binding = proof.map(str::to_owned).or_else(|| {
                Some(crate::core_game_invite::preview_avatar_key(&owner.player, notice_key?, sender_peer(snapshot,id)?))
            });
            let key = notice_key.map(str::to_owned).unwrap_or_else(|| {
                // Older companions only have a launch-scoped row ID.
                format!("{}\0{}\0{}\0{id}", owner.operation, owner.store, owner.player)
            });
            let notice_until = expires.saturating_add(999 - expires % 1000);
            if let Some(slot) = self.slots.iter_mut().find(|slot| slot.id == id) {
                if key != slot.notice_key || binding != slot.binding || (mailbox && !slot.mailbox) { continue; }
                slot.present = true;
                if slot.mailbox == mailbox { continue; }
                slot.mailbox = false;
                slot.notice_until = notice_until;
                if let Some((_, until)) = self.shown.iter_mut().find(|(k,_)| *k == key) { *until = notice_until; }
            } else {
                let focus_id = if mailbox {
                    if mail_count >= MAX_MAILBOX_IDS { continue; }
                    mail_count += 1;
                    FIRST_MAILBOX_FOCUS + (mail_count - 1) as i32
                } else {
                    let live_count = self.slots.len() - mail_count;
                    if live_count >= MAX_IDS_PER_LAUNCH { continue; }
                    FIRST_FOCUS + live_count as i32
                };
                self.slots.push(Slot {
                    id: id.into(),
                    focus_id, binding: binding.clone(), mailbox, present: true,
                    consumed: false,
                    notice_key: key,
                    notice_until,
                    notice: None,
                });
            }
            if let (Some(key), Some(binding)) = (notice_key, binding) {
                if let Some(pin) = self.pins.iter_mut().find(|p| p.key == key) {
                    // A conflicting independent live ID keeps its standalone route.
                    if pin.binding != binding { pin.binding.clear(); pin.peer.take(); continue; }
                    pin.live = Some(id.into());
                    pin.mailbox = mailbox;
                    pin.expires = expires;
                } else {
                    self.pins.push(FriendPin { key:key.into(),binding,expires,live:Some(id.into()),mailbox,peer:Default::default(),missed_roster:Default::default() });
                }
            }
        }
    }

    fn notice_pending(&self, slot: &Slot) -> bool {
        slot.notice.is_none() && !self.consumed(&slot.notice_key) && !self.shown.iter().any(|(key, _)| *key == slot.notice_key)
    }

    fn consumed(&self, key:&str) -> bool { self.slots.iter().any(|s| s.consumed && s.notice_key == key) }

    fn remember_notice(&mut self, receipt: InviteNoticeReceipt) {
        if self.shown.iter().any(|(key, _)| *key == receipt.key) { return; }
        if self.shown.len() == MAX_SHOWN_NOTICES { self.shown.pop_front(); }
        self.shown.push_back((receipt.key, receipt.until));
    }
}

fn mailbox_binding<'a>(snapshot:&'a Json, invitation:&str) -> Option<&'a str> {
    snapshot.child("gameOperation")?.items("incomingInvites").iter().take(MAX_ROWS)
        .find(|row|row.text("id")==Some(invitation) && row.flag("mailbox")==Some(true))?.text("avatarKey")
        .filter(|s|s.len()==32 && s.bytes().all(|b|b.is_ascii_hexdigit()))
}

fn sender_peer<'a>(snapshot:&'a Json, invitation:&str) -> Option<&'a str> {
    snapshot.child("gameOperation")?.items("incomingInvites").iter().take(MAX_ROWS)
        .find(|row| row.text("id") == Some(invitation))?.text("senderXuid")
        .filter(|peer| crate::core_social::xuid(peer))
}

fn preview_row(row:&Json, now:f64) -> Option<(&str,&str,i64)> {
    let key = row.text("noticeId").filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let until = row.number("until").filter(|n| n.fract() == 0.0 && *n > now && *n <= now + 60_000.0)?;
    let expiry = row.number("expires").filter(|n| n.fract() == 0.0 && *n >= until && *n <= now + 86_400_000.0)?;
    let sender = row.text("sender").filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))?;
    Some((key, sender, expiry as i64))
}

impl Controller {
    pub(crate) fn expire_friend_invites(&mut self,ui:&App,now:i64) {
        let before = self.game_invites.pins.len();
        self.game_invites.pins.retain(|p|p.expires > now);
        if before != self.game_invites.pins.len() && self.social_open { self.paint(ui); }
    }

    pub(crate) fn friend_invitations<'a>(&self, peers: impl Iterator<Item=&'a str>)
        -> std::collections::HashMap<String,crate::generated::RuntimeInviteRow> {
        self.friend_invitations_for(peers,0)
    }

    pub(super) fn friend_invitations_for<'a>(&self, peers: impl Iterator<Item=&'a str>, preferred:i32)
        -> std::collections::HashMap<String,crate::generated::RuntimeInviteRow> {
        let mut result = std::collections::HashMap::<String,crate::generated::RuntimeInviteRow>::new();
        let Some(current) = self.incoming_owner().filter(|o| Some(*o)==owner(&self.snapshot).as_ref()) else { return result };
        if self.game_invites.pins.is_empty() { return result; }
        use std::hash::{Hash, Hasher};
        // A negative cache only. Never infer identity from this fingerprint.
        let mut roster = std::collections::hash_map::DefaultHasher::new();
        let mut counts = std::collections::HashMap::new();
        for peer in peers.take(2000).filter(|p| crate::core_social::xuid(p)) {
            peer.hash(&mut roster);
            *counts.entry(peer).or_insert(0usize) += 1;
        }
        let roster = roster.finish();
        let live = self.incoming_invite_rows();
        let now = chrono::Utc::now().timestamp_millis();
        let game = game_title(&self.snapshot).map(str::to_owned).unwrap_or_else(||self.lang.t("native.xbox_game_db4536e07e"));
        let detail = self.lang.t_values("native.invited_you_to_play_game_e88d19b520",&[("game",&game)]);
        for pin in self.game_invites.pins.iter().filter(|p| p.expires > now && !self.game_invites.consumed(&p.key)) {
            if pin.peer.get().is_none() {
                if pin.binding.is_empty() || pin.missed_roster.get()==Some(roster) { continue; }
                let mut matching = counts.keys().copied().filter(|id| crate::core_game_invite::preview_avatar_key(&current.player,&pin.key,id)==pin.binding);
                let Some(peer) = matching.next() else { pin.missed_roster.set(Some(roster)); continue };
                if matching.next().is_some() { continue; }
                let _ = pin.peer.set(peer.to_owned());
            }
            let Some(peer) = pin.peer.get().filter(|id| counts.get(id.as_str())==Some(&1)) else { continue };
            let offer = pin.live.as_ref().and_then(|id|live.iter().find(|r| r.id.as_str()==id));
            if offer.is_none() && pin.live.is_some() && !pin.mailbox { continue; }
            if let Some(old) = result.get(peer) {
                if offer.is_none() || (!old.id.is_empty() && !offer.is_some_and(|r| r.focus_id==preferred)) { continue; }
            }
            let mut row = offer.cloned().unwrap_or_default();
            row.detail = detail.as_str().into();
            result.insert(peer.clone(),row);
        }
        result
    }

    fn incoming_owner(&self) -> Option<&Owner> {
        if !self.companion_note.is_empty() || !self.implemented(ACCEPT) {
            return None;
        }
        self.game_invites.owner.as_ref()
    }

    pub(crate) fn game_notice_invites(&self) -> Vec<(String, String)> {
        if self.incoming_owner().is_none() {
            return Vec::new();
        }
        choices(&self.snapshot)
            .filter(|(id, _)| self.game_invites.slots.iter().any(|slot| slot.present && !slot.mailbox && slot.id == *id && self.game_invites.notice_pending(slot)
                && !self.game_notices.presenting_preview(&slot.notice_key)))
            .map(|(id, sender)| (id.into(), sender.into()))
            .collect()
    }

    // Native previews only. A 32-digit notice hash cannot be
    // confused with a GUID accepted by the Guide, Core or desktop fallback.
    fn preview_rows(&self) -> impl Iterator<Item = (&str, &str, i64)> {
        let now = chrono::Utc::now().timestamp_millis() as f64;
        self.incoming_owner().and_then(|_| self.snapshot.child("gameOperation")).into_iter()
            .flat_map(|op| op.items("invitePreviews")).take(MAX_ROWS).filter_map(move |row| preview_row(row,now))
            .filter(|(key,_,_)| !self.game_invites.consumed(key))
    }

    pub(super) fn overlay_invites(&self) -> Vec<(String, String)> {
        let mut rows = self.game_notice_invites();
        rows.extend(self.preview_rows().filter(|(key, _, _)| {
            !self.game_invites.slots.iter().any(|slot| slot.notice_key == *key && !slot.mailbox)
                && !self.game_invites.shown.iter().any(|(shown, _)| shown == key)
        }).map(|(key, sender, _)| (key.into(), sender.into())));
        rows
    }

    pub(super) fn game_invite_notice_receipt(&self, id: &str) -> Option<InviteNoticeReceipt> {
        if id.len() == 32 {
            let (_, _, until) = self.preview_rows().find(|(key, _, _)| *key == id)?;
            return Some(InviteNoticeReceipt { key: id.into(), until });
        }
        self.game_invites.slots.iter().find(|slot| slot.id == id).map(|slot| InviteNoticeReceipt {
            key: slot.notice_key.clone(),
            until: slot.notice_until,
        })
    }

    pub(super) fn remember_game_invite_notice(&mut self, receipt: InviteNoticeReceipt) {
        self.game_invites.remember_notice(receipt);
    }

    pub(super) fn game_invite_sender_peer(&self, invitation: &str) -> Option<&str> {
        sender_peer(&self.snapshot,invitation)
    }

    // Click routing never depends on which notice has already been presented.
    // A mailbox preview is actionable only with its matching, current offer.
    pub(super) fn invite_destination(&self, notice:&str) -> Option<InviteDestination> {
        let current=self.incoming_owner()?;
        if Some(current)!=owner(&self.snapshot).as_ref() || self.game_invites.pending.is_some() {return None;}
        let op=self.snapshot.child("gameOperation")?;
        let preview=notice.len()==32;
        let mut matches=invite_rows(&self.snapshot).filter(|(id,_,_,key)|
            if preview {*key==Some(notice)}else{*id==notice});
        let (id,_,_,key)=matches.next()?;
        if matches.next().is_some() || op.items("incomingInvites").iter().filter(|r|r.text("id")==Some(id)).count()!=1 {return None;}
        let slot=self.game_invites.slots.iter().find(|s|s.present && s.id==id)?;
        if self.game_invites.consumed(&slot.notice_key) || !self.incoming_invite_rows().iter().any(|r|r.enabled && r.focus_id==slot.focus_id) {return None;}
        if let Some(key)=key {
            if key!=slot.notice_key || op.items("incomingInvites").iter().filter(|r|r.text("noticeId")==Some(key)).count()!=1 {return None;}
        }
        if preview && slot.mailbox {
            let mut previews=op.items("invitePreviews").iter().filter(|r|r.text("noticeId")==Some(notice));
            let row=previews.next()?;
            if previews.next().is_some() || row.text("avatarKey")?!=slot.binding.as_deref()? {return None;}
            preview_row(row,chrono::Utc::now().timestamp_millis() as f64)?;
        }
        Some(InviteDestination{token:slot.focus_id,id:id.into(),key:slot.notice_key.clone(),binding:slot.binding.clone()})
    }

    fn invite_matches_chat(&self, invitation: &str, peer: &str) -> bool {
        !peer.is_empty() && self.game_invite_sender_peer(invitation) == Some(peer)
    }

    pub(super) fn incoming_invite_rows(&self) -> Vec<crate::generated::RuntimeInviteRow> {
        self.invite_rows_for(None)
    }

    pub(super) fn invite_rows_for(&self, peer: Option<&str>) -> Vec<crate::generated::RuntimeInviteRow> {
        let mut rows = Vec::new();
        if self.incoming_owner().is_none() {
            return rows;
        }
        let title = game_title(&self.snapshot)
            .map(str::to_owned)
            .unwrap_or_else(|| self.lang.t("ui.game_invitations_f9a1a45"));
        for (id, sender) in choices(&self.snapshot) {
            if peer.is_some_and(|peer| !self.invite_matches_chat(id, peer)) { continue; }
            let Some(slot) = self
                .game_invites
                .slots
                .iter()
                .find(|slot| slot.present && slot.id == id && !self.game_invites.consumed(&slot.notice_key))
            else {
                continue;
            };
            let focus_id = slot.focus_id;
            if rows
                .iter()
                .any(|row: &crate::generated::RuntimeInviteRow| row.focus_id == focus_id)
            {
                continue;
            }
            rows.push(crate::generated::RuntimeInviteRow {
                id: id.into(),
                preview_hint: Default::default(),
                title: title.clone().into(),
                detail: self
                    .lang
                    .t_values("friends.invitation_from", &[("name", sender)])
                    .into(),
                focus_id,
                enabled: self.game_invites.pending.is_none(),
            });
        }
        rows
    }

    pub(super) fn incoming_invite_failure(&self) -> String {
        if self.incoming_owner().is_some() && self.game_invites.failed {
            self.lang.t(FAILURE)
        } else {
            String::new()
        }
    }

    pub(super) fn sync_chat_invite_mailbox(&mut self) {
        let account = chat_account(&self.snapshot);
        if self.chat_invite_mailbox.account != account {
            self.chat_invite_mailbox = ChatMailbox { account, ..ChatMailbox::default() };
        }
    }

    pub(super) fn advance_chat_invite_mailbox(&mut self, ui: &App, wire: &Wire) {
        self.sync_chat_invite_mailbox();
        let now = std::time::Instant::now();
        let method = crate::core_social::GAME_INBOX_PREVIEW;
        if !self.social_open || self.social.tab != "chats" || self.social.selected.is_none()
            || self.chat_invite_mailbox.account.is_none() || self.chat_invite_mailbox.request.is_some()
            || self.chat_invite_mailbox.next.is_some_and(|next| next > now) || !self.implemented(method) {
            return;
        }
        let interval = if let Ok(request) = self.send(ui, wire, method, Vec::new(), CHAT_INBOX) {
            self.chat_invite_mailbox.request = Some(request);
            30
        } else { 1 };
        self.chat_invite_mailbox.next = Some(now + std::time::Duration::from_secs(interval));
    }

    pub(super) fn chat_invite_mailbox_reply(&mut self, ui: &App, id: &str, ok: bool, value: &Value) {
        self.sync_chat_invite_mailbox();
        if self.chat_invite_mailbox.request.as_deref() != Some(id) { return; }
        self.chat_invite_mailbox.request = None;
        if ok && value.as_array().is_some_and(|rows| rows.len() <= MAX_ROWS) {
            self.chat_invite_mailbox.rows = Some(Json::from_value(value));
        }
        self.paint(ui);
    }

    fn chat_invite_rows(&self, peer: &str) -> Vec<crate::generated::RuntimeInviteRow> {
        let mut rows = self.invite_rows_for(Some(peer));
        let has_live = !rows.is_empty();
        let active = self.snapshot.child("gameOperation")
            .filter(|op| op.text("status") == Some("running"))
            .and_then(|op| op.text("inviteInboxTitle"));
        let now = chrono::Utc::now().timestamp_millis() as f64;
        if self.chat_invite_mailbox.account.is_none() || self.chat_invite_mailbox.account != chat_account(&self.snapshot) {
            return rows;
        }
        for row in self.chat_invite_mailbox.rows.as_ref().into_iter().flat_map(|v| v.items("")) {
            if row.text("senderXuid") != Some(peer) || (row.text("titleId") == active && (has_live || row.flag("previewOnly") != Some(true)))
                || row.number("expires").is_none_or(|expires| expires <= now) {
                continue;
            }
            let title = row.text("title").filter(|s| !s.is_empty());
            let Some(name) = row.text("sender") else { continue };
            rows.push(crate::generated::RuntimeInviteRow {
                title: title.map(str::to_owned).unwrap_or_else(|| self.lang.t("native.xbox_game_db4536e07e")).into(),
                detail: self.lang.t_values("friends.invitation_from", &[("name", name)]).into(),
                preview_hint: if row.flag("previewOnly") == Some(true) { self.lang.t("native.live_invite_required").into() } else { Default::default() },
                ..Default::default()
            });
        }
        rows
    }

    pub(crate) fn paint_incoming_invites(&self, ui: &App) {
        use crate::ui::models::sync_control_rows;
        let same = |a:&crate::generated::RuntimeInviteRow,b:&crate::generated::RuntimeInviteRow| a.id == b.id && a.enabled == b.enabled;
        let operation = self.incoming_owner().map_or("", |owner| owner.operation.as_str());
        let unchanged = ui.get_social_invite_operation().as_str() == operation;
        use slint::Model;
        let mut other = self.incoming_invite_rows();
        other.retain(|r| !ui.get_social_people().iter().any(|p| p.invite.id == r.id));
        ui.set_social_incoming_invites(sync_control_rows(ui.get_social_incoming_invites(),other,|a,b| unchanged && same(a,b)));
        let chat = self.social.selected.as_deref().filter(|_| self.social.tab == "chats")
            .map_or_else(Vec::new, |peer| self.chat_invite_rows(peer));
        ui.set_social_chat_invites(sync_control_rows(ui.get_social_chat_invites(),chat,|a,b| unchanged && same(a,b)));
        ui.set_social_chat_join_game_label(self.lang.t("native.join_game_795e1fb1d1").into());
        ui.set_social_chat_start_game_hint(self.lang.t("native.open_this_game_to_join_16c8ffcfa2").into());
        ui.set_social_invite_failure(self.incoming_invite_failure().into());
        ui.set_social_invite_operation(operation.into());
        ui.set_social_invite_title(self.lang.t("ui.game_invitations_f9a1a45").into());
        ui.set_social_invite_accept(join_label(&self.lang).into());
    }

    pub(super) fn accept_incoming_invite(
        &mut self,
        ui: &App,
        wire: &Wire,
        invitation: &str,
        operation: &str,
    ) {
        if !self.social_open
            || self.social.tab != "friends"
            || ui.get_social_in_detail()
            || !self.current_input_scope(ui).starts_with("social:")
        {
            return;
        }
        self.queue_incoming_invite(ui, wire, invitation, operation);
    }

    pub(super) fn accept_chat_invite(&mut self, ui: &App, wire: &Wire, invitation: &str, operation: &str) {
        if !self.social_open || self.social.tab != "chats" || !ui.get_social_in_detail()
            || !self.current_input_scope(ui).starts_with("social:")
            || !self.social.selected.as_deref().is_some_and(|peer| self.invite_matches_chat(invitation, peer)) {
            return;
        }
        self.queue_incoming_invite(ui, wire, invitation, operation);
    }

    pub(super) fn queue_incoming_invite(
        &mut self,
        ui: &App,
        wire: &Wire,
        invitation: &str,
        operation: &str,
    ) {
        if self.game_invites.pending.is_some() {
            return;
        }
        let Some(current) = self
            .incoming_owner()
            .filter(|owner| owner.operation == operation)
        else {
            return;
        };
        if !self
            .game_invites
            .slots
            .iter()
            .any(|slot| slot.present && slot.id == invitation && !self.game_invites.consumed(&slot.notice_key))
            || !choices(&self.snapshot).any(|(id, _)| id == invitation)
        {
            return;
        }
        let args = vec![json!(operation), json!(current.player), json!(invitation)];
        self.game_invites.failed = false;
        match self.send(ui, wire, ACCEPT, args, "runtime-invite-accept") {
            Ok(id) => {
                if self.deck.captured() {
                    if let Some(guide) = &mut self.guide {guide.deck_accept = Some(id.clone());}
                }
                self.game_invites.pending = Some((id, invitation.into()));
                if let Some(slot) = self.game_invites.slots.iter_mut().find(|s|s.id == invitation) {
                    slot.consumed = true;
                }
                self.prune_invite_notices();
            }
            Err(_) => self.game_invites.failed = true,
        }
        self.paint(ui);
        self.update_guide_incoming();
    }

    pub(crate) fn notify_incoming_invites(&mut self, mut send: impl FnMut(&str, &str) -> Option<u64>) {
        let Some(game) = game_title(&self.snapshot).map(str::to_owned) else { return };
        let heading = self.lang.t("native.game_invitation_00f505a");
        for (id, sender) in self.game_notice_invites() {
            if self.game_notices.owns_invite(&id) { continue; }
            let body = self.lang.t_values(
                "native._invited_you_to_open_friends_to_accept_8dc0050",
                &[("sender", &sender), ("game", &game)],
            );
            let desktop = send(&heading, &body);
            if let Some(slot) = self.game_invites.slots.iter_mut().find(|slot| slot.id == id) {
                // A failed fallback can be tried in a later launch, not on every tick.
                slot.notice = Some(desktop);
            }
            if let Some(receipt) = desktop.and_then(|_| self.game_invite_notice_receipt(&id)) {
                self.remember_game_invite_notice(receipt);
            }
        }
    }

    pub(crate) fn open_friends_for_invite(&mut self, ui: &App, wire: &Wire, notice: u64) -> bool {
        if self.incoming_owner().is_none() { return false; }
        let Some(slot) = self.game_invites.slots.iter_mut().find(|slot| slot.notice == Some(Some(notice))) else { return false };
        slot.notice = Some(None);
        if !slot.present || slot.consumed || !choices(&self.snapshot).any(|(id, _)| id == slot.id) { return false; }
        self.show_invite_friends(ui, wire);
        true
    }

    pub(super) fn show_invite_friends(&mut self, ui: &App, wire: &Wire) {
        self.expanded_profile = false;
        self.notifications_open = false;
        self.search_open = false;
        self.social_open = true;
        self.social.tab = "friends".into();
        self.social.choosing_chat = false;
        self.social.selected = None;
        self.social.conversation = None;
        self.social.problem = None;
        self.social_refresh(ui, wire);
    }

    pub(super) fn incoming_invite_reply(
        &mut self,
        ui: &App,
        request: &str,
        ok: bool,
        result: &Value,
        error: Option<&Value>,
    ) {
        let state = &mut self.game_invites;
        if !state.pending.as_ref().is_some_and(|(id, _)| id == request) {
            return;
        }
        let (_, invitation) = state.pending.take().unwrap();
        if !ok || result["queued"] != true {
            state.failed = true;
            // Only Core's explicit pre-queue refusal permits another click.
            // A missing or malformed receipt must not replay the activation.
            if !ok && error.is_some_and(|e|e["code"]=="GAME_INVITE_UNAVAILABLE"
                && e["message"]=="The game is not ready to accept an invitation.")
                && choices(&self.snapshot).any(|(id,_)|id==invitation) {
                if let Some(slot) = state.slots.iter_mut().find(|s|s.present && s.id==invitation) { slot.consumed = false; }
            }
        }
        if ok && result["queued"] == true && self.deck.captured()
            && self.guide.as_ref().is_some_and(|g|g.deck_accept.as_deref()==Some(request)) { self.stop_guide(); }
        self.paint(ui);
        self.update_guide_incoming();
    }
}
