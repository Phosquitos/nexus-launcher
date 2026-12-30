//! Original notification-state.ts projection and account-local acknowledgements.
//! No remote message acknowledgement, entitlement or update availability inference.
use crate::domain::{json::{Json,Fields},snapshot::{self,AuthVm}};
use std::{collections::{HashSet,VecDeque},path::PathBuf,time::{Duration,Instant},io::Write};
use chrono::{DateTime, TimeDelta, Utc};
use sha2::{Digest,Sha256};
#[derive(Clone,Debug)]pub struct Item{pub key:String,pub kind:&'static str,pub target:String,pub title:String,pub detail:String,pub unread:bool}
/// Desktop parity: one urgent notice per actual online cloud session, even
/// if the diagnostic text changes. The independent in-app entry is unchanged.
#[derive(Default)]
pub(crate) struct DesktopCloud {
    announced: Option<String>,
}
impl DesktopCloud {
    pub(crate) fn observe(&mut self, snapshot: &Json, lang: &crate::i18n::Lang) -> Option<(String,String)> {
        let op=snapshot.child("gameOperation")?;
        if op.text("kind")!=Some("launch") || op.flag("offline")!=Some(false)
            || op.flag("cloudSession")!=Some(true) || snapshot.flag("cloudSaveWarningAcknowledged")==Some(true) {
            return None;
        }
        let id=op.text("id").filter(|id|!id.is_empty())?;
        let warning=op.text("cloudSaveWarning").filter(|text|!text.trim().is_empty())?;
        if self.announced.as_deref()==Some(id) {return None;}
        self.announced=Some(id.into());
        let heading=lang.text("Cloud saves need attention");
        let warning=lang.text(warning);
        let title=snapshot.items("games").into_iter().find(|game|game.text("id")==op.text("gameId"))
            .and_then(|game|game.text("title")).filter(|s|!s.trim().is_empty()&&s.len()<=1024&&!s.chars().any(char::is_control));
        let body=title.map_or_else(||warning.clone(),|title|format!("{title}: {warning}"));
        Some((heading,body))
    }
}

/// Ephemeral account-scoped alert history. A fresh scope always seeds silently.
#[derive(Default)]
pub(crate) struct MessageAlerts {
    baseline: Option<DateTime<Utc>>,
    baseline_keys: HashSet<String>,
    seen: VecDeque<(String, DateTime<Utc>)>,
}
impl MessageAlerts {
    pub(crate) fn since(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.baseline.map(|previous|previous.max(now - TimeDelta::minutes(2)))
    }
    pub(crate) fn seed(&mut self, now: DateTime<Utc>, keys: impl IntoIterator<Item=String>) {
        if self.baseline.is_none() {
            self.baseline=Some(now);
            // Same bound as the accepted inbox. These keys last through the
            // account scope, independently of the rolling post-baseline set.
            self.baseline_keys.extend(keys.into_iter().take(100));
        }
    }
    pub(crate) fn reserve(&mut self, key: String, now: DateTime<Utc>) -> bool {
        self.seen.retain(|(_, at)| *at >= now - TimeDelta::seconds(150));
        if self.baseline_keys.contains(&key) || self.seen.len() >= 512 || self.seen.iter().any(|(old,_)| old==&key) { return false; }
        self.seen.push_back((key, now));
        true
    }
}

// Single writer preserves acknowledgement order. A scope change drains the
// previous account before a new read (including a fast A -> B -> A switch).
struct Writer {
    tx: std::sync::mpsc::SyncSender<(PathBuf,Vec<String>)>,
    join: std::thread::JoinHandle<()>,
}
#[derive(Default)]pub struct State{
 writer: Option<Writer>,
 pub scope:Option<String>,pub account:Option<String>,pub inbox:Option<Json>,pub friends:Option<Json>,pub failed:bool,
 pub inbox_failures:u8,pub inbox_request:Option<(String,String)>,pub friends_request:Option<(String,String)>,pub next:Option<Instant>,pub next_updates:Option<Instant>,pub friends_attempted:bool,pub storage:Option<PathBuf>,pub reads:Vec<String>,pub dismissed:Vec<String>,pub loaded:bool,
 pub(crate) message_alerts:MessageAlerts,
}
impl State{
 pub(crate) fn background_writes(&mut self) {
     if self.writer.is_some() {return;}
     let (tx,rx)=std::sync::mpsc::sync_channel::<(PathBuf,Vec<String>)>(8);
     if let Ok(join)=std::thread::Builder::new().name("nexus-ack".into()).spawn(move || {
         for (path,keys) in rx {Self::write_keys(path,&keys);}
     }) {self.writer=Some(Writer{tx,join});}
 }
 pub(crate) fn flush_writes(&mut self) {
     if let Some(Writer{tx,join})=self.writer.take() {drop(tx);let _=join.join();}
 }
 pub fn sync(&mut self,snapshot:&Json){let auth=AuthVm::from_json(snapshot);let account=if auth.running{None}else{auth.player.or_else(||if auth.stored==Some(true){auth.username.clone()}else{None})};let scope=account.as_ref().map(|a|serde_json::json!([a,auth.username,snapshot.child("backend").and_then(|v|v.text("binaryPath"))]).to_string());if self.loaded&&self.scope==scope{return;}let storage=self.storage.clone();let background=self.writer.is_some();self.flush_writes();*self=Self{scope,account,storage,loaded:true,next:Some(Instant::now()+Duration::from_secs(3)),next_updates:Some(Instant::now()+Duration::from_secs(3)),..Self::default()};self.reads=self.load(false);self.dismissed=self.load(true);if background {self.background_writes();}}
 fn file(&self,dismissed:bool)->Option<PathBuf>{let root=self.storage.as_ref().filter(|p|p.is_absolute())?;let account=self.account.as_deref();let leaf=if dismissed{account.map(|a|format!("{:x}.dismissed.json",Sha256::digest(a.as_bytes()))).unwrap_or_else(||"local.dismissed.json".into())}else{format!("{:x}.json",Sha256::digest(account?.as_bytes()))};Some(root.join(leaf))}
 fn load(&self, dismissed: bool) -> Vec<String> {
     self.file(dismissed).and_then(|path| {
         // Dismissals may cover a full snapshot, independently of the 500-row
         // display window. Read acknowledgements retain their original bounds.
         let limit = if dismissed { crate::wire::STREAM_LIMIT } else { 300_000 };
         let meta = std::fs::metadata(&path).ok()?;
         if !meta.is_file() || meta.len() > limit as u64 { return None; }
         let raw = std::fs::read_to_string(path).ok()?;
         if raw.len() > limit { return None; }
         Some(if dismissed { parse_keys_bounded(&raw, None) } else { parse_reads(&raw) })
     }).unwrap_or_default()
 }
 pub fn accept(&mut self,id:&str,inbox:bool)->bool{let slot=if inbox{&mut self.inbox_request}else{&mut self.friends_request};if !slot.as_ref().is_some_and(|(request,owner)|request==id&&self.scope.as_deref()==Some(owner.as_str())){return false;}slot.take();true}
 pub fn remember(&mut self,keys:impl IntoIterator<Item=String>)->bool {
     let mut unique=self.reads.iter().map(String::as_str).collect::<HashSet<_>>();
     let keys:Vec<_>=keys.into_iter().filter(|key|!key.is_empty()&&key.len()<=512).collect();
     let new:Vec<_>=keys.iter().filter(|key|unique.insert(key.as_str())).cloned().collect();
     if new.is_empty(){return false;}
     self.reads.extend(new);
     if self.reads.len()>500{self.reads.drain(..self.reads.len()-500);}
     self.persist(false);
     true
 }
 pub fn dismiss(&mut self,snapshot:&Json,key:&str)->bool{
     self.dismiss_current(snapshot, Some(key))
 }
 pub fn dismiss_all(&mut self, snapshot: &Json) -> bool {
     self.dismiss_current(snapshot, None)
 }
 fn dismiss_current(&mut self, snapshot: &Json, only: Option<&str>) -> bool {
     // Work on the whole projection, not the viewport or the 500-row UI batch.
     let rows = self.current(snapshot, &snapshot::games(snapshot));
     let active: HashSet<_> = rows.iter().map(|row| row.key.as_str()).collect();
     let mut seen: HashSet<_> = self.dismissed.iter().map(String::as_str).collect();
     let new: Vec<_> = rows.iter().filter(|row| only.is_none_or(|key| key == row.key)
         && row.key.len() <= 512 && seen.insert(&row.key)).map(|row| row.key.clone()).collect();
     if new.is_empty() { return false; }
     self.dismissed.extend(new);
     // Never evict a still-current dismissal to make room for a later one.
     // Keep the original history window for keys no longer in the projection.
     let recent = self.dismissed.len().saturating_sub(500);
     let mut index = 0;
     self.dismissed.retain(|key| {
         index += 1;
         index > recent || active.contains(key.as_str())
     });
     self.persist(true);
     true
 }
 fn persist(&self,dismissed:bool){
     let Some(path)=self.file(dismissed)else{return;};
     let keys=if dismissed{&self.dismissed}else{&self.reads};
     if let Some(writer)=&self.writer {
         // Backpressure rather than losing a durable update on saturation.
         if writer.tx.send((path.clone(),keys.clone())).is_ok(){return;}
     }
     Self::write_keys(path,keys);
 }
 fn write_keys(path:PathBuf,keys:&[String]){let Some(root)=path.parent()else{return;};let save=||->std::io::Result<()>{use std::os::unix::fs::{DirBuilderExt,OpenOptionsExt};std::fs::DirBuilder::new().recursive(true).mode(0o700).create(root)?;let suffix=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();let tmp=root.join(format!(".reads-{}-{suffix}.tmp",std::process::id()));let mut file=std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;file.write_all(serde_json::to_string(keys)?.as_bytes())?;file.sync_all()?;drop(file); // Both absolute paths are confined to this profile's dedicated read-state directory.
 std::fs::rename(&tmp,&path)?;Ok(())};if save().is_err(){eprintln!("[nexus-notifications] read-state persistence unavailable; session acknowledgement retained");}}
 pub fn items(&self,snapshot:&Json)->Vec<Item>{self.items_for(snapshot,&snapshot::games(snapshot))}
 // The Guide has its own block filter. Keep its account-local read projection
 // independent of the bell's viewport, dismissal actions and row limit.
 pub fn unread_message_peers(&self) -> Vec<&str> {
     let Some(inbox) = self.inbox.as_ref().filter(|_| self.scope.is_some()) else { return Vec::new(); };
     // Legacy bell dismissals hid a notice, not the unread conversation.
     let reads: HashSet<_> = self.reads.iter().collect();
     // One direct chat per peer, not one badge entry per received message.
     let mut seen = HashSet::new();
     inbox.items("").iter().filter_map(|row| {
         if row.text("type") != Some("OneToOne") || row.flag("unread") != Some(true) { return None; }
         let [participant] = row.items("participants") else { return None; };
         let peer = participant.as_str().filter(|peer| crate::core_social::xuid(peer))?;
         let last = row.child("lastMessage")?;
         if last.flag("mine") != Some(false) || last.text("sender") != Some(peer) { return None; }
         let id = last.text("id").filter(|id| !id.is_empty())?;
         (!reads.contains(&message_key(peer, id)) && seen.insert(peer)).then_some(peer)
     }).collect()
 }
 // Bell actions (including Clear all) only enumerate bell entries.
 fn current(&self,snapshot:&Json,games:&[snapshot::GameVm])->Vec<Item>{let mut rows=Vec::new();
 if let Some(updates)=snapshot.child("gameUpdates"){for game in games{let Some(update)=updates.child(&game.id)else{continue;};let Some(version)=update.text("latestVersion").filter(|v|!v.is_empty())else{continue;};if update.flag("available")!=Some(true)||update.text("error").is_some_and(|e|!e.is_empty())||update.flag("error")==Some(true){continue;}rows.push(Item{key:serde_json::json!(["update",game.id,version]).to_string(),kind:"update",target:game.id.clone(),title:game.title.clone(),detail:version.into(),unread:true});}}
  rows
 }
 pub fn items_for(&self,snapshot:&Json,games:&[snapshot::GameVm])->Vec<Item>{
  let mut rows = self.current(snapshot, games);
  let reads: HashSet<_> = self.reads.iter().collect();
 let dismissed: HashSet<_> = self.dismissed.iter().collect();
 rows.retain(|row| !dismissed.contains(&row.key));
 for row in &mut rows {row.unread=!reads.contains(&row.key);}
 rows.truncate(500);rows
 }
 pub fn viewed(&mut self,peer:&str,messages:&Json)->bool {
     self.remember(messages.items("").iter().filter_map(|m|m.text("id").filter(|v|!v.is_empty()).map(|id|message_key(peer,id))))
 }
}
pub fn message_key(peer:&str,id:&str)->String{serde_json::json!(["message",peer,id]).to_string()}
pub fn parse_reads(raw: &str) -> Vec<String> {
    if raw.len() > 300_000 { return Vec::new(); }
    parse_keys_bounded(raw, Some(500))
}
fn parse_keys_bounded(raw: &str, max_count: Option<usize>) -> Vec<String> {
    let Ok(keys) = serde_json::from_str::<Vec<String>>(raw) else { return Vec::new(); };
    if max_count.is_some_and(|max| keys.len() > max) || keys.iter().any(|k| k.len() > 512) {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    keys.into_iter().filter(|k| seen.insert(k.clone())).collect()
}
/// Same candidate and freshness rule as the Core background check targets
/// (`core_game_updates::candidate_scope`): a ready Store game with a verified
/// four-part installed version whose row has no error, is not checking, and
/// has a check for that same path and installed version newer than 30 minutes.
/// A paused or recovered download is a passive checkpoint, not an active
/// transfer, so it does not make an otherwise eligible game ineligible.
pub(crate) fn stale_updates(snapshot:&Json,now:chrono::DateTime<chrono::Utc>)->Vec<&Json>{
 let updates=snapshot.child("gameUpdates");
 snapshot.items("games").iter().filter(|game|{
  if game.text("installState")!=Some("ready")||game.text("id").is_none()||game.text("path").is_none()
      ||!game.text("storeId").is_some_and(crate::core_entitlements::product_id)
      ||!game.text("installedVersion").is_some_and(|v|crate::core_game_updates::version(v).is_some()){return false;}
  let row=game.text("id").and_then(|id|updates?.child(id));
  let Some(row)=row else {return true;};
  let failed=row.flag("error")==Some(true)||row.text("error").is_some_and(|e|!e.is_empty());
  if failed||row.flag("checking")==Some(true){return true;}
  let matches=|key:&str,current:Option<&str>|row.text(key)==current;
  if !matches("path",game.text("path"))||!matches("installedVersion",game.text("installedVersion")){return true;}
  !row.text("checkedAt").and_then(|stamp|chrono::DateTime::parse_from_rfc3339(stamp).ok())
   .is_some_and(|stamp|(0..1800).contains(&now.signed_duration_since(stamp).num_seconds()))
 }).collect()
}
/// Original notification update admission, independently of inbox support.
/// `stale_updates` is the shared target list; admission below only decides
/// whether the launcher may start that read now.
pub(crate) fn updates_due(snapshot:&Json,now:chrono::DateTime<chrono::Utc>)->bool{
 if snapshot.child("settings").and_then(|v|v.flag("firstRunCompleted"))!=Some(true)||snapshot.child("auth").and_then(|v|v.flag("stored"))!=Some(true)||snapshot.child("auth").and_then(|v|v.flag("running"))==Some(true){return false;}
 // Native Core does not publish the old Electron backend capabilities.
 if snapshot.child("connectivity").and_then(|v|v.text("state"))!=Some("online")
     || snapshot.child("credentialStore").and_then(|v|v.text("provider"))!=Some("portable")
     || snapshot.child("auth").and_then(|v|v.text("username")).is_none(){return false;}
 if snapshot.child("gameOperation").and_then(|v|v.text("status")).is_some_and(|s|matches!(s,"preparing"|"running"|"stopping"|"finalizing"))||[snapshot.child("backend"),snapshot.child("runtime"),snapshot.child("launcherUpdate")].into_iter().flatten().any(|v|v.flag("updating")==Some(true))||snapshot.flag(crate::core_game_content::INSTALL_ACTIVE)==Some(true)||snapshot.items("downloads").iter().any(active_download)||snapshot::any_game_update_checking(snapshot){return false;}
 !stale_updates(snapshot,now).is_empty()
}
/// A transfer the launcher owns still blocks a concurrent Store read. A paused,
/// recovered or queued-recovery checkpoint without a live transfer does not.
pub(crate) fn active_download(download:&Json)->bool{
 let waiting=download.flag("waiting")==Some(true);
 match download.text("status"){
  Some("running")=>true,
  Some("paused")=>!waiting && download.flag("recovered")!=Some(true),
   Some("queued")=>!waiting,
  _=>false,
 }
}
#[cfg(test)]mod tests{use super::*;use serde_json::json;
 #[test]fn passive_recovery_row_no_longer_suppresses_the_whole_update_check(){
  let now=chrono::Utc::now();
  let base=json!({"settings":{"firstRunCompleted":true},"auth":{"stored":true,"username":"fixture-store"},"credentialStore":{"provider":"portable"},"connectivity":{"state":"online"},"games":[{"id":"fuzion","path":"/inert","installState":"ready","storeId":"9NJDD0JGPP2Q","installedVersion":"1.0.0.0"}],"downloads":[]});
  let due=|downloads:serde_json::Value|{let mut snapshot=base.clone();snapshot["downloads"]=downloads;updates_due(&Json::from_value(&snapshot),now)};
  assert!(due(json!([])));
  // A recovered/paused checkpoint the launcher did not start is passive.
  assert!(due(json!([{"status":"paused","recovered":true,"canResumeRecovered":true,"gameId":"fuzion","kind":"install"}])));
  assert!(due(json!([{"status":"paused","waiting":true,"kind":"install"}])));
  assert!(due(json!([{"status":"queued","waiting":true,"kind":"content"}])));
  // Active transfers still block the independent Store read.
  assert!(!due(json!([{"status":"running","kind":"install"}])));
  assert!(!due(json!([{"status":"paused","canPause":true,"kind":"install"}])));
  assert!(!due(json!([{"status":"queued","kind":"install"}])));
 }
 #[test]fn stale_updates_is_the_shared_candidate_scope_and_ignores_passive_rows(){
  let now=chrono::Utc::now();
  let stamp=|secs:i64|(now+chrono::Duration::seconds(secs)).to_rfc3339();
  let game=|id:&str,installed:&str|json!({"id":id,"path":"/inert","installState":"ready","storeId":"9NJDD0JGPP2Q","installedVersion":installed});
  let snapshot=json!({"games":[game("old","2.0.0.0"),game("fresh","1.0.0.0"),game("failed","1.0.0.0"),game("missing","1.0.0.0"),game("nons","1.0"),game("notready","1.0.0.0")],
   "downloads":[{"status":"paused","recovered":true}],
   "gameUpdates":{"old":{"checkedAt":stamp(-4000),"path":"/inert","installedVersion":"1.0.0.0"},
    "fresh":{"checkedAt":stamp(-60),"path":"/inert","installedVersion":"1.0.0.0"},
    "failed":{"checkedAt":stamp(-60),"path":"/inert","installedVersion":"1.0.0.0","error":"Update availability could not be verified by the captured account service."},
    "missing":{"checkedAt":stamp(-60),"path":"/inert","installedVersion":"1.0.0.0","error":true},
    "nons":{"checkedAt":stamp(-60)}}});
  let mut raw=snapshot.clone();raw["games"][5]["installState"]=json!("incomplete");
  let view=Json::from_value(&raw);
   let rows=stale_updates(&view,now);
  let ids=rows.iter().filter_map(|row|row.text("id")).collect::<Vec<_>>();
  assert_eq!(ids,vec!["old","failed","missing"],"a fresh verified row is excluded; errors, stale checks and version changes are not freshness");
  // A changed installed version invalidates an otherwise fresh row.
  let mut reinstalled=raw.clone();reinstalled["games"][1]["installedVersion"]=json!("1.1.0.0");
  assert_eq!(stale_updates(&Json::from_value(&reinstalled),now).iter().filter_map(|row|row.text("id")).collect::<Vec<_>>(),vec!["old","fresh","failed","missing"]);
  // Nothing stale means no request, even with an eligible game present.
  let mut all_fresh=raw.clone();all_fresh["gameUpdates"]["old"]=json!({"checkedAt":stamp(-60),"path":"/inert","installedVersion":"2.0.0.0"});
   for id in ["failed","missing"]{all_fresh["gameUpdates"][id]=json!({"checkedAt":stamp(-60),"path":"/inert","installedVersion":"1.0.0.0"});}
  assert!(stale_updates(&Json::from_value(&all_fresh),now).is_empty());
 }
 #[test]
 fn desktop_cloud_notice_tracks_first_problem_per_online_cloud_session() {
     let mut view=json!({"games":[{"id":"game","title":"Fixture title"}],"gameOperation":{"kind":"launch","cloudSession":true,"offline":false,"gameId":"game","id":"first","status":"running"}});
     let mut desktop=DesktopCloud::default();
     let lang=crate::i18n::Lang::new("en");
     let mut observe=|value:&serde_json::Value|desktop.observe(&Json::from_value(value),&lang);
     let mut diagnostics=crate::core_cloud_diagnostics::Diagnostics::default();
     assert!(observe(&view).is_none());
     assert!(!diagnostics.observe("xodus-savesync: cloud 1 downloaded 1 uploaded 0"));
     assert!(diagnostics.observe("gdkc:initialize_provider cloud sync failed, hr 0x8083000a."));
     view["gameOperation"]["cloudSaveWarning"]=json!(diagnostics.message());
     view["gameOperation"]["offline"]=true.into();assert!(observe(&view).is_none());
     view["gameOperation"]["offline"]=false.into();
     view["gameOperation"]["cloudSession"]=false.into();assert!(observe(&view).is_none());
     view["gameOperation"]["cloudSession"]=true.into();
     view["cloudSaveWarningAcknowledged"]=true.into();assert!(observe(&view).is_none());
     view["cloudSaveWarningAcknowledged"]=false.into();
     let (heading,body)=observe(&view).unwrap();assert_eq!(heading,"Cloud saves need attention");assert!(body.starts_with("Fixture title: Local and cloud saves conflict."));
     assert!(diagnostics.observe("NEXUS-SAVES: conflict-resolution hr=8083000a backups=retained"));
     view["gameOperation"]["cloudSaveWarning"]=json!(diagnostics.message());
     view["gameOperation"]["status"]="complete".into();assert!(observe(&view).is_none());
     view["gameOperation"]["id"]="second".into();assert!(observe(&view).is_some());
      assert!(State::default().items(&Json::from_value(&view)).iter().all(|item|item.kind!="cloud"),
          "Cloud conflicts keep the desktop warning, but must not duplicate the inline detail status in the bell");
 }
 #[test]fn automatic_update_check_waits_for_idle_signed_in_stale_installed_game(){let base=serde_json::json!({"settings":{"firstRunCompleted":true},"auth":{"stored":true,"username":"fixture-store"},"credentialStore":{"provider":"portable"},"connectivity":{"state":"online"},"games":[{"id":"g","path":"/inert","installState":"ready","storeId":"9NJDD0JGPP2Q","installedVersion":"1.0.0.0"}],"downloads":[]});let now=chrono::Utc::now();assert!(updates_due(&Json::from_value(&base),now));let mut busy=base.clone();busy["downloads"]=json!([{"status":"paused"}]);assert!(!updates_due(&Json::from_value(&busy),now));let mut fresh=base.clone();fresh["gameUpdates"]=json!({"g":{"checkedAt":now.to_rfc3339(),"path":"/inert","installedVersion":"1.0.0.0"}});assert!(!updates_due(&Json::from_value(&fresh),now));let mut signed_out=base;signed_out["auth"]["stored"]=false.into();assert!(!updates_due(&Json::from_value(&signed_out),now));}
 #[test]
 fn exact_message_and_update_keys_no_ownership_or_availability_inference() {
     let snapshot = Json::from_value(&json!({"auth":{"player":"fixture"},"games":[{"id":"g","title":"Game","path":"/not-executed"}],"gameUpdates":{"g":{"available":true,"latestVersion":"2"}}}));
     let mut state = State::default();
     state.sync(&snapshot);
     state.inbox = Some(Json::from_value(&json!([
         {"type":"OneToOne","participants":["123"],"unread":true,"lastMessage":{"id":"one","mine":false,"sender":"123"}},
         {"type":"OneToOne","participants":["123"],"unread":true,"lastMessage":{"id":"one","mine":false,"sender":"123"}},
         {"type":"OneToOne","participants":["456"],"unread":true,"lastMessage":{"id":"mine","mine":true,"sender":"789"}},
         {"type":"OneToOne","participants":["456"],"unread":false,"lastMessage":{"id":"read","mine":false,"sender":"456"}},
         {"type":"Group","participants":["123"],"unread":true,"lastMessage":{"id":"ignored"}}
     ])));
     let rows = state.items(&snapshot);
     assert_eq!(rows.len(), 1);
     assert_eq!(rows[0].kind, "update");
     assert!(!state.dismiss(&snapshot, &message_key("123","one")));
     state.remember([rows[0].key.clone()]);
     assert!(!state.items(&snapshot)[0].unread);
     assert_eq!(state.unread_message_peers(), ["123"]);
     state.viewed("123", &Json::from_value(&json!([{"id":"one"}])));
     assert!(state.unread_message_peers().is_empty());
     assert_ne!(message_key("123","one"), message_key("123","two"));
     state.inbox = Some(Json::from_value(&json!([
         {"type":"OneToOne","participants":["123"],"unread":true,"lastMessage":{"id":"two","mine":false,"sender":"123"}}
     ])));
     assert_eq!(state.unread_message_peers(), ["123"]);
     state.sync(&Json::from_value(&json!({"auth":{"player":"other"}})));
     assert!(state.inbox.is_none());
     assert!(state.reads.is_empty());
 }
 #[test]fn stale_response_never_consumes_a_new_owner_request(){let mut state=State{scope:Some("new".into()),inbox_request:Some(("new-request".into(),"new".into())),..State::default()};assert!(!state.accept("old-request",true));assert!(state.inbox_request.is_some());assert!(state.accept("new-request",true));assert!(state.inbox_request.is_none());}
 #[test]fn account_local_read_state_round_trips_in_private_test_root(){let root=std::env::var_os("NEXUS_NOTIFICATION_TEST_ROOT").map(PathBuf::from).unwrap_or_else(||PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("private/notification-read-proof").join(format!("{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos())));eprintln!("[notification-read-proof] {}",root.display());let snapshot=Json::from_value(&json!({"auth":{"player":"read-proof-a"}}));let mut s=State{storage:Some(std::path::PathBuf::from(&root)),..State::default()};s.sync(&snapshot);s.remember(["read-proof-key".into()]);let mut loaded=State{storage:Some(root.into()),..State::default()};loaded.sync(&snapshot);assert!(loaded.reads.contains(&"read-proof-key".into()));loaded.sync(&Json::from_value(&json!({"auth":{"player":"read-proof-b"}})));assert!(loaded.reads.is_empty());}
 #[test]
 fn legacy_bell_dismissal_and_its_eviction_never_acknowledge_chat() {
     let snapshot = Json::from_value(&json!({"auth":{"player":"fixture"},
         "games":[{"id":"g","title":"Game"}],"gameUpdates":{"g":{"available":true,"latestVersion":"2"}}}));
     let mut state = State::default();
     state.sync(&snapshot);
     state.inbox = Some(Json::from_value(&json!([{"type":"OneToOne","participants":["123"],
         "unread":true,"lastMessage":{"id":"a","sender":"123","mine":false}}])));
     let old = message_key("123", "a");
     state.dismissed.push(old.clone());
     state.dismissed.extend((1..500).map(|i| message_key("456", &i.to_string())));
     assert_eq!(state.unread_message_peers(), ["123"]);
     assert!(state.dismiss_all(&snapshot));
     assert!(!state.dismissed.contains(&old));
     assert_eq!(state.unread_message_peers(), ["123"]);
     assert!(state.viewed("123", &Json::from_value(&json!([{"id":"a"}]))));
     assert!(state.unread_message_peers().is_empty());
 }
 #[test]
 fn clear_notifications_is_local_and_version_specific() {
     let dir = tempfile::tempdir().unwrap();
     let mut raw = json!({"auth":{"player":"a"},"games":[{"id":"game","title":"Fixture"}],
         "gameUpdates":{"game":{"available":true,"latestVersion":"1"}}});
     let snapshot = Json::from_value(&raw);
     let mut inbox = json!([{"type":"OneToOne","participants":["1234567890123456"],"unread":true,"lastMessage":{"id":"a","sender":"1234567890123456","mine":false}}]);
     let mut state = State {storage: Some(dir.path().into()), ..State::default()};
     state.sync(&snapshot);
     state.inbox = Some(Json::from_value(&inbox));
     state.remember([state.items(&snapshot)[0].key.clone()]);
     assert_eq!(state.items(&snapshot).len(), 1);
     assert!(state.dismiss_all(&snapshot));
     assert!(!state.dismiss_all(&snapshot));
     assert_eq!(state.reads.len(), 1);
     assert_eq!(state.unread_message_peers(), ["1234567890123456"]);
     assert_eq!(state.dismissed.len(), 1);
     assert!(state.inbox.as_ref().unwrap().items("")[0].flag("unread").unwrap());
     raw["auth"]["player"] = json!("b");
     let other = Json::from_value(&raw);
     state.sync(&other);
     state.inbox = Some(Json::from_value(&inbox));
     assert_eq!(state.items(&other).len(), 1);
     state.sync(&snapshot);
     state.inbox = Some(Json::from_value(&inbox));
     assert!(state.items(&snapshot).is_empty());
     inbox[0]["lastMessage"]["id"] = json!("b");
     state.inbox = Some(Json::from_value(&inbox));
     assert!(state.items(&snapshot).is_empty());
     assert_eq!(state.unread_message_peers(), ["1234567890123456"]);
 }
 #[test]
 fn clear_notifications_includes_rows_beyond_the_display_limit() {
     let dir = tempfile::tempdir().unwrap();
     let mut raw = json!({"auth":{"player":"a"},"games":[],"gameUpdates":{}});
     for i in 0..501 {
         raw["games"].as_array_mut().unwrap().push(json!({"id":i.to_string(),"title":"Fixture"}));
         raw["gameUpdates"][i.to_string()] = json!({"available":true,"latestVersion":"1"});
     }
     let snapshot = Json::from_value(&raw);
     let mut state = State {storage: Some(dir.path().into()), ..State::default()};
     state.sync(&snapshot);
     state.background_writes();
     assert_eq!(state.items(&snapshot).len(), 500);
     assert!(state.dismiss_all(&snapshot));
     assert!(state.items(&snapshot).is_empty());
     state.flush_writes();
     drop(state);
     let mut reopened = State {storage: Some(dir.path().into()), ..State::default()};
     reopened.sync(&snapshot);
     assert_eq!(reopened.dismissed.len(), 501);
     assert!(reopened.items(&snapshot).is_empty());
     raw["auth"]["player"] = json!("b");
     let other = Json::from_value(&raw);
     reopened.sync(&other);
     assert!(reopened.dismissed.is_empty());
     assert_eq!(reopened.items(&other).len(), 500);
     reopened.sync(&snapshot);
     assert!(reopened.items(&snapshot).is_empty());
     assert_eq!(reopened.current(&snapshot, &snapshot::games(&snapshot)).len(), 501);
     raw["auth"]["player"] = json!("a");
     raw["gameUpdates"]["500"]["latestVersion"] = json!("2");
     let updated = Json::from_value(&raw);
     let fresh = reopened.items(&updated);
     assert_eq!(fresh.len(), 1);
     assert_eq!(fresh[0].target, "500");
     assert!(reopened.dismiss(&updated, &fresh[0].key));
     assert!(reopened.items(&updated).is_empty());
 }
 #[test]fn dismissed_notification_survives_reload_but_does_not_hide_new_versions() {
     let dir=tempfile::tempdir().unwrap();
     let mut raw=json!({"auth":{"stored":true,"username":"fixture"},"games":[{"id":"fixture-game","title":"Fixture"}],"gameUpdates":{"fixture-game":{"available":true,"latestVersion":"2.0.0.0"}}});
     let mut state=State{storage:Some(dir.path().into()),..State::default()};
     let snapshot=Json::from_value(&raw);state.sync(&snapshot);
     let key=state.items(&snapshot)[0].key.clone();
     assert!(state.dismiss(&snapshot,&key));assert!(state.items(&snapshot).is_empty());
     let mut reopened=State{storage:Some(dir.path().into()),..State::default()};
     reopened.sync(&snapshot);assert!(reopened.items(&snapshot).is_empty());
     raw["gameUpdates"]["fixture-game"]["latestVersion"]=json!("3.0.0.0");
     assert_eq!(reopened.items(&Json::from_value(&raw)).len(),1);
     raw["auth"]["username"]=json!("different");raw["gameUpdates"]["fixture-game"]["latestVersion"]=json!("2.0.0.0");
     let new_account=Json::from_value(&raw);reopened.sync(&new_account);assert_eq!(reopened.items(&new_account).len(),1);
 }
 #[test]fn read_state_is_bounded_and_rejects_invalid_shapes(){assert!(parse_reads("{}").is_empty());assert!(parse_reads(&serde_json::to_string(&vec!["x";501]).unwrap()).is_empty());assert_eq!(parse_reads("[\"a\",\"a\",\"b\"]"),vec!["a","b"]);let mut s=State::default();s.remember((0..510).map(|i|i.to_string()));assert_eq!(s.reads.len(),500);assert_eq!(s.reads[0],"10");}
}

#[test]
fn background_acknowledgements_are_ordered_per_account() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State {storage:Some(dir.path().into()),..Default::default()};
    let snapshot = |user:&str| Json::from_value(&serde_json::json!({"auth":{"player":user}}));
    state.background_writes();
    state.sync(&snapshot("a"));
    for i in 0..15 { state.remember([i.to_string()]); }
    state.sync(&snapshot("b"));
    assert!(state.reads.is_empty());
    state.remember(["separate".to_owned()]);
    state.sync(&snapshot("a"));
    assert_eq!(state.reads,(0..15).map(|i|i.to_string()).collect::<Vec<_>>());
    state.flush_writes();
}
