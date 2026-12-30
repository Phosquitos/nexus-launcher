//! Last confirmed UI data, never proof of ownership or launch readiness.
use super::*;
use std::time::Duration;

const TTL: Duration = Duration::from_secs(24 * 60 * 60);
// Public promotional shelves are safe to keep a little longer than account
// data. They are always refreshed on the next home visit, so this TTL only
// decides whether a cold start shows the last shelf or a spinner.
const FEED_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const FEED_CAP: usize = 512 * 1024;
const FEEDS: [&str; 2] = ["catalog-featured", "catalog-recent-gamepass"];
const ACHIEVEMENTS_CAP: usize = 1024 * 1024;
const ACHIEVEMENTS_SLOTS: u8 = 32;

fn public_page(value:&Value,market:&str)->Option<Value> {
    if value["market"]!=market {return None;}
    let rows=value["products"].as_array()?;
    if rows.is_empty() || rows.len()>1000 {return None;}
    let mut cards=Vec::with_capacity(rows.len());
    for row in rows {
        let id=row["productId"].as_str().filter(|id|crate::core_entitlements::product_id(id))?;
        let title=row["title"].as_str().filter(|s|!s.trim().is_empty()&&s.len()<=512&&!s.chars().any(char::is_control))?;
        let mut card=json!({"productId":id,"title":title});
        // Display-only projection. Action-relevant Store fields (installability,
        // installProductId, packageFormat, supportNote, price) are never
        // restored from disk; the live feed must supply them before an install
        // control can act on a card.
        if row["installability"] == "unsupported" || row["skipChartPreview"] == true {
            card["skipChartPreview"] = true.into();
        }
        for key in ["publisher","imageUrl","squareUrl","posterUrl","heroUrl","coverUrl","includedWith","releaseDate"] {
            if let Some(s)=row[key].as_str().filter(|s|s.len()<=2048&&!s.chars().any(char::is_control)) {
                if !key.ends_with("Url") || crate::images::warm_art_url(s) {card[key]=s.into();}
            }
        }
        cards.push(card);
    }
    let cursor=value["cursor"].as_str().filter(|s|s.strip_prefix("paid-").is_some_and(|n|n.parse::<u8>().is_ok_and(|x|(1..=40).contains(&x))));
    Some(json!({"market":market,"products":cards,"cursor":cursor,"hasMore":cursor.is_some(),"source":"Microsoft Store"}))
}

fn activity(value:&Value)->Option<Value> {
    if value["status"]!="available" {return None;}
    let minutes=value["minutesPlayed"].as_f64().filter(|n|n.is_finite()&&(0.0..=1_000_000_000.0).contains(n));
    let date=value["lastPlayed"].as_str().filter(|d|d.len()<=40&&chrono::DateTime::parse_from_rfc3339(d).is_ok());
    if minutes.is_none()&&date.is_none(){return None;}
    Some(json!({"status":"available","minutesPlayed":minutes,"lastPlayed":date,"partial":value["partial"]==true}))
}

fn achievements(value:&Value)->Option<Value> {
    if value["status"]!="available" {return None;}
    let partial=value["partial"].as_bool()?;
    let items=value["items"].as_array().filter(|items|items.len()<=500)?;
    for item in items {
        item["id"].as_str().filter(|id|!id.is_empty()&&id.len()<=180)?;
        item["name"].as_str().filter(|name|!name.trim().is_empty()&&name.len()<=256)?;
        item["state"].as_str().filter(|state|matches!(*state,"unlocked"|"in-progress"|"locked"))?;
        if item["gamerscore"].as_u64().is_some_and(|score|score>10_000) {return None;}
        if item["progress"].as_f64().is_some_and(|progress|!progress.is_finite()||!(0.0..=100.0).contains(&progress)) {return None;}
    }
    Some(json!({"status":"available","items":items,"partial":partial}))
}

type Apply = Box<dyn FnOnce(&mut Controller) -> bool + Send>;
type Read = Box<dyn FnOnce() -> Apply + Send>;

// One bounded lane for optional disk hints. Saturation skips a hint, never a
// live request. Only the UI thread can apply the result, after rebinding it.
pub(super) struct Reader {
    work: std::sync::mpsc::SyncSender<Read>,
    ready: std::sync::mpsc::Receiver<Apply>,
}
impl Controller {
    pub(crate) fn background_cache(&mut self) {
        let (work, requests) = std::sync::mpsc::sync_channel::<Read>(8);
        let (results, ready) = std::sync::mpsc::sync_channel(8);
        if std::thread::Builder::new().name("nexus-ui-cache".into()).spawn(move || {
            for task in requests { if results.send(task()).is_err() { break; } }
        }).is_ok() { self.cache_reader = Some(Reader { work, ready }); }
        self.notifications.background_writes();
    }

    pub(super) fn cache_hint(&mut self, task: impl FnOnce() -> Apply + Send + 'static) {
        if let Some(reader) = &self.cache_reader { let _ = reader.work.try_send(Box::new(task)); }
        else { task()(self); }
    }

    pub(super) fn apply_cache_reads(&mut self, ui: &App) {
        let mut changed = false;
        while let Some(apply) = self.cache_reader.as_ref().and_then(|r| r.ready.try_recv().ok()) {
            changed |= apply(self);
        }
        if changed { self.paint(ui); }
    }

    pub(super) fn read_cached_activity(&mut self) {
        let (Some(profile),Some(key),Some(id)) = (self.local_ui_profile.clone(),self.detail.activity_key.clone(),self.detail.activity_request.clone()) else {return};
        if self.cache_reader.is_none() {return;}
        self.cache_hint(move || {
            let cached = Self::load_activity(&profile, &key);
            Box::new(move |c| {
                if !c.detail.open || c.detail.activity_request.as_ref() != Some(&id) || c.detail.activity.is_some()
                    || c.detail_activity_key(&c.snapshot).as_ref() != Some(&key) {return false;}
                c.detail.activity = cached;
                c.detail.activity.is_some()
            })
        });
    }

    pub(super) fn read_cached_achievements(&mut self) {
        let (Some(profile),Some(key),Some(id)) = (self.local_ui_profile.clone(),self.detail.achievements_key.clone(),self.detail.achievements_request.clone()) else {return};
        self.cache_hint(move || {
            let cached = Self::load_achievements(&profile, &key);
            Box::new(move |c| {
                if !c.detail.open || c.detail.achievements_request.as_ref() != Some(&id) || c.detail.achievements.is_some()
                    || c.detail_achievements_key(&c.snapshot).as_ref() != Some(&key) {return false;}
                c.detail.achievements = cached;
                c.detail.achievements.is_some()
            })
        });
    }

    pub(super) fn restore_activity(&self,key:&ActivityKey)->Option<Json> {
        Self::load_activity(self.local_ui_profile.as_deref()?,key)
    }
    fn load_activity(profile:&std::path::Path,key:&ActivityKey)->Option<Json> {
        let bytes=crate::surface_cache::read(profile,"activity",&key.disk_key(),64,1024,TTL)?;
        let mut cached=activity(&serde_json::from_slice(&bytes).ok()?)?;
        cached["cached"]=true.into();
        Some(Json::from_value(&cached))
    }
    pub(super) fn remember_activity(&self,key:&ActivityKey,result:&Value) {
        let Some(profile)=self.local_ui_profile.as_deref() else{return;};
        // An authoritative empty response replaces a prior stale record. An
        // IPC/network failure never reaches this writer.
        let payload=activity(result).unwrap_or(Value::Null);
        if let Ok(bytes)=serde_json::to_vec(&payload) {let _=crate::surface_cache::write(profile,"activity",&key.disk_key(),64,&bytes);}
    }
    /// Last confirmed achievement list for exactly this account and title.
    /// The returned value is always marked `cached`; the live request is still
    /// sent and replaces it. This is presentation data only, never a claim
    /// that the account currently owns the title.
    pub(super) fn restore_achievements(&self,key:&AchievementsKey)->Option<Json> {
        Self::load_achievements(self.local_ui_profile.as_deref()?,key)
    }
    fn load_achievements(profile:&std::path::Path,key:&AchievementsKey)->Option<Json> {
        let bytes=crate::surface_cache::read(profile,"achievements",&key.disk_key(),ACHIEVEMENTS_SLOTS,ACHIEVEMENTS_CAP,TTL)?;
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        if value["locale"] != key.locale { return None; }
        let mut cached=achievements(&value)?;
        cached["cached"]=true.into();
        Some(Json::from_value(&cached))
    }
    pub(super) fn remember_achievements(&self,key:&AchievementsKey,result:&Value) {
        let Some(profile)=self.local_ui_profile.as_deref() else{return;};
        if result["locale"] != key.locale { return; }
        let Some(mut payload)=achievements(result) else{return;};
        payload["locale"] = key.locale.clone().into();
        if let Ok(bytes)=serde_json::to_vec(&payload) {
            if bytes.len()<=ACHIEVEMENTS_CAP {
                let _=crate::surface_cache::write(profile,"achievements",&key.disk_key(),ACHIEVEMENTS_SLOTS,&bytes);
            }
        }
    }
    /// An authoritative non-available reply (for example a delisted title or a
    /// revoked Xbox identity) must replace the prior list on the next open.
    pub(super) fn forget_achievements(&self,key:&AchievementsKey) {
        let Some(profile)=self.local_ui_profile.as_deref() else{return;};
        let _=crate::surface_cache::write(profile,"achievements",&key.disk_key(),ACHIEVEMENTS_SLOTS,b"null");
    }
    pub(super) fn ui_catalog_market(&self)->Option<String> {
        let market=SettingsVm::from_json(&self.snapshot).market;
        if crate::core_entitlements::market_code(&market) {Some(market)} else {crate::wire::host_catalog_market()}
    }
    pub(super) fn invalidate_catalog_scope(&mut self) {
        // Leave Core's wire bookkeeping in place, but retire every presentation
        // owner. A later switch back to the same locale must not revive it.
        self.store_search_request = None;
        self.store_browse_request = None;
        // Home artwork replies only update entries carrying their request ID.
        self.home_art.clear();
        self.home_art_retry_at = None;
        self.recent_art.clear();
        self.global_suggestions = None;
        self.global_suggest_request = None;
        self.global_suggest_after = (self.search_open && self.search.trim().chars().count() >= 2)
            .then(std::time::Instant::now);
        self.home_feed_requests = [None, None];
        self.home_feed_next = [None, None];
        self.store = StoreState {
            generation: self.store.generation,
            selected: self.store.selected.take(),
            search_query: self.store.search_query.clone(),
            ..StoreState::default()
        };
        self.gamepass = GamepassState::default();
        self.feed_epoch = self.feed_epoch.wrapping_add(1);
        self.history_epoch = self.history_epoch.wrapping_add(1);
        self.restore_home_feeds();
        self.restore_warm_home();
        let rebind_metadata = self.detail.open && (self.detail.xbox_auto_read
            || self.detail.metadata.is_some() || self.detail.metadata_request.is_some()
            || self.detail.metadata_retry_at.is_some());
        self.detail.metadata = None;
        self.detail.metadata_request = None;
        self.detail.metadata_loading = rebind_metadata;
        self.detail.metadata_retry_at = rebind_metadata.then(std::time::Instant::now);
        self.detail.metadata_retry_count = 0;
    }

    fn feed_key(&self, market: &str) -> String {
        format!("{market}:{}", self.lang.code())
    }

    pub(super) fn restore_home_feeds(&mut self) {
        let (Some(profile),Some(market))=(self.local_ui_profile.clone(),self.ui_catalog_market()) else{return;};
        let key = self.feed_key(&market);
        let epoch = self.feed_epoch;
        self.cache_hint(move || {
            let load=|method| {
                let bytes=crate::surface_cache::read(&profile,method,&key,8,FEED_CAP,FEED_TTL)?;
                public_page(&serde_json::from_slice(&bytes).ok()?,&market).map(|v|Json::from_value(&v))
            };
            let featured=load(FEEDS[0]);let pass=load(FEEDS[1]);
            Box::new(move |c| {
                if c.feed_epoch != epoch || c.ui_catalog_market().as_ref() != Some(&market) || c.feed_key(&market) != key {return false;}
                let mut changed = false;
                if let Some(page)=featured.filter(|_| c.store.featured.is_none() && (c.home_feed_requests[0].is_some() || c.home_feed_next[0].is_none())) {c.seed_featured(page);changed=true;}
                if let Some(page)=pass.filter(|_| c.gamepass.shelf.is_none() && (c.home_feed_requests[1].is_some() || c.home_feed_next[1].is_none())) {c.gamepass.shelf=Some(page);c.gamepass.phase=GamepassPhase::Rows;changed=true;}
                changed
            })
        });
    }
    pub(super) fn remember_home_feed(&self,index:usize,market:&str,result:&Value) {
        let Some(profile)=self.local_ui_profile.as_deref() else{return;};
        let payload=match public_page(result,market) {
            Some(v)=>v,
            None if result["products"].as_array().is_some_and(Vec::is_empty)=>Value::Null,
            None=>return,
        };
        if let Ok(bytes)=serde_json::to_vec(&payload) {
            if bytes.len()<=FEED_CAP {let _=crate::surface_cache::write(profile,FEEDS[index],&self.feed_key(market),8,&bytes);}
        }
    }
}

impl ActivityKey {
    fn disk_key(&self)->String {
        // This is authenticated presentation scope only. The key is hashed by
        // surface_cache; neither identity nor local paths are stored in records.
        format!("{:?}",(&self.owner,&self.market,&self.target,self.installed.as_ref().map(|fields|&fields[..5])))
    }
}

impl AchievementsKey {
    fn disk_key(&self)->String {
        // Account-bound presentation scope. surface_cache hashes the record
        // name, so neither the player identity nor local paths are stored.
        format!("{:?}",(&self.owner,&self.market,&self.title,&self.locale))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_scene() -> App {
        test_window().0
    }

    fn test_window() -> (App, std::rc::Rc<slint::platform::software_renderer::MinimalSoftwareWindow>) {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        use std::rc::Rc;

        struct TestPlatform(Rc<MinimalSoftwareWindow>);
        impl slint::platform::Platform for TestPlatform {
            fn create_window_adapter(&self) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
                Ok(self.0.clone())
            }
        }
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();
        (App::new().unwrap(), window)
    }

    fn reply(c: &mut Controller, ui: &App, wire: &Wire, id: &str, result: Option<Value>) {
        assert!(wire.complete_request(id));
        match result {
            Some(result) => c.response(ui, wire, id, true, &result, None),
            None => c.response(ui, wire, id, false, &Value::Null,
                Some(&json!({"code":"CATALOG_BUSY","message":"The Store is finishing other requests. Retry shortly."}))),
        }
        assert!(!c.pending.contains_key(id) && !c.pending_labels.contains_key(id));
    }

    fn item(id:&str,state:&str)->Value {
        json!({"id":id,"name":"Achievement","description":"Do it","state":state,
            "secret":false,"revoked":false,"gamerscore":5,"progress":null,"unlockedAt":null})
    }

    #[test]
    fn store_access_renews_visible_game_before_expiry_without_retargeting_accept() {
        use slint::Model;
        let ui = test_scene();
        let (wire, frames) = Wire::capturing_for_tests();
        let mut c = Controller::new(Lang::new("en"));
        c.implemented.extend(["account-library", "store-access", "install-plan", "start-install"].map(str::to_owned));
        c.page = "store".into();
        c.pad_mode = true;
        c.apply_snapshot(&ui, &json!({"auth":{"stored":true,"username":"A"},"settings":{"market":"CZ","firstRunCompleted":true},"credentialStore":{"provider":"portable"}}));
        let id = "AAA000000001";
        let other = "AAA000000002";
        let catalog = |support: &str| Json::from_value(&json!({"products":[{"productId":id,"installability":support}]}));
        c.store.search = Some(catalog("supported"));
        c.store_art_rows = (0, 0);
        c.paint(&ui);
        let card = || ui.get_store_rows().row_data(0).unwrap().cards.row_data(0).unwrap();
        let answer = |c: &mut Controller, products: Value, ttl: i64| {
            let request: Value = serde_json::from_slice(&frames.try_recv().expect("expected Store renewal")[4..]).unwrap();
            assert_eq!(request["method"], "store-access");
            reply(c, &ui, &wire, request["id"].as_str().unwrap(), Some(json!({"account":"A","configuredMarket":"CZ",
                "expiresAtMs":chrono::Utc::now().timestamp_millis()+ttl,"accessByProductId":products})));
        };
        assert!(!card().install_action);
        c.focused = card().action_id;
        c.advance_store_access(&ui, &wire);
        answer(&mut c, json!({(id):"owned"}), 10_000);
        assert!(card().install_action);
        assert_eq!(c.focused, card().focus_id);
        c.focused = card().action_id;
        c.store_access_attempts.clear(); // simulate elapsed request cooldown
        c.page = "downloads".into();
        assert!(c.visible_store_products(&ui).is_empty());
        c.page = "store".into();
        c.store_art_rows = (5, 6);
        c.advance_store_access(&ui, &wire);
        assert!(frames.try_recv().is_err());
        c.store_art_rows = (0, 0);
        c.paint(&ui);
        c.advance_store_access(&ui, &wire);
        let request: Value = serde_json::from_slice(&frames.try_recv().expect("renew before expiry")[4..]).unwrap();
        reply(&mut c, &ui, &wire, request["id"].as_str().unwrap(), None);
        assert!(card().install_action, "an error alone does not revoke a still-valid grant");
        c.store_access_attempts.clear();
        c.advance_store_access(&ui, &wire);
        assert!(card().install_action);
        let before = ui.get_store_rows().row_data(0).unwrap().cards;
        answer(&mut c, json!({(id):"owned"}), 60_000);
        assert!(std::ptr::eq(before.as_any(), ui.get_store_rows().row_data(0).unwrap().cards.as_any()));
        assert!(card().install_action);
        assert_eq!(c.focused, card().action_id);
        c.request_store_access(&ui, &wire, &[other.into()]);
        answer(&mut c, json!({(other):"gamepass"}), 10_000);
        assert!(card().install_action);
        assert!(c.store_access[id].number("expiresAtMs") > c.store_access[other].number("expiresAtMs"));
        c.store_access.get_mut(other).unwrap().set("expiresAtMs", Some(Json::Number(1.0)));
        assert!(c.expire_store_access(&ui));
        assert!(card().install_action && c.product_access(other).is_none());
        assert_eq!(c.focused, card().action_id);
        for state in ["unknown", "unsupported"] {
            c.store.search = Some(catalog(state));
            c.paint(&ui);
            assert!(!card().install_action);
        }
        c.store.search = Some(catalog("supported"));
        c.paint(&ui);
        assert!(card().install_action);
        c.store_access_batch = vec![id.into()];
        for base in ["AAA000000003", "AAA000000004"] {
            c.focused = card().action_id;
            let before = ui.get_store_rows().row_data(0).unwrap().cards;
            c.merge_store_access(&json!({"account":"A","configuredMarket":"CZ","expiresAtMs":chrono::Utc::now().timestamp_millis()+60_000,
                "accessByProductId":{},"subscriptionBaseByOffer":{(id):base}}));
            c.paint(&ui);
            assert!(!std::ptr::eq(before.as_any(), ui.get_store_rows().row_data(0).unwrap().cards.as_any()));
            assert!(card().install_action && card().action_target == base);
            assert_eq!(c.focused, card().focus_id);
        }
        c.focused = card().action_id;
        c.merge_store_access(&json!({"account":"A","configuredMarket":"CZ","expiresAtMs":chrono::Utc::now().timestamp_millis()+60_000,"accessByProductId":{}}));
        c.paint(&ui);
        assert!(!card().install_action);
        assert_eq!(c.focused, card().focus_id);
        c.store_access_attempts.clear();
        c.request_store_access(&ui, &wire, &[id.into()]);
        for user in ["B", "A"] {
            c.apply_snapshot(&ui, &json!({"auth":{"stored":true,"username":user},"settings":{"market":"CZ","firstRunCompleted":true},"credentialStore":{"provider":"portable"}}));
        }
        answer(&mut c, json!({(id):"owned"}), 60_000);
        assert!(c.product_access(id).is_none(), "delayed pre-switch reply must not restore access");
    }

    #[test]
    fn store_access_recent_collection_renews_on_reentry_and_expires_without_reply() {
        use slint::Model;
        let ui = test_scene();
        let (wire, frames) = Wire::capturing_for_tests();
        let mut c = Controller::new(Lang::new("en"));
        c.implemented.extend(["account-library", "store-access", "install-plan", "start-install"].map(str::to_owned));
        c.apply_snapshot(&ui, &json!({"auth":{"stored":true,"username":"A"},"settings":{"market":"CZ","firstRunCompleted":true},"credentialStore":{"provider":"portable"}}));
        let id = "AAA000000001";
        c.gamepass.shelf = Some(Json::from_value(&json!({"products":[{"productId":id,"installability":"supported","includedWith":"Game Pass"}]})));
        let open = |c: &mut Controller| c.intent(&ui, &wire, "fixture", &crate::domain::connection::Connection::Ready, "home-gamepass-all", "", "");
        open(&mut c);
        assert!(c.recent_collection_open);
        let card = || ui.get_store_rows().row_data(0).unwrap().cards.row_data(0).unwrap();
        assert!(!card().install_action);
        let verify = |c: &mut Controller, ttl: i64| {
            let request: Value = serde_json::from_slice(&frames.try_recv().unwrap()[4..]).unwrap();
            assert_eq!(request["method"], "store-access");
            assert_eq!(request["args"], json!([[id]]));
            reply(c, &ui, &wire, request["id"].as_str().unwrap(), Some(json!({"account":"A","configuredMarket":"CZ",
                "expiresAtMs":chrono::Utc::now().timestamp_millis()+ttl,"accessByProductId":{(id):"gamepass"}})));
        };
        c.store_art_rows = (0, 0);
        c.advance_store_access(&ui, &wire);
        verify(&mut c, 10_000);
        assert!(card().install_action);
        c.store_access_attempts.clear();
        c.store_art_rows = (3, 5);
        c.advance_store_access(&ui, &wire);
        assert!(frames.try_recv().is_err());
        c.navigate(&ui, "home");
        open(&mut c);
        c.store_art_rows = (0, 0);
        c.advance_store_access(&ui, &wire);
        assert!(card().install_action);
        verify(&mut c, 60_000);
        assert!(card().install_action && card().product_id == id);
        c.store_access.get_mut(id).unwrap().set("expiresAtMs", Some(Json::Number(1.0)));
        assert!(c.expire_store_access(&ui));
        assert!(!card().install_action && card().action == "Store page");
    }

    #[test]
    fn store_access_held_pointer_cannot_switch_install_target() {
        use slint::{ComponentHandle, LogicalPosition, PhysicalSize, Rgb8Pixel, platform::WindowEvent};
        use std::{cell::Cell, rc::Rc};
        let (ui, window) = test_window();
        window.set_size(PhysicalSize::new(1520, 960));
        ui.show().unwrap();
        let position = Rc::new(Cell::new(None));
        let out = position.clone();
        ui.global::<crate::generated::Focus>().on_publish(move |_, id, _, x, y, w, h, on| {
            if on && id == 3400 { out.set(Some(LogicalPosition::new(x+w/2., y+h/2.))); }
        });
        let clicks = Rc::new(Cell::new(0));
        let out = clicks.clone();
        ui.on_intent(move |action, _, _| if action == "store-action" { out.set(out.get()+1); });
        let mut c = Controller::new(Lang::new("en"));
        c.implemented.extend(["account-library", "store-access", "install-plan", "start-install"].map(str::to_owned));
        c.page = "store".into();
        c.apply_snapshot(&ui, &json!({"auth":{"stored":true,"username":"A"},"settings":{"market":"CZ","firstRunCompleted":true},"credentialStore":{"provider":"portable"}}));
        let id = "AAA000000001";
        c.store.search = Some(Json::from_value(&json!({"products":[{"productId":id,"title":"Test","installability":"supported"}]})));
        c.store_access_batch = vec![id.into()];
        let paint = |c: &mut Controller, base: &str| {
            c.merge_store_access(&json!({"account":"A","configuredMarket":"CZ","expiresAtMs":chrono::Utc::now().timestamp_millis()+60_000,
                "accessByProductId":{},"subscriptionBaseByOffer":{(id):base}}));
            c.paint(&ui);
            let mut pixels = vec![Rgb8Pixel::default(); 1520*960];
            for _ in 0..3 {
                slint::platform::update_timers_and_animations();
                window.draw_if_needed(|r| { r.render(&mut pixels, 1520); });
            }
        };
        paint(&mut c, "AAA000000002");
        for base in ["AAA000000002", "AAA000000003"] {
            let position = position.get().unwrap();
            let button = slint::platform::PointerEventButton::Left;
            ui.window().dispatch_event(WindowEvent::PointerMoved { position });
            ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
            paint(&mut c, base);
            ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
            assert_eq!(clicks.get(), 1, "only the unchanged target may receive the click");
        }
    }

    #[test]
    fn store_access_expiry_blocks_only_the_expired_click_and_busy_releases_focus() {
        use slint::Model;
        let ui = test_scene();
        let (wire, frames) = Wire::capturing_for_tests();
        let mut c = Controller::new(Lang::new("en"));
        c.implemented.extend(["account-library", "store-access", "install-plan", "start-install"].map(str::to_owned));
        c.page = "store".into();
        c.pad_mode = true;
        c.apply_snapshot(&ui, &json!({"auth":{"stored":true,"username":"A"},"settings":{"market":"CZ","firstRunCompleted":true},"credentialStore":{"provider":"portable"}}));
        let id = "AAA000000001";
        let other = "AAA000000002";
        let proof = |product: &str, at: i64| Json::from_value(&json!({"account":"A","configuredMarket":"CZ","expiresAtMs":at,"accessByProductId":{(product):"owned"}}));
        let current = chrono::Utc::now().timestamp_millis() + 60_000;
        c.store.browse = Some(Json::from_value(&json!({"products":[{"productId":id,"installability":"supported"}]})));
        let card = || ui.get_store_rows().row_data(0).unwrap().cards.row_data(0).unwrap();
        c.store_access.insert(id.into(), proof(id, current));
        c.paint(&ui);
        assert!(card().install_action && card().action_enabled);
        c.focused = card().action_id;
        c.store_access.insert(id.into(), proof(id, 1));
        c.store_action(&ui, &wire, id);
        assert!(!card().install_action && frames.try_recv().is_err());
        assert_eq!(c.focused, card().focus_id);
        c.store_access.insert(id.into(), proof(id, current));
        c.paint(&ui);
        c.focused = card().action_id;
        c.store_access.insert(other.into(), proof(other, 1));
        c.store_action(&ui, &wire, id);
        let request: Value = serde_json::from_slice(&frames.try_recv().unwrap()[4..]).unwrap();
        assert_eq!(request["method"], "install-plan");
        assert!(card().install_action && card().busy);
        assert_eq!(c.focused, card().focus_id);
        assert!(frames.try_recv().is_err());
    }

    #[test]
    fn batched_scope_reconciles_grants_detail_store_and_queue() {
        use slint::Model;
        let ui=test_scene();
        let mut c=Controller::new(Lang::new("en"));
        c.implemented.extend(["account-library","install-plan","start-install"].map(str::to_owned));
        let snapshot=|user:&str|json!({"auth":{"stored":true,"username":user},"settings":{"market":"CZ","firstRunCompleted":true},"credentialStore":{"provider":"portable"}});
        c.apply_snapshot(&ui,&snapshot("A"));
        c.library.loaded_identity=c.library_identity();
        let first=Json::from_value(&json!({"products":[
            {"productId":"AAA000000001","access":"gamepass","installability":"supported"},
            {"productId":"AAA000000002","access":"owned","installability":"supported"},
            {"productId":"AAA000000003","access":"bundle","libraryBundleSources":["gone"],"installability":"supported"},
            {"productId":"AAA000000004","access":"bundle","libraryBundleSources":["gone"],"installability":"supported"}]}));
        c.library.page=Some(std::rc::Rc::new(first.clone()));
        c.detail.open=true;c.detail.kind="catalog".into();c.detail.back_to="library".into();c.detail.product_id="AAA000000001".into();
        assert!(c.can_install_detail());
        let mut second=Json::from_value(&json!({"products":[{"productId":"AAA000000003","access":"bundle","libraryBundleSources":["parent"],"installability":"supported"}],
            "accessByProductId":{"AAA000000001":"gamepass","AAA000000002":"owned","gone":"owned","parent":"owned"}}));
        append_products(&mut second,Some(first));assert_eq!(second.items("products").len(),4);
        let mut third=Json::from_value(&json!({"products":[],"accessByProductId":{"AAA000000002":"owned","parent":"owned"}}));
        append_products(&mut third,Some(second));c.library.page=Some(std::rc::Rc::new(third));
        assert!(!c.can_install_detail() && c.library_product("AAA000000004").is_none());
        for id in ["AAA000000002","AAA000000003"] {c.detail.product_id=id.into();assert!(c.can_install_detail());}
        let mut fourth=Json::from_value(&json!({"products":[],"accessByProductId":{"AAA000000002":"owned"}}));
        append_products(&mut fourth,c.library.page.take().map(std::rc::Rc::unwrap_or_clone));
        c.library.page=Some(std::rc::Rc::new(fourth));assert!(!c.can_install_detail());
        c.detail.product_id="AAA000000002".into();assert!(c.can_install_detail());
        c.detail.close();c.apply_snapshot_frame(&ui,&snapshot("B"),false);c.apply_snapshot(&ui,&snapshot("A"));
        assert!(c.library.page.is_none());
        c.page="store".into();c.store.search=Some(Json::from_value(&json!({"products":[{"productId":"AAA000000001","installability":"supported"}]})));
        let grant=|at:i64|Json::from_value(&json!({"account":"A","configuredMarket":"CZ","expiresAtMs":at,"accessByProductId":{"AAA000000001":"owned"}}));
        c.store_access.insert("AAA000000001".into(),grant(chrono::Utc::now().timestamp_millis()+60000));c.paint(&ui);
        let install=||ui.get_store_rows().row_data(0).unwrap().cards.row_data(0).unwrap().install_action;
        assert!(install());c.store_access.insert("AAA000000001".into(),grant(1));assert!(c.expire_store_access(&ui));assert!(!install());
        c.page="downloads".into();let mut data=snapshot("A");data["downloads"]=json!([{"id":"live","title":"Transfer","status":"running","kind":"install"}]);
        c.apply_snapshot(&ui,&data);assert_eq!(ui.get_queue_rows().row_count(),1);
        c.queue_visible.insert("d:live".into());c.apply_snapshot(&ui,&snapshot("A"));assert!(c.queue_visible.is_empty());
    }

    #[test]
    fn background_feed_restores_only_before_live_result_in_current_epoch() {
        let ui=test_scene();let (_root,profile)=crate::surface_cache::test_profile();
        let mut c=Controller::new(Lang::new("en"));c.set_notification_store(&profile);
        c.apply_snapshot(&ui,&json!({"settings":{"market":"CZ","firstRunCompleted":true}}));
        let page=json!({"market":"CZ","products":[{"productId":"AAA000000001","title":"cached","installability":"supported"}]});
        c.remember_home_feed(0,"CZ",&page);c.background_cache();
        let read=|c:&mut Controller| {c.restore_home_feeds();c.cache_reader.as_ref().unwrap().ready.recv_timeout(Duration::from_secs(3)).unwrap()};
        let stale=read(&mut c);c.feed_epoch+=1;assert!(!stale(&mut c));
        assert!(read(&mut c)(&mut c));assert!(c.store.featured.is_some());
        let late=read(&mut c);c.seed_featured(Json::from_value(&json!({"products":[]})));assert!(!late(&mut c));
        assert!(c.store.featured.as_ref().unwrap().items("products").is_empty());
        c.notifications.flush_writes();
    }

    #[test]
    fn only_available_well_formed_achievement_lists_are_restorable() {
        assert!(achievements(&json!({"status":"available","items":[item("a","unlocked")],"partial":false})).is_some());
        assert!(achievements(&json!({"status":"available","items":[],"partial":true})).is_some());
        for bad in [
            json!({"status":"error"}),
            json!({"status":"signed-out"}),
            json!({"status":"available","items":[item("a","unlocked")]}),
            json!({"status":"available","items":[{"id":"","name":"A","state":"unlocked"}],"partial":false}),
            json!({"status":"available","items":[{"id":"a","name":"A","state":"unknown"}],"partial":false}),
            json!({"status":"available","items":[{"id":"a","name":"A","state":"unlocked","gamerscore":10001}],"partial":false}),
            json!({"status":"available","items":[{"id":"a","name":"A","state":"unlocked","progress":101.0}],"partial":false}),
        ] {
            assert!(achievements(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn catalog_feed_disk_cache_separates_languages() {
        let (_temp, profile) = crate::surface_cache::test_profile();
        let mut c = Controller::new(Lang::new("en"));
        c.set_notification_store(&profile);
        c.snapshot = Json::from_value(&json!({"settings":{"market":"CZ"}}));
        c.remember_home_feed(0, "CZ", &json!({"market":"CZ",
            "products":[{"productId":"AAA000000001","title":"English fixture"}]}));
        c.lang = Lang::new("pl-PL");
        c.restore_home_feeds();
        assert!(c.store.featured.is_none());
        c.lang = Lang::new("en");
        c.restore_home_feeds();
        assert_eq!(c.store.featured.unwrap().items("products")[0].text("title"), Some("English fixture"));
    }

    #[test]
    fn home_art_ignores_late_replies_after_language_change() {
        let ui = test_scene();
        let product = "AAA000000001";
        let snapshot = |lang: &str| json!({
            "settings": {"interfaceLanguage": lang, "market": "CZ"},
            "games": [{"id": "fixture", "storeId": product, "title": "Fixture"}]
        });

        for method in [crate::core_catalog::ARTWORK, "game-details"] {
            let (wire, _frames) = Wire::capturing_for_tests();
            let mut c = Controller::new(Lang::new("en"));
            c.implemented = vec![method.into()];
            c.apply_snapshot(&ui, &snapshot("en"));
            c.refresh_home_art(&ui, &wire);
            let old = c.home_art[0].request.clone().unwrap();
            assert_eq!(c.pending[&old], method);
            c.home_art[0].details = Some(Json::from_value(&json!({"heroUrl": "cached-en"})));
            c.home_art_retry_at = Some(std::time::Instant::now() + Duration::from_secs(60));
            c.apply_snapshot(&ui, &snapshot("en"));
            assert_eq!(c.cached_product_art(product, true), Some("cached-en"));

            c.apply_snapshot(&ui, &snapshot("pl-PL"));
            assert_eq!(c.lang.code(), "pl-PL");
            assert!(c.home_art.is_empty() && c.home_art_retry_at.is_none());
            c.refresh_home_art(&ui, &wire);
            let current = c.home_art[0].request.clone().unwrap();
            assert_ne!(old, current);

            let result = |hero: &str| {
                let row = json!({"productId": product, "heroUrl": hero});
                if method == crate::core_catalog::ARTWORK {
                    json!({"products": [row]})
                } else {
                    row
                }
            };
            reply(&mut c, &ui, &wire, &old, Some(result("late-en")));
            assert_eq!(c.cached_product_art(product, true), None);
            assert_eq!(c.home_art[0].request.as_ref(), Some(&current));
            reply(&mut c, &ui, &wire, &current, Some(result("fresh-pl")));
            assert_eq!(c.cached_product_art(product, true), Some("fresh-pl"));
        }
    }

    #[test]
    fn catalog_scope_restarts_query_and_never_adopts_old_pages_or_errors() {
        let ui = test_scene();
        let (wire, frames) = Wire::capturing_for_tests();
        let mut c = Controller::new(Lang::new("en"));
        c.page = "store".into();
        c.implemented = vec!["catalog-search".into(), "catalog-browse".into(), "catalog-featured".into()];
        let snapshot = |lang, market| json!({"settings":{"interfaceLanguage":lang,"market":market,"firstRunCompleted":true}});
        let request = |method, args: Value| {
            let frame: Value = serde_json::from_slice(&frames.try_recv().unwrap()[4..]).unwrap();
            assert_eq!(frame["method"], method);
            assert_eq!(frame["args"], args);
            frame["id"].as_str().unwrap().to_owned()
        };
        let page = |id, cursor: &str| json!({"products":[{"productId":id}],"hasMore":true,"cursor":cursor});
        c.apply_snapshot(&ui, &snapshot("en", "CZ"));
        c.store_search(&ui, &wire, "Łódź");
        let first = request("catalog-search", json!(["Łódź"]));
        reply(&mut c, &ui, &wire, &first, Some(page("AAA000000001", "cursor-en")));
        c.store_load_more(&ui, &wire);
        let old_page = request("catalog-search", json!(["Łódź", "cursor-en"]));
        c.store_load_browse(&ui, &wire);
        let old_browse = request("catalog-browse", json!([]));

        c.apply_snapshot(&ui, &snapshot("pl-PL", "CZ"));
        c.initial(&ui, &wire);
        let stale_error = request("catalog-search", json!(["Łódź"]));
        assert!(frames.try_recv().is_err(), "visible search must not restart hidden featured reads");
        c.apply_snapshot(&ui, &snapshot("en", "CZ"));
        c.initial(&ui, &wire);
        let current = request("catalog-search", json!(["Łódź"]));
        // A featured response can also have been started before submitting a
        // query. It may seed the landing, but must not start another read here.
        c.store_load_featured(&ui, &wire, false);
        let featured = request("catalog-featured", json!([]));
        reply(&mut c, &ui, &wire, &featured, Some(json!({"market":"CZ","products":[],"hasMore":true,"cursor":"paid-2"})));
        assert!(frames.try_recv().is_err(), "featured may not start hidden browse under a search");
        c.store_load_browse(&ui, &wire);
        let current_browse = request("catalog-browse", json!(["paid-2"]));
        reply(&mut c, &ui, &wire, &old_page, Some(page("AAA000000002", "stale-cursor")));
        reply(&mut c, &ui, &wire, &stale_error, None);
        reply(&mut c, &ui, &wire, &old_browse, None);
        assert!(c.store.searching && c.store.search_error.is_none() && c.store.search.is_none());
        assert!(c.store.browse_loading && c.store.browse_error.is_none());
        reply(&mut c, &ui, &wire, &current, Some(page("AAA000000004", "fresh-cursor")));
        c.store_load_more(&ui, &wire);
        let more = request("catalog-search", json!(["Łódź", "fresh-cursor"]));
        reply(&mut c, &ui, &wire, &more, Some(page("AAA000000005", "next")));
        assert!(c.store.browse_loading, "search pagination must complete before the browse reply");
        reply(&mut c, &ui, &wire, &current_browse, Some(page("AAA000000003", "paid-3")));
        let rows = c.store.search.as_ref().unwrap().items("products");
        assert_eq!(rows.iter().filter_map(|row| row.text("productId")).collect::<Vec<_>>(), ["AAA000000004", "AAA000000005"]);
        c.apply_snapshot(&ui, &snapshot("en", "PL"));
        c.initial(&ui, &wire);
        let current = request("catalog-search", json!(["Łódź"]));
        reply(&mut c, &ui, &wire, &current, None);
        assert!(!c.store.searching && c.store.search_error.is_some());
    }

    #[test]
    fn locale_switch_restarts_visible_gamepass_and_suggestions() {
        let ui = test_scene();
        let (wire, frames) = Wire::capturing_for_tests();
        let mut c = Controller::new(Lang::new("en"));
        c.page = "store".into();
        c.recent_collection_open = true;
        c.implemented = vec!["catalog-recent-gamepass".into(), "catalog-search".into()];
        let state = |lang| json!({"settings":{"interfaceLanguage":lang,"market":"CZ","firstRunCompleted":true}});
        let request = |method, args: Value| {
            let frame: Value = serde_json::from_slice(&frames.try_recv().unwrap()[4..]).unwrap();
            assert_eq!(frame["method"], method);
            assert_eq!(frame["args"], args);
            frame["id"].as_str().unwrap().to_owned()
        };
        c.apply_snapshot(&ui, &state("en"));
        c.search_open = true;
        c.search = "game".into();
        c.global_suggest_after = Some(std::time::Instant::now());
        c.initial(&ui, &wire);
        let en_collection = request("catalog-recent-gamepass", json!([]));
        c.advance_global_search(&ui, &wire);
        let en_suggestions = request("catalog-search", json!(["game"]));
        c.apply_snapshot(&ui, &state("pl-PL"));
        c.initial(&ui, &wire);
        let pl_collection = request("catalog-recent-gamepass", json!([]));
        c.advance_global_search(&ui, &wire);
        let pl_suggestions = request("catalog-search", json!(["game"]));
        reply(&mut c, &ui, &wire, &en_collection, None);
        reply(&mut c, &ui, &wire, &en_suggestions, Some(json!({"products":[]})));
        assert_eq!(c.gamepass.phase, GamepassPhase::Loading);
        assert!(c.global_suggestions.is_none() && c.global_suggestions_loading());
        let fresh = json!({"market":"CZ","products":[{"productId":"AAA000000001","title":"Polski"}]});
        reply(&mut c, &ui, &wire, &pl_collection, Some(fresh.clone()));
        reply(&mut c, &ui, &wire, &pl_suggestions, Some(fresh));
        assert_eq!(c.gamepass.phase, GamepassPhase::Rows);
        assert_eq!(c.gamepass.shelf.unwrap().items("products")[0].text("title"), Some("Polski"));
        assert_eq!(c.global_suggestions.unwrap().items("products")[0].text("title"), Some("Polski"));
    }

    #[test]
    fn warm_history_survives_language_switch_without_adopting_old_artwork() {
        let ui = test_scene();
        let (_temp, profile) = crate::surface_cache::test_profile();
        let mut c = Controller::new(Lang::new("en"));
        c.set_notification_store(&profile);
        let state = |lang, market| json!({"settings":{"interfaceLanguage":lang,"market":market,"firstRunCompleted":true},
            "auth":{"stored":true,"username":"fixture-store","player":"fixture-player"}});
        c.apply_snapshot(&ui, &state("en", "CZ"));
        let owner = Controller::home_history_owner(&c.snapshot).unwrap();
        c.home_history = Some((owner, Json::from_value(&json!([
            {"titleId":"123","name":"Xbox fixture","lastPlayed":"2026-11-23T10:00:00Z"}
        ]))));
        c.remember_warm_history();
        c.recent_art.push(RecentArtwork { title_id: 123, market: "CZ".into(), request: None,
            attempts: 1, retry_at: None, hero: None, product_id: Some("AAA000000001".into()) });
        c.remember_warm_art();

        let mut restart = Controller::new(Lang::new("en"));
        restart.set_notification_store(&profile);
        restart.apply_snapshot(&ui, &state("pl-PL", "CZ"));
        assert_eq!(restart.lang.code(), "pl-PL");
        assert_eq!(restart.home_history.as_ref().unwrap().1.items("")[0].text("name"), Some("Xbox fixture"));
        assert!(restart.recent_art.is_empty());
        restart.apply_snapshot(&ui, &state("en", "CZ"));
        assert_eq!(restart.recent_art[0].product_id.as_deref(), Some("AAA000000001"));
        restart.apply_snapshot(&ui, &state("en", "PL"));
        assert!(restart.home_history.is_some() && restart.recent_art.is_empty());
        restart.apply_snapshot(&ui, &state("en", "CZ"));
        let (wire, _frames) = Wire::capturing_for_tests();
        let late = restart.send(&ui, &wire, "catalog-search", vec![json!({"xboxTitleId":"123"})], "recent-art").unwrap();
        restart.recent_art[0].request = Some(late.clone());
        let mut other = state("en", "CZ");
        other["auth"]["player"] = "other-fixture-player".into();
        restart.apply_snapshot(&ui, &other);
        reply(&mut restart, &ui, &wire, &late, Some(json!({"xboxTitleId":"123","productId":"AAA000000001"})));
        assert!(restart.home_history.is_none() && restart.recent_art.is_empty());
    }

    #[test]
    fn detail_locale_rebinds_metadata_only_and_retires_stale_failure() {
        let ui = test_scene();
        let (wire, frames) = Wire::capturing_for_tests();
        let mut c = Controller::new(Lang::new("en"));
        c.page = "library".into();
        c.implemented = vec!["game-details".into()];
        let product = "AAA000000001";
        let state = |lang| json!({"settings":{"interfaceLanguage":lang,"market":"CZ","firstRunCompleted":true},
            "games":[{"id":"fixture","storeId":product,"title":"Installed fixture"}]});
        let request = || {
            let frame: Value = serde_json::from_slice(&frames.try_recv().unwrap()[4..]).unwrap();
            assert_eq!(frame["method"], "game-details");
            assert_eq!(frame["args"], json!(["fixture"]));
            frame["id"].as_str().unwrap().to_owned()
        };
        c.apply_snapshot(&ui, &state("en"));
        assert!(c.set_game_detail("fixture", false));
        c.apply_snapshot(&ui, &state("pl-PL"));
        c.frame(&ui, &wire);
        assert!(frames.try_recv().is_err(), "local shortcut detail must not start a metadata read");

        c.open_game_detail(&ui, &wire, "fixture");
        let old = request();
        c.detail.activity = Some(Json::from_value(&json!({"fixture":true})));
        c.apply_snapshot(&ui, &state("en"));
        c.frame(&ui, &wire);
        let current = request();
        reply(&mut c, &ui, &wire, &old, None);
        assert_eq!(c.detail.metadata_request.as_deref(), Some(current.as_str()));
        assert!(c.detail.metadata_loading && c.detail.metadata_retry_at.is_none());
        reply(&mut c, &ui, &wire, &current, Some(json!({"productId":product,"description":"New description"})));
        assert_eq!(c.detail.metadata.as_ref().unwrap().text("description"), Some("New description"));
        assert!(c.detail.activity.is_some() && frames.try_recv().is_err());
    }

    #[test]
    fn achievement_cache_key_separates_accounts_markets_targets_and_locales() {
        let key=||AchievementsKey{owner:"player".into(),market:"CZ".into(),title:"product".into(),locale:"cs-CZ".into()};
        let mut other=key();other.owner="other".into();
        assert_ne!(key().disk_key(),other.disk_key());
        let mut other=key();other.market="US".into();
        assert_ne!(key().disk_key(),other.disk_key());
        let mut other=key();other.title="product2".into();
        assert_ne!(key().disk_key(),other.disk_key());
        let mut other=key();other.locale="pl-PL".into();
        assert_ne!(key().disk_key(),other.disk_key());
        assert_eq!(key().disk_key(),key().disk_key());
    }

    #[test]
    fn achievement_disk_cache_rejects_existing_records_without_locale() {
        let (_temp, profile) = crate::surface_cache::test_profile();
        let mut controller = Controller::new(crate::i18n::Lang::new("pl-PL"));
        controller.set_notification_store(&profile);
        let key = AchievementsKey {
            owner: "player".into(), market: "PL".into(), title: "product".into(), locale: "pl-PL".into(),
        };
        let unmarked = json!({"status":"available","partial":false,"items":[item("a","unlocked")]});
        crate::surface_cache::write(&profile, "achievements", &key.disk_key(),
            ACHIEVEMENTS_SLOTS, &serde_json::to_vec(&unmarked).unwrap()).unwrap();
        assert!(controller.restore_achievements(&key).is_none());
    }

    #[test]
    fn public_feed_cache_keeps_art_but_no_install_or_price_fields() {
        let feed = json!({"market":"CZ","products":[{
            "productId":"AAA000000001","title":"Public title","publisher":"Fixture",
            "installability":"supported","installProductId":"AAA000000002",
            "packageFormat":"MSIXVC","supportNote":"Live only","price":"1 Kč"
        }]});
        let cached = public_page(&feed,"CZ").unwrap();
        assert_eq!(cached["products"][0], json!({"productId":"AAA000000001","title":"Public title","publisher":"Fixture"}));
        assert!(public_page(&feed,"US").is_none());
        let mut excluded = feed;
        excluded["products"][0]["installability"] = json!("unsupported");
        let warm = public_page(&excluded,"CZ").unwrap();
        let restored = public_page(&warm,"CZ").unwrap();
        assert_eq!(restored["products"][0]["skipChartPreview"], true);
        assert!(restored["products"][0].get("installability").is_none());
    }
}
