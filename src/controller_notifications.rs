//! Uses existing read-only social channels, with independent request ownership.
use super::*;
use std::time::{Duration, Instant};
fn inbox_delay(in_game: bool, failures: u8) -> Duration {
    if !in_game {
        return Duration::from_secs(60);
    }
    let base = crate::core_social::INBOX_FRESHNESS;
    base.saturating_mul(1 << failures.min(4))
        .min(Duration::from_secs(60))
}
impl Controller {
    pub(super) fn show_notifications(&mut self, ui: &App, wire: &Wire, open: bool) {
        if open && self.text_entry_active {
            use slint::ComponentHandle;
            self.text_entry_active = false;
            ui.global::<crate::generated::Focus>().set_text_entry(false);
            ui.invoke_focus_navigation();
        }
        self.notifications_open = open;
        self.paint(ui);
        self.refresh_home_art(ui, wire);
    }

    pub(crate) fn notification_pointer_down(&mut self, ui: &App, wire: &Wire, x: f32, y: f32) {
        if self.notifications_open && !ui.invoke_notification_contains(x, y) {
            self.show_notifications(ui, wire, false);
        }
    }

    pub(crate) fn game_updates_requestable(&self) -> bool {
        self.can_check_game_updates()
            && self.package_request.is_none() && self.package_scope.is_none()
            && !self.pending.values().any(|method| matches!(method.as_str(), "check-game-updates" | "game-update-preview" | "install-plan" | "start-install"))
            && !self.snapshot.child("componentUpdates").is_some_and(|status| status.flag("applying")==Some(true))
    }
    pub fn set_notification_store(&mut self, profile: &std::path::Path) {
        if profile.is_absolute() {
            self.notifications.storage = Some(profile.join("notification-reads"));
            self.notifications.loaded = false;
            self.local_ui_profile = Some(profile.to_owned());
            self.images.set_cache_profile(profile);
        }
    }
    pub fn advance_notifications(&mut self, ui: &App, wire: &Wire, visible: bool, focused: bool) {
        self.notifications.sync(&self.snapshot);
        self.advance_achievement_notices(ui,wire);
        if visible { self.advance_chat_invite_mailbox(ui, wire); }
        let game_inbox = self.game_notice_inbox_due();
        if game_inbox {
            self.advance_game_notice_sender(ui, wire);
        }
        if visible
            && self.implemented("check-game-updates")
            && self
                .notifications
                .next_updates
                .is_some_and(|next| Instant::now() >= next)
        {
            self.notifications.next_updates =
                Some(Instant::now() + std::time::Duration::from_secs(10));
            if self.game_updates_requestable()
                && crate::notifications::updates_due(&self.snapshot, chrono::Utc::now())
            {
                if self
                    .send(
                        ui,
                        wire,
                        "check-game-updates",
                        vec![json!({"background":true})],
                        "background-game-updates",
                    )
                    .is_ok()
                {
                    self.notifications.next_updates =
                        Some(Instant::now() + std::time::Duration::from_secs(1800));
                }
            }
        }
        let auth_running =
            self.snapshot.child("auth").and_then(|v| v.flag("running")) == Some(true);
        if self.remember_focused_conversation(ui, visible && focused) { self.paint(ui); }
        if (visible || game_inbox) && self.notifications.scope.is_some()
            && !auth_running
            && !self.notifications.friends_attempted
            && self.implemented("xbox-social-friends")
        {
            self.notifications.friends_attempted = true;
            if !self.pending.values().any(|value| value == "xbox-social-friends") {
                let owner = self.notifications.scope.clone().unwrap();
                if let Ok(id) = self.send(ui, wire, "xbox-social-friends", vec![], "notification-friends") {
                    self.notifications.friends_request = Some((id, owner));
                }
            }
        }
        if self.notifications.scope.is_none()
            || !self.implemented("xbox-social-inbox")
            || auth_running
            || self.notifications.inbox_request.is_some()
            || self.pending.values().any(|method| method == "xbox-social-inbox")
            || self.notifications.next.is_some_and(|next| Instant::now() < next)
        {
            return;
        }
        self.notifications.next = Some(Instant::now() + inbox_delay(game_inbox, self.notifications.inbox_failures));
        let owner = self.notifications.scope.clone().unwrap();
        match self.send(ui, wire, "xbox-social-inbox", vec![], "notification-inbox") {
            Ok(id) => {
                self.bind_game_notice_inbox(&id);
                self.notifications.inbox_request = Some((id, owner));
            }
            Err(_) => {
                self.set_notice_inbox_schedule(game_inbox, false);
                self.notifications.failed = true;
                self.paint(ui);
            }
        }
    }

    fn remember_focused_conversation(&mut self, ui: &App, focused: bool) -> bool {
        if focused
            && self.social_open
            && self.social.tab == "chats"
            && !self.social.choosing_chat
            && !self.notifications_open
            && self.dialog.is_none()
            && self.picker.is_none()
            && self.menu.is_none()
            && !self.content.open
            && !ui.get_shutdown_pending()
            && !ui.get_booting()
            && self.snapshot.child("auth").and_then(|v| v.flag("running")) != Some(true)
            && self.notifications.account.is_some()
            && self.social.identity == self.notifications.account
        {
            if let (Some(peer), Some(messages)) = (
                self.social.selected.as_deref(),
                self.social.conversation.as_ref(),
            ) {
                return self.notifications.viewed(peer, messages);
            }
        }
        false
    }
    fn set_notice_inbox_schedule(&mut self, in_game: bool, ok: bool) {
        let failures = if ok {
            0
        } else {
            self.notifications.inbox_failures.saturating_add(1)
        };
        self.notifications.inbox_failures = failures;
        // Count from the response, not the moment it queued for the worker.
        self.notifications.next = Some(Instant::now() + inbox_delay(in_game, failures));
    }
    pub(super) fn notification_response(
        &mut self,
        ui: &App,
        wire: &Wire,
        id: &str,
        label: &str,
        ok: bool,
        result: &Value,
    ) {
        self.notification_response_with(ui,wire,id,label,ok,result,|title, body| {
            // Normal priority only. The desktop owns DND; do not emit
            // a replacement window or sound when the portal declines.
            let _ = crate::platform::notify_desktop(title, body);
        });
    }

    fn notification_response_with(
        &mut self, ui:&App, wire:&Wire, id:&str, label:&str, ok:bool, result:&Value,
        desktop:impl FnMut(&str,&str),
    ) {
        self.notifications.sync(&self.snapshot);
        if !self.notifications.accept(id, label == "notification-inbox") {
            return;
        }
        if label == "notification-inbox" {
            self.set_notice_inbox_schedule(self.game_notice_inbox_due(), ok);
            self.notifications.failed = !ok;
            if ok {
                let (visible,focused)=crate::app::notification_window_state(ui);
                self.remember_focused_conversation(ui,visible && focused);
                self.offer_message_alerts(id, result, chrono::Utc::now(), desktop);
                self.notifications.inbox = Some(Json::from_value(result));
                if self.social.identity == self.notifications.account {
                    self.social.inbox = self.notifications.inbox.clone();
                }
                if (visible || self.game_notice_inbox_due()) && self.implemented("xbox-social-friends")
                    && (!self.game_notice_inbox_due() || self.notifications.friends.is_none())
                    && self.notifications.friends_request.is_none()
                    && self
                        .notifications
                        .inbox
                        .as_ref()
                        .is_some_and(|v| v.items("").iter().any(|r| r.flag("unread") == Some(true)))
                {
                    let owner = self.notifications.scope.clone().unwrap();
                    if let Ok(request) = self.send(
                        ui,
                        wire,
                        "xbox-social-friends",
                        vec![],
                        "notification-friends",
                    ) {
                        self.notifications.friends_request = Some((request, owner));
                    }
                }
            }
        } else if ok {
            self.notifications.friends = Some(Json::from_value(result));
            if self.social.identity == self.notifications.account {
                self.social.friends = self.notifications.friends.clone();
            }
        }
        self.paint(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deferred_social_poll_resumes_once_and_never_uses_the_previous_account() {
        use slint::platform::software_renderer::{MinimalSoftwareWindow,RepaintBufferType};
        struct TestPlatform(std::rc::Rc<MinimalSoftwareWindow>);
        impl slint::platform::Platform for TestPlatform {
            fn create_window_adapter(&self)->Result<std::rc::Rc<dyn slint::platform::WindowAdapter>,slint::PlatformError> { Ok(self.0.clone()) }
        }
        slint::platform::set_platform(Box::new(TestPlatform(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer)))).unwrap();
        let ui=App::new().unwrap();
        for switched in [false,true] {
            let (wire,frames)=Wire::capturing_for_tests();
            let mut c=Controller::new(crate::i18n::Lang::new("en"));
            c.implemented=vec!["xbox-social-conversation".into()];
            let account=|name:&str|json!({"settings":{"firstRunCompleted":true},"auth":{"stored":true,"username":name}});
            c.apply_snapshot(&ui,&account("original"));
            c.social_open=true;c.social.identity=Some("original".into());c.social.initialized=true;
            c.social.tab="chats".into();c.social.selected=Some("42".into());c.social.poll_after=Some(Instant::now());
            c.advance_social_for_window(&ui,&wire,false);
            assert!(frames.try_recv().is_err());
            if switched { c.apply_snapshot(&ui,&account("replacement")); }
            c.advance_social_for_window(&ui,&wire,true);
            c.advance_social_for_window(&ui,&wire,true);
            if !switched {
                let request:Value=serde_json::from_slice(&frames.try_recv().unwrap()[4..]).unwrap();
                assert_eq!(request["method"],"xbox-social-conversation");
                assert_eq!(request["args"],json!(["42"]));
            }
            assert!(frames.try_recv().is_err());
        }
    }
    #[test]
    fn normal_message_toast_uses_current_owned_poll_even_when_minimized() {
        use slint::platform::software_renderer::{MinimalSoftwareWindow,RepaintBufferType};
        struct TestPlatform(std::rc::Rc<MinimalSoftwareWindow>);
        impl slint::platform::Platform for TestPlatform {
            fn create_window_adapter(&self)->Result<std::rc::Rc<dyn slint::platform::WindowAdapter>,slint::PlatformError> { Ok(self.0.clone()) }
        }
        slint::platform::set_platform(Box::new(TestPlatform(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer)))).unwrap();
        let ui=App::new().unwrap();
        let (wire,frames)=Wire::capturing_for_tests();
        let mut c=Controller::new(crate::i18n::Lang::new("en"));
        c.implemented=vec!["xbox-social-inbox".into(),"xbox-social-friends".into()];
        let poll=|c:&mut Controller| {
            c.notifications.next=Some(Instant::now());
            c.advance_notifications(&ui,&wire,false,false);
        };
        poll(&mut c);
        assert!(frames.try_recv().is_err(),"No hidden polling for a signed-out process");
        c.apply_snapshot(&ui,&json!({"settings":{"firstRunCompleted":true},"auth":{"stored":true,"username":"fixture"}}));
        c.notifications.sync(&c.snapshot);
        let next=|c:&mut Controller| {
            poll(c);
            let frame=frames.try_recv().unwrap();
            let request:Value=serde_json::from_slice(&frame[4..]).unwrap();
            assert_eq!(request["method"],"xbox-social-inbox");
            assert_eq!(request["args"],json!([]));
            request["id"].as_str().unwrap().to_owned()
        };
        let rows=|id|json!([{"type":"OneToOne","unread":true,"participants":["42"],"gamertag":"Fixture friend",
            "lastMessage":{"id":id,"sender":"42","mine":false,"hidden":false,"text":"Private fixture preview",
                "timestamp":(chrono::Utc::now()+chrono::TimeDelta::seconds(1)).to_rfc3339()}}]);
        let delivered=std::cell::Cell::new(0);
        let sink=|title:&str,body:&str| {
            assert_eq!(title,"New Xbox message");assert_eq!(body,"From Fixture friend");
            delivered.set(delivered.get()+1);
        };
        let reply=|c:&mut Controller,id:&str,inbox:&Value| {
            wire.complete_request(id);
            c.pending.remove(id);
            c.pending_labels.remove(id);
            c.notification_response_with(&ui,&wire,id,"notification-inbox",true,inbox,&sink);
        };
        let first=next(&mut c);
        c.notification_response_with(&ui,&wire,"wrong-reply","notification-inbox",true,&rows("ignored"),&sink);
        assert!(c.notifications.inbox.is_none());
        reply(&mut c,&first,&rows("baseline"));
        assert_eq!(delivered.get(),0);
        assert!(c.notifications.items(&c.snapshot).is_empty(),"Messages never populate the bell");
        assert_eq!(ui.get_unread_count(),0);assert_eq!(c.notifications.unread_message_peers(), ["42"]);
        assert!(c.notifications.next.unwrap()>Instant::now()+Duration::from_secs(50));
        let second=next(&mut c);reply(&mut c,&second,&rows("new"));
        let repeat=next(&mut c);reply(&mut c,&repeat,&rows("new"));
        assert_eq!(delivered.get(),1);
        assert_eq!(ui.get_unread_conversations(), 1, "A second incoming message in the same chat is not a second conversation");
        assert!(frames.try_recv().is_err(),"A hidden inbox poll must not add friends reads or any wire writes");
    }

    #[test]
    fn game_notice_poll_uses_freshness_and_backs_off_without_affecting_desktop() {
        assert_eq!(inbox_delay(true, 0), crate::core_social::INBOX_FRESHNESS);
        assert_eq!(inbox_delay(true, 1), Duration::from_secs(12));
        assert_eq!(inbox_delay(true, 2), Duration::from_secs(24));
        assert_eq!(inbox_delay(true, u8::MAX), Duration::from_secs(60));
        assert_eq!(inbox_delay(false, 0), Duration::from_secs(60));
    }

    #[test]
    fn startup_check_is_requestable_during_component_discovery_and_passive_recovery_rows() {
        let window = slint::platform::software_renderer::MinimalSoftwareWindow::new(
            slint::platform::software_renderer::RepaintBufferType::NewBuffer,
        );
        struct TestPlatform(std::rc::Rc<slint::platform::software_renderer::MinimalSoftwareWindow>);
        impl slint::platform::Platform for TestPlatform {
            fn create_window_adapter(
                &self,
            ) -> Result<std::rc::Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError>
            {
                Ok(self.0.clone())
            }
        }
        slint::platform::set_platform(Box::new(TestPlatform(window))).unwrap();
        let ui = App::new().unwrap();
        let (wire, requests) = Wire::capturing_for_tests();
        let mut ctrl = Controller::new(crate::i18n::Lang::new("en"));
        ctrl.implemented = vec!["check-game-updates".into()];
        let now = chrono::Utc::now().to_rfc3339();
        let data = json!({"settings":{"firstRunCompleted":true},"auth":{"stored":true,"username":"fixture-store"},
            "credentialStore":{"provider":"portable"},"connectivity":{"state":"online"},
            "componentUpdates":{"running":true,"applying":false},
            "downloads":[{"status":"paused","recovered":true,"canResumeRecovered":true,"gameId":"fuzion","kind":"install"}],
            "games":[{"id":"fuzion","path":"/inert","title":"Fixture","storeId":"9NJDD0JGPP2Q","installedVersion":"1.0.0.0","installState":"ready"}],
            "gameUpdates":{"other":{"checkedAt":now}}});
        ctrl.apply_snapshot(&ui, &data);
        ctrl.notifications.sync(&ctrl.snapshot);
        ctrl.notifications.next_updates = Some(Instant::now());
        ctrl.advance_notifications(&ui, &wire, true, true);
        let raw = requests.try_recv().expect("a passive recovery row must not suppress the startup check");
        let captured: Value = serde_json::from_slice(&raw[4..]).unwrap();
        assert_eq!(captured["method"], "check-game-updates");
        assert_eq!(captured["args"], json!([{"background":true}]));
        let id = captured["id"].as_str().unwrap().to_owned();
        wire.complete_request(&id);
        ctrl.response(&ui, &wire, &id, true, &json!({"cancelled":false}), None);
        // Read-only plan discovery is published as a snapshot value too.
        assert!(ctrl.game_updates_requestable(), "a finished discovery never leaves a stale reservation");
        for method in ["install-plan", "start-install"] {
            ctrl.pending.insert("user".into(),method.into());
            assert!(!ctrl.game_updates_requestable());
            ctrl.pending.remove("user");
        }
        assert!(!ctrl.pending.values().any(|method| method == "check-game-updates"));
    }
    #[test]
    fn component_apply_and_active_transfer_still_block_the_startup_check() {
        assert!(crate::core_game_updates::requestable(false, false, false, false, false, false, false, false, false, false, false, false, false, false).is_ok());
        assert!(crate::core_game_updates::requestable(false, false, false, false, false, false, false, false, false, false, false, true, false, false).is_err());
        assert!(crate::core_game_updates::requestable(false, false, false, false, true, false, false, false, false, false, false, false, false, false).is_err());
    }
    #[test]
    fn startup_updates_native_scheduler_dispatches_once_and_silently_reschedules_for_play() {
        let window = slint::platform::software_renderer::MinimalSoftwareWindow::new(
            slint::platform::software_renderer::RepaintBufferType::NewBuffer,
        );
        struct TestPlatform(std::rc::Rc<slint::platform::software_renderer::MinimalSoftwareWindow>);
        impl slint::platform::Platform for TestPlatform {
            fn create_window_adapter(
                &self,
            ) -> Result<std::rc::Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError>
            {
                Ok(self.0.clone())
            }
        }
        slint::platform::set_platform(Box::new(TestPlatform(window))).unwrap();
        let ui = App::new().unwrap();
        let (wire, requests) = Wire::capturing_for_tests();
        let mut ctrl = Controller::new(crate::i18n::Lang::new("en"));
        ctrl.implemented = vec!["check-game-updates".into()];
        let mut data = json!({"settings":{"firstRunCompleted":true},"auth":{"stored":true,"username":"fixture-store","player":"fixture-player"},
           "credentialStore":{"provider":"portable"},"connectivity":{"state":"offline"},"games":[{"id":"game","path":"/inert","title":"Fixture","storeId":"9NJDD0JGPP2Q","installedVersion":"1.0.0.0","installState":"ready"}]});
        ctrl.apply_snapshot(&ui, &data);
        ctrl.notifications.sync(&ctrl.snapshot);
        ctrl.notifications.next_updates = Some(Instant::now());
        ctrl.advance_notifications(&ui, &wire, true, true);
        assert!(
            requests.try_recv().is_err(),
            "offline summary never sends a check"
        );
        data["connectivity"]["state"] = "online".into();
        ctrl.apply_snapshot(&ui, &data);
        ctrl.notifications.next_updates = Some(Instant::now());
        ctrl.advance_notifications(&ui, &wire, true, true);
        ctrl.advance_notifications(&ui, &wire, true, true);
        let raw = requests
            .try_recv()
            .expect("startup update check must reach Core");
        let captured: Value = serde_json::from_slice(&raw[4..]).unwrap();
        assert_eq!(captured["method"], "check-game-updates");
        assert_eq!(captured["args"], json!([{"background":true}]));
        assert!(
            requests.try_recv().is_err(),
            "only one request while the first is active"
        );
        let id = captured["id"].as_str().unwrap().to_owned();
        wire.complete_request(&id);
        ctrl.response(
            &ui,
            &wire,
            &id,
            true,
            &json!({"cancelled":true,"preempted":true}),
            None,
        );
        assert!(ctrl.toast.is_none());
        assert!(
            ctrl.notifications.next_updates.unwrap()
                <= Instant::now() + std::time::Duration::from_secs(10)
        );
        ctrl.pending.insert("play".into(), "launch-game".into());
        ctrl.notifications.next_updates = Some(Instant::now());
        ctrl.advance_notifications(&ui, &wire, true, true);
        assert!(
            requests.try_recv().is_err(),
            "pending Play wins even before the next Core snapshot"
        );
    }
}
