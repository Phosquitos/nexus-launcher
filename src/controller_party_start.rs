//! Explicit Start Party review and a short, account-bound invitation queue.
//! Selection and consent live only in memory and authorize no media or
//! account changes beyond the already validated Start/Invite commands.
use super::{App, Controller, Value, Wire};
use crate::domain::json::Fields;
use crate::{core_party, core_social};
use slint::ComponentHandle;

pub(crate) const MAX_RECIPIENTS: usize = 8;

#[derive(Default)]
pub(super) struct PartyInputs {
    pending: Option<std::thread::JoinHandle<std::io::Result<Vec<(String, String)>>>>,
    session: String,
    choices: Vec<(String, Option<String>)>,
    serial: u64,
}

impl Controller {
    pub(super) fn open_party_inputs(&mut self, ui: &App, session: &str) {
        if self.party_voice().and_then(|v| v.text("session")) != Some(session)
            || self.party_inputs.pending.is_some() { return; }
        self.party_inputs.session = session.to_owned();
        self.party_inputs.choices.clear();
        self.party_inputs.pending = std::thread::Builder::new().name("party-inputs".into())
            .spawn(crate::core_party_media::list_inputs).ok();
        if self.party_inputs.pending.is_none() {
            self.toast(ui,"error",&self.lang.t("social.party_inputs_failed"));
            return;
        }
        self.picker = Some(super::PickerState { kind:"party-input".into(),
            title:self.lang.t("social.party_inputs_loading"), options:vec![] });
        self.paint(ui);
    }

    pub(super) fn advance_party_inputs(&mut self, ui: &App) {
        let open = self.picker.as_ref().is_some_and(|p| p.kind == "party-input");
        if open && (!self.social_open || self.social.tab != "party" || self.party_voice().and_then(|v| v.text("session")) != Some(self.party_inputs.session.as_str())) {
            self.picker = None;
            self.paint(ui);
        }
        if !self.party_inputs.pending.as_ref().is_some_and(|p| p.is_finished()) { return; }
        let result = self.party_inputs.pending.take().unwrap().join().ok().and_then(Result::ok);
        if !self.picker.as_ref().is_some_and(|p| p.kind == "party-input") { return; }
        let saved = self.local_ui_profile.as_deref().and_then(|p| crate::core_party_media::selected_input(p).ok());
        if result.is_none() || saved.is_none() { self.toast(ui,"error",&self.lang.t("social.party_inputs_failed")); }
        self.populate_party_inputs(result.unwrap_or_default(), saved);
        self.paint(ui);
    }

    fn populate_party_inputs(&mut self, rows: Vec<(String, String)>, saved: Option<Option<String>>) {
        self.party_inputs.serial += 1;
        let prefix = format!("input:{}:",self.party_inputs.serial);
        let default = format!("{prefix}0");
        self.party_inputs.choices = vec![(default.clone(), None)];
        let mut options = vec![(default, self.lang.t("social.party_input_default"), saved == Some(None))];
        for (i,(id,label)) in rows.iter().enumerate() {
            let key = format!("{prefix}{}",i+1);
            let title = if rows.iter().filter(|(_,name)| name == label).count() > 1 {
                format!("{} ({})", label, rows[..=i].iter().filter(|(_,name)| name == label).count())
            } else { label.clone() };
            options.push((key.clone(),title,saved.as_ref().and_then(|v| v.as_ref()) == Some(id)));
            self.party_inputs.choices.push((key,Some(id.clone())));
        }
        if !options.iter().any(|row| row.2) {
            options.push((format!("{prefix}missing"),self.lang.t("social.party_input_missing"),true));
        }
        self.picker = Some(super::PickerState { kind:"party-input".into(), title:self.lang.t("social.party_input_title"), options });
    }

    pub(super) fn pick_party_input(&mut self, ui: &App, key: &str) {
        if !self.social_open || self.social.tab != "party" || self.party_voice().and_then(|v| v.text("session")) != Some(self.party_inputs.session.as_str()) { return; }
        let choices = std::mem::take(&mut self.party_inputs.choices);
        let Some((_, id)) = choices.iter().find(|(token,_)| token == key) else { return };
        if self.local_ui_profile.as_deref().is_some_and(|profile| crate::core_party_media::save_input(profile,id.as_deref()).is_ok()) {
            self.toast(ui,"success",&self.lang.t("social.party_input_next"));
        } else { self.toast(ui,"error",&self.lang.t("social.party_inputs_failed")); }
    }
}

pub(super) struct InitialMic {
    pub(super) request: Option<String>,
    roles: [Value; 2],
    session: String,
}

impl Controller {
    pub(super) fn initial_mic_intent(&self, args: &[Value]) -> Option<InitialMic> {
        let before = self.party_voice()?.text("session")?.parse::<u64>().ok()?;
        Some(InitialMic { request: None, roles: args.get(..2)?.to_owned().try_into().ok()?,
            session: before.checked_add(1)?.to_string() })
    }

    pub(super) fn initial_mic_reply(&mut self, id: &str, ok: bool) {
        if let Some(intent) = &mut self.initial_mic {
            if intent.request.as_deref() == Some(id) {
                if ok { intent.request = None; } else { self.initial_mic = None; }
            }
        }
    }

    // Only the UI that initiated this generation can confirm it. A snapshot
    // alone (startup, presence or reconnection) cannot authorize capture.
    pub(super) fn take_initial_mic(&mut self) -> Option<Vec<Value>> {
        let intent = self.initial_mic.take()?;
        let view = self.party_voice()?;
        if self.party_leave_pending() { return None; }
        if intent.request.is_some() || (view.text("phase") == Some("connecting")
            && view.text("session") == Some(intent.session.as_str())) {
            self.initial_mic = Some(intent);
            return None;
        }
        if view.flag("mic") != Some(false) { return None; }
        let (_, mut args) = self.party_action_args("mic-on", &intent.session)?;
        if args[..2] != intent.roles { return None; }
        args.push(Value::String("initial".into()));
        Some(args)
    }
}

#[derive(Default)]
pub(super) struct PartyStart {
    picker: Option<Picker>,
    batch: Option<Batch>,
}

#[derive(Clone)]
struct Picker {
    owner: String,
    query: String,
    selected: Vec<Choice>,
}

#[derive(Clone)]
struct Choice {
    xuid: String,
    name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Pending,
    Sending,
    Sent,
    Failed,
    NotSent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Starting,
    Inviting,
    Done,
}

struct Batch {
    owner: String,
    before: u64,
    targets: Vec<Target>,
    next: usize,
    start_request: Option<String>,
    start_error: Option<String>,
    invite_request: Option<String>,
    awaiting_result: bool,
    stage: Stage,
}

struct Target {
    xuid: String,
    name: String,
    outcome: Outcome,
}

pub(crate) struct PartyPickerView {
    pub query: String,
    pub selected: Vec<String>,
    pub can_invite: bool,
    pub at_limit: bool,
}

impl PartyStart {
    fn active(&self) -> bool {
        self.batch
            .as_ref()
            .is_some_and(|batch| batch.stage != Stage::Done)
    }

    fn reset(&mut self) {
        self.picker = None;
        self.batch = None;
    }
}

fn cancel_party_start(batch: &mut Batch) {
    for target in &mut batch.targets[batch.next..] {
        target.outcome = match target.outcome {
            Outcome::Sending | Outcome::Failed => Outcome::Failed,
            _ => Outcome::NotSent,
        };
    }
    batch.next = batch.targets.len();
    batch.stage = Stage::Done;
    batch.awaiting_result = false;
    batch.invite_request = None;
}

impl Controller {
    fn party_start_owner(&self) -> Option<String> {
        Self::home_history_owner(&self.snapshot)
    }

    fn party_start_friend(&self, xuid: &str) -> Option<String> {
        if !core_social::xuid(xuid) || self.relationship_blocks_message(xuid) {
            return None;
        }
        let name = self
            .social
            .friends
            .as_ref()?
            .items("")
            .iter()
            .find(|row| row.text("xuid") == Some(xuid))?
            .text("gamertag")?;
        let name: String = name
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        (!name.trim().is_empty()).then(|| name.trim().to_owned())
    }

    /// Drop selections that no longer belong to this account, surface, or
    /// current friend roster. Never creates or sends a command.
    pub(crate) fn sync_party_start(&mut self) {
        if !self.social_open {
            self.party_start.reset();
            return;
        }
        let owner = self.party_start_owner();
        if self.party_start.picker.as_ref().is_some_and(|picker| {
            Some(picker.owner.as_str()) != owner.as_deref() || self.social.choosing_chat
        }) {
            self.party_start.picker = None;
        }
        if self
            .party_start
            .batch
            .as_ref()
            .is_some_and(|batch| Some(batch.owner.as_str()) != owner.as_deref())
        {
            self.party_start.batch = None;
        }
        let Some(friends) = self.social.friends.as_ref() else {
            return;
        };
        let allowed: std::collections::HashSet<String> = friends
            .items("")
            .iter()
            .filter_map(|row| row.text("xuid"))
            .filter(|xuid| core_social::xuid(xuid) && !self.relationship_blocks_message(xuid))
            .map(str::to_owned)
            .collect();
        if let Some(picker) = self.party_start.picker.as_mut() {
            picker.selected.retain(|choice| allowed.contains(&choice.xuid));
        }
    }

    pub(crate) fn reset_party_start(&mut self) {
        self.party_inputs.session.clear();
        self.party_inputs.choices.clear();
        self.initial_mic = None;
        self.party_start.reset();
    }

    pub(crate) fn party_start_batch_active(&self) -> bool {
        self.party_start.active()
    }

    pub(crate) fn party_start_picker_open(&self) -> bool {
        self.party_start.picker.is_some()
    }

    pub(crate) fn party_start_limit(&self) -> usize {
        MAX_RECIPIENTS
    }

    fn party_start_transport(&self) -> Option<(Vec<Value>, u64, String)> {
        if self.party_start.active()
            || !self.social_open
            || self.social.choosing_chat
        {
            return None;
        }
        let view = self.party_voice()?;
        let session = view.text("session")?;
        let before = session.parse::<u64>().ok()?;
        let (method, args) = self.party_action_args("start", session)?;
        if method != core_party::START {
            return None;
        }
        Some((args, before, self.party_start_owner()?))
    }

    fn party_start_can_open(&self) -> bool {
        self.party_start.picker.is_none() && self.party_start_transport().is_some()
    }

    pub(crate) fn open_party_start(&mut self, ui: &App, wire: &Wire) {
        if !ui.window().is_visible()
            || self.dialog.is_some()
            || self.picker.is_some()
            || self.menu.is_some()
            || self.notifications_open
            || self.content.open
        {
            return;
        }
        self.sync_party_start();
        if !self.party_start_can_open() {
            return;
        }
        if self.social.friends.is_none()
            && self.implemented("xbox-social-friends")
            && !self
                .pending
                .values()
                .any(|method| method == "xbox-social-friends")
        {
            self.social.loading = true;
            let _ = self.send(
                ui,
                wire,
                "xbox-social-friends",
                Vec::new(),
                "social-friends",
            );
        }
        let Some(owner) = self.party_start_owner() else {
            return;
        };
        self.party_start.batch = None;
        self.party_start.picker = Some(Picker {
            owner,
            query: String::new(),
            selected: Vec::new(),
        });
        self.paint(ui);
    }

    pub(crate) fn close_party_start(&mut self, ui: &App) {
        if self.party_start.picker.take().is_some() {
            self.paint(ui);
        }
    }

    pub(crate) fn party_start_query(&mut self, ui: &App, value: &str) {
        let Some(picker) = self.party_start.picker.as_mut() else {
            return;
        };
        picker.query = value
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        self.paint(ui);
    }

    pub(crate) fn toggle_party_start_recipient(&mut self, ui: &App, xuid: &str) {
        if !ui.window().is_visible()
            || self.dialog.is_some()
            || self.picker.is_some()
            || self.menu.is_some()
            || self.notifications_open
            || self.content.open
            || self.party_start_transport().is_none()
        {
            return;
        }
        let Some(name) = self.party_start_friend(xuid) else {
            return;
        };
        let Some(picker) = self.party_start.picker.as_mut() else {
            return;
        };
        if let Some(index) = picker
            .selected
            .iter()
            .position(|choice| choice.xuid == xuid)
        {
            picker.selected.remove(index);
        } else if picker.selected.len() < MAX_RECIPIENTS {
            picker.selected.push(Choice {
                xuid: xuid.into(),
                name,
            });
        }
        self.paint(ui);
    }

    fn submit_party_start(
        &mut self,
        ui: &App,
        wire: &Wire,
        targets: Vec<Target>,
    ) {
        if targets.len() > MAX_RECIPIENTS {
            return;
        }
        let Some((args, before, owner)) = self.party_start_transport() else {
            return;
        };
        match self.send_party_action(ui, wire, core_party::START, args, core_party::START) {
            Ok(request) => {
                self.party_recipient_action(core_party::START, request.clone());
                self.party_start.picker = None;
                self.party_start.batch = Some(Batch {
                    owner,
                    before,
                    targets,
                    next: 0,
                    start_request: Some(request),
                    start_error: None,
                    invite_request: None,
                    awaiting_result: false,
                    stage: Stage::Starting,
                });
            }
            Err(error) => {
                let message = self.lang.text(&error);
                self.toast(ui, "error", &message);
            }
        }
        self.paint(ui);
    }

    pub(crate) fn skip_party_start(&mut self, ui: &App, wire: &Wire) {
        if !ui.window().is_visible()
            || self.party_start.picker.is_none()
            || self.party_start.batch.is_some()
        {
            return;
        }
        self.sync_party_start();
        self.submit_party_start(ui, wire, Vec::new());
    }

    pub(crate) fn invite_party_start(&mut self, ui: &App, wire: &Wire) {
        if !ui.window().is_visible()
            || self.party_start.picker.is_none()
            || self.party_start.batch.is_some()
        {
            return;
        }
        self.sync_party_start();
        let Some(picker) = self.party_start.picker.as_ref() else {
            return;
        };
        if picker.selected.is_empty() || picker.selected.len() > MAX_RECIPIENTS {
            return;
        }
        let targets = picker
            .selected
            .iter()
            .map(|choice| Target {
                xuid: choice.xuid.clone(),
                name: choice.name.clone(),
                outcome: Outcome::Pending,
            })
            .collect();
        self.submit_party_start(ui, wire, targets);
    }

    pub(crate) fn party_start_reply(&mut self, id: &str, ok: bool, superseded: bool) {
        let start_error = self.lang.t("social.party_start_failed");
        let owner = self.party_start_owner();
        if !self.social_open
            || self
                .party_start
                .batch
                .as_ref()
                .is_some_and(|batch| Some(batch.owner.as_str()) != owner.as_deref())
        {
            self.party_start.batch = None;
            return;
        }
        let Some(batch) = self.party_start.batch.as_mut() else {
            return;
        };
        if batch.start_request.as_deref() == Some(id) {
            batch.start_request = None;
            if !ok || superseded {
                batch.stage = Stage::Done;
                batch.start_error = Some(start_error);
                for target in &mut batch.targets {
                    if matches!(target.outcome, Outcome::Pending | Outcome::Sending) {
                        target.outcome = Outcome::NotSent;
                    }
                }
            }
            return;
        }
        if batch.invite_request.as_deref() != Some(id) {
            return;
        }
        batch.invite_request = None;
        if superseded {
            cancel_party_start(batch);
            return;
        }
        if ok {
            batch.awaiting_result = true;
        } else {
            if let Some(target) = batch.targets.get_mut(batch.next) {
                target.outcome = Outcome::Failed;
                batch.next += 1;
            }
            batch.awaiting_result = false;
        }
    }

    pub(crate) fn advance_party_start(&mut self, ui: &App, wire: &Wire) {
        self.sync_party_start();
        let Some(mut batch) = self.party_start.batch.take() else {
            return;
        };
        if self.party_start_owner().as_deref() != Some(batch.owner.as_str()) {
            self.party_start.batch = None;
            return;
        }
        if batch.stage == Stage::Done {
            self.party_start.batch = Some(batch);
            return;
        }
        let voice = self.party_voice().cloned();
        let phase = voice
            .as_ref()
            .and_then(|view| view.text("phase"))
            .unwrap_or("idle");
        let session = voice
            .as_ref()
            .and_then(|view| view.text("session"))
            .and_then(|value| value.parse::<u64>().ok());
        let connected_here = phase == "connected" && session == Some(batch.before + 1);
        let mut changed = false;

        if batch.stage == Stage::Starting {
            if batch.start_request.is_some() {
                self.party_start.batch = Some(batch);
                return;
            }
            if connected_here {
                batch.stage = Stage::Inviting;
                changed = true;
            } else if phase == "connecting" {
                self.party_start.batch = Some(batch);
                return;
            } else if matches!(phase, "idle" | "error" | "leaving") {
                batch.stage = Stage::Done;
                // Unknown creation is not a rejected creation. Keep the
                // unsent counts and let the voice view explain uncertainty.
                let uncertain = voice.as_ref().and_then(|v| v.text("error"))
                    == Some(crate::core_party_session::CREATE_UNKNOWN);
                if !uncertain && batch.start_error.is_none() {
                    batch.start_error = Some(self.lang.t("social.party_start_failed"));
                }
                for target in &mut batch.targets {
                    if matches!(target.outcome, Outcome::Pending | Outcome::Sending) {
                        target.outcome = Outcome::NotSent;
                    }
                }
                self.party_start.batch = Some(batch);
                self.paint(ui);
                return;
            } else {
                self.party_start.batch = Some(batch);
                return;
            }
        }

        if batch.stage == Stage::Inviting {
            if !connected_here {
                cancel_party_start(&mut batch);
                self.party_start.batch = Some(batch);
                self.paint(ui);
                return;
            }
            if batch.invite_request.is_some() {
                self.party_start.batch = Some(batch);
                if changed {
                    self.paint(ui);
                }
                return;
            }
            if batch.awaiting_result {
                let pending = voice.as_ref().is_some_and(|view| view.bool_or("invitePending", false));
                let result = voice.as_ref().and_then(|view| view.flag("inviteResult"));
                if pending || result.is_none() {
                    self.party_start.batch = Some(batch);
                    if changed {
                        self.paint(ui);
                    }
                    return;
                }
                if let Some(target) = batch.targets.get_mut(batch.next) {
                    target.outcome = if result == Some(true) {
                        Outcome::Sent
                    } else {
                        Outcome::Failed
                    };
                    batch.next += 1;
                }
                batch.awaiting_result = false;
                changed = true;
            }
            while batch.invite_request.is_none() && !batch.awaiting_result {
                if batch.next >= batch.targets.len() {
                    batch.stage = Stage::Done;
                    changed = true;
                    break;
                }
                let target = &batch.targets[batch.next];
                let xuid = target.xuid.clone();
                if !self.party_invite_peer_current(&xuid) {
                    batch.targets[batch.next].outcome = Outcome::NotSent;
                    batch.next += 1;
                    changed = true;
                    continue;
                }
                let waiting = self.party_command_pending()
                    || voice.as_ref().is_some_and(|view| {
                        view.bool_or("invitePending", false)
                            || view.bool_or("controlPending", false)
                    });
                if waiting {
                    break;
                }
                let Some(args) = self.party_batch_invite_args(&xuid) else {
                    batch.targets[batch.next].outcome = Outcome::NotSent;
                    batch.next += 1;
                    cancel_party_start(&mut batch);
                    changed = true;
                    break;
                };
                match self.send(ui, wire, core_party::INVITE, args, core_party::INVITE) {
                    Ok(request) => {
                        batch.invite_request = Some(request);
                        batch.targets[batch.next].outcome = Outcome::Sending;
                        changed = true;
                        break;
                    }
                    Err(_) => {
                        batch.targets[batch.next].outcome = Outcome::NotSent;
                        batch.next += 1;
                        cancel_party_start(&mut batch);
                        changed = true;
                        break;
                    }
                }
            }
        }

        self.party_start.batch = Some(batch);
        if changed {
            self.paint(ui);
        }
    }

    pub(crate) fn party_start_picker_view(&self) -> Option<PartyPickerView> {
        let picker = self.party_start.picker.as_ref()?;
        Some(PartyPickerView {
            query: picker.query.clone(),
            selected: picker
                .selected
                .iter()
                .map(|choice| choice.xuid.clone())
                .collect(),
            can_invite: !picker.selected.is_empty() && self.party_start_transport().is_some(),
            at_limit: picker.selected.len() >= MAX_RECIPIENTS,
        })
    }

    fn party_invite_peer_current(&self, peer: &str) -> bool {
        core_social::xuid(peer)
            && !self.relationship_blocks_message(peer)
            && self.social.friends.as_ref().is_some_and(|rows| {
                rows.items("")
                    .iter()
                    .any(|row| row.text("xuid") == Some(peer))
            })
            && self.party_voice().is_some_and(|view| {
                view.text("phase") == Some("connected")
                    && !view.bool_or("retryLeave", false)
                    && !view
                        .items("peers")
                        .iter()
                        .any(|member| member.text("xuid") == Some(peer))
            })
    }

    pub(crate) fn party_start_status(&self) -> Option<String> {
        let batch = self.party_start.batch.as_ref()?;
        match batch.stage {
            Stage::Starting => Some(self.lang.t("social.party_start_progress")),
            Stage::Inviting => batch.targets.get(batch.next).map(|target| {
                self.lang.t_values(
                    "social.party_inviting",
                    &[
                        ("name", target.name.as_str()),
                        ("done", &(batch.next + 1).to_string()),
                        ("total", &batch.targets.len().to_string()),
                    ],
                )
            }),
            Stage::Done => batch.start_error.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_batch() -> Batch {
        Batch {
            owner: "store-player".into(),
            before: 3,
            targets: vec![
                Target {
                    xuid: "73".into(),
                    name: "Ada".into(),
                    outcome: Outcome::Sent,
                },
                Target {
                    xuid: "84".into(),
                    name: "Ben".into(),
                    outcome: Outcome::Sending,
                },
                Target {
                    xuid: "95".into(),
                    name: "Cara".into(),
                    outcome: Outcome::Pending,
                },
            ],
            next: 1,
            start_request: None,
            start_error: None,
            invite_request: None,
            awaiting_result: false,
            stage: Stage::Inviting,
        }
    }

    #[test]
    fn party_start_summary_hides_counts_but_keeps_start_errors() {
        let mut controller = Controller::new(crate::i18n::Lang::new("en"));
        let mut batch = pending_batch();
        batch.stage = Stage::Done;
        batch.targets[1].outcome = Outcome::Failed;
        batch.targets[2].outcome = Outcome::NotSent;
        controller.party_start.batch = Some(batch);
        assert!(controller.party_start_status().is_none());
        let batch = controller.party_start.batch.as_mut().unwrap();
        batch.targets.truncate(1);
        assert!(controller.party_start_status().is_none());
        controller.party_start.batch.as_mut().unwrap().start_error = Some("Start failed".into());
        assert_eq!(controller.party_start_status().as_deref(), Some("Start failed"));
    }

    #[test]
    fn party_start_cancellation_keeps_confirmed_and_marks_in_flight_unconfirmed() {
        let mut batch = pending_batch();
        cancel_party_start(&mut batch);
        assert_eq!(batch.stage, Stage::Done);
        assert_eq!(batch.targets[0].outcome, Outcome::Sent);
        assert_eq!(batch.targets[1].outcome, Outcome::Failed);
        assert_eq!(batch.targets[2].outcome, Outcome::NotSent);
    }

    #[test]
    fn party_input_picker_marks_exact_choice_or_missing_without_activating() {
        let mut c = Controller::new(crate::i18n::Lang::new("en"));
        let rows = vec![("a".into(), "USB".into()), ("b".into(), "USB".into())];
        c.populate_party_inputs(rows.clone(), Some(Some("b".into())));
        let options = &c.picker.as_ref().unwrap().options;
        assert_eq!(options.len(), 3);
        assert_eq!(options[2].1, "USB (2)");
        assert!(!options[0].2 && !options[1].2 && options[2].2);
        let old = options[2].0.clone();
        c.populate_party_inputs(rows, Some(Some("gone".into())));
        assert!(c.picker.as_ref().unwrap().options[3].2);
        assert!(!c.party_inputs.choices.iter().any(|(token,_)| token == &old));
        assert!(c.pending.is_empty() && c.initial_mic.is_none());
    }

    #[test]
    fn party_initial_mic_needs_one_matching_local_confirmation() {
        use crate::domain::json::Json;
        use serde_json::json;
        let mut c = Controller::new(crate::i18n::Lang::new("en"));
        c.implemented = core_party::METHODS.iter().copied()
            .chain([core_social::PARTY_ACTIVE, core_social::PARTY_INVITES]).map(str::to_owned).collect();
        c.has_snapshot = true;
        let state = |phase: &str, session: &str, user: &str| Json::from_value(&json!({
            "auth":{"stored":true,"username":user,"player":"player"},
            "partyVoice":{"phase":phase,"session":session,"mic":false,"output":true,"peers":[]}
        }));
        let roles = [json!("store"), json!("player")];
        for case in ["passive", "cancel", "failure", "wrong-user", "stale", "disconnect", "confirmed"] {
            c.pending.clear();
            c.snapshot = state("idle", "3", "store");
            if case != "passive" {
                let mut intent = c.initial_mic_intent(&roles).unwrap();
                intent.request = Some("join".to_owned());
                c.initial_mic = Some(intent);
            }
            c.snapshot = state("connecting", "4", "store");
            assert!(c.take_initial_mic().is_none());
            c.initial_mic_reply("join", case != "failure");
            assert!(c.take_initial_mic().is_none());
            if case == "cancel" { c.pending.insert("exit".into(), core_party::LEAVE.into()); }
            if case == "disconnect" { c.reset_party_start(); }
            c.snapshot = state("connected", if case == "stale" {"5"} else {"4"}, if case == "wrong-user" {"other"} else {"store"});
            let expected = (case == "confirmed").then(|| vec![json!("store"), json!("player"), json!("4"), json!(true), json!("initial")]);
            assert_eq!(c.take_initial_mic(), expected, "{case}");
            c.pending.clear();
            c.snapshot = state("connected", "4", "store");
            assert!(c.take_initial_mic().is_none());
        }
    }

    #[test]
    fn social_batch_owns_manual_invite_eligibility_but_not_its_own_sends() {
        use crate::domain::json::Json;
        use serde_json::json;
        let mut controller = Controller::new(crate::i18n::Lang::new("en"));
        controller.implemented = crate::core_party::METHODS
            .iter()
            .copied()
            .chain([
                crate::core_social::PARTY_ACTIVE,
                crate::core_social::PARTY_INVITES,
            ])
            .map(str::to_owned)
            .collect();
        controller.has_snapshot = true;
        controller.snapshot = Json::from_value(&json!({
            "auth":{"stored":true,"username":"store","player":"player"},
            "partyVoice":{"phase":"connected","session":"4","mic":false,"output":true,"peers":[]}
        }));
        controller.party_start.batch = Some(pending_batch());
        assert!(controller.party_invite_args("73").is_none());
        assert_eq!(
            controller.party_batch_invite_args("73"),
            Some(vec![
                json!("store"),
                json!("player"),
                json!("4"),
                json!("73")
            ])
        );
        controller.party_start.batch.as_mut().unwrap().stage = Stage::Done;
        assert!(controller.party_invite_args("73").is_some());
    }
}
