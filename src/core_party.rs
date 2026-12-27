//! Main-window admission and sanitized projection for the owned Party worker.
use crate::{
    core_diagnostics::Journal,
    core_party_service::{invalid, Member, PartyId},
    core_party_session::{Entry, FailureDiagnostic, Scope, Session, Update},
    core_social,
};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    io,
    path::Path,
    time::{Duration, Instant},
};

pub(crate) const START: &str = "xbox-party-start";
pub(crate) const LEAVE: &str = "xbox-party-leave";
pub(crate) const MIC: &str = "xbox-party-microphone";
pub(crate) const AUDIO: &str = "xbox-party-output";
pub(crate) const MUTE: &str = "xbox-party-mute-member";
pub(crate) const CONNECT: &str = "xbox-party-connect-existing";
pub(crate) const LEAVE_EXISTING: &str = "xbox-party-leave-existing";
pub(crate) const ACCEPT: &str = "xbox-party-accept";
pub(crate) const INVITE: &str = "xbox-party-invite";
pub(crate) const METHODS: &[&str] = &[
    START,
    LEAVE,
    MIC,
    AUDIO,
    MUTE,
    CONNECT,
    LEAVE_EXISTING,
    ACCEPT,
    INVITE,
];

#[derive(Default)]
pub(crate) struct Party {
    journal: Journal,
    worker: Option<Session>,
    scope: Option<Scope>,
    retry: Option<PartyId>,
    generation: u64,
    phase: &'static str,
    error: Option<&'static str>,
    own: Option<String>,
    owner: Option<String>,
    members: Vec<Member>,
    muted: HashSet<String>,
    activity: Option<(Instant, bool, Vec<String>)>,
    local_voice_only: bool,
    roster_current: bool,
    retired_offer: Option<String>,
    mic: bool,
    initial_mic: bool,
    output: bool,
    audio_control_pending: bool,
    invitation_pending: bool,
    invitation_result: Option<bool>,
}
impl Party {
    pub(crate) fn new(journal: Journal) -> Self {
        Self { journal, ..Self::default() }
    }

    pub(crate) fn busy(&self) -> bool {
        self.worker.is_some()
    }
    pub(crate) fn leave_for_quit(&self) {
        if let Some(s) = &self.worker {
            s.leave();
        }
    }
    pub(crate) fn abandon(&mut self, auth: &Value) {
        self.poll(auth);
        self.leave_for_quit();
        let end = Instant::now() + Duration::from_secs(3);
        while self.busy() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
            self.poll(auth);
        }
        if let Some(worker) = &self.worker {
            worker.revoke();
        }
    }
    fn clear_media(&mut self) {
        self.roster_current = false;
        self.activity = None;
        self.initial_mic = false;
        self.mic = false;
        self.output = true;
        self.audio_control_pending = false;
        self.invitation_pending = false;
        self.invitation_result = None;
        self.own = None;
        self.owner = None;
        self.members.clear();
        self.muted.clear();
    }
    fn microphone_lost(&mut self) {
        if let Some((_, own, _)) = &mut self.activity { *own = false; }
        self.initial_mic = false;
        self.mic = false;
        self.error = Some("The Party microphone disconnected. Check the input device and turn the microphone on again.");
    }
    pub(crate) fn poll(&mut self, auth: &Value) {
        if self.scope.is_some() && self.scope != Scope::observed(auth) {
            if let Some(s) = &self.worker {
                s.revoke();
            }
            self.scope = None;
            self.retry = None;
            self.phase = "idle";
            self.error = None;
            self.local_voice_only = false;
            self.retired_offer = None;
            self.clear_media();
        }
        // Observe completion before draining, so a last offer update cannot
        // land between the empty poll and dropping its receiver.
        let finished = self.worker.as_ref().is_some_and(Session::is_finished);
        while let Some(update) = self.worker.as_ref().and_then(Session::poll) {
            if self.scope.is_none() {
                continue;
            }
            match update {
                Update::RetireOffer(key) => self.retired_offer = Some(key),
                Update::RosterPending => self.roster_current = false,
                Update::LocalVoiceOnly if matches!(self.phase, "connecting" | "leaving") => {
                    self.local_voice_only = true;
                }
                Update::Connected {
                    roster_current,
                    own,
                    owner,
                    members,
                } if self.phase == "connecting" => {
                    self.phase = "connected";
                    self.roster_current = roster_current;
                    self.own = Some(own);
                    self.owner = owner;
                    self.members = members;
                }
                Update::Members { owner, members } if self.phase == "connected" => {
                    self.roster_current = true;
                    self.activity = None;
                    self.owner = owner;
                    self.muted
                        .retain(|id| members.iter().any(|m| &m.xuid == id));
                    self.members = members;
                }
                Update::Speaking { at, own, peers } if self.phase == "connected" => {
                    self.activity = Some((at, own, peers));
                }
                Update::Microphone { on, ok } if self.phase == "connected" => {
                    if let Some((_, own, _)) = &mut self.activity { *own = false; }
                    self.mic = on;
                    self.audio_control_pending = false;
                    self.error = (!ok).then_some("Could not enable the Party microphone.");
                }
                Update::MicrophoneLost if self.phase == "connected" => self.microphone_lost(),
                Update::Output { on, ok } if self.phase == "connected" => {
                    self.audio_control_pending = false;
                    if ok {
                        self.output = on;
                        if let Some((_, _, peers)) = &mut self.activity { peers.clear(); }
                    } else {
                        self.error =
                            Some("Could not change Party audio on this device. Reconnect to try again.");
                    }
                }
                Update::PeerMuted { xuid, muted, ok } if self.phase == "connected" => {
                    self.audio_control_pending = false;
                    if ok {
                        if muted {
                            if let Some((_, _, peers)) = &mut self.activity { peers.retain(|p| p != &xuid); }
                            self.muted.insert(xuid);
                        } else {
                            self.muted.remove(&xuid);
                        }
                    } else {
                        self.error = Some("The selected Xbox player is no longer in this Party.");
                    }
                }
                Update::Invitation { confirmed }
                    if self.phase == "connected" && self.invitation_pending =>
                {
                    self.invitation_pending = false;
                    self.invitation_result = Some(confirmed);
                }
                Update::Leaving => {
                    self.phase = "leaving";
                    self.clear_media();
                }
                _ => (),
            }
        }
        if finished {
            let end = self.worker.take().unwrap().finish();
            self.local_voice_only = false;
            self.clear_media();
            if self.scope.is_some() {
                match end.diagnostic {
                    Some(FailureDiagnostic::Allocation(category)) => self.journal.party_allocation_failure(category),
                    Some(FailureDiagnostic::RelayAnswer(category)) => self.journal.party_relay_answer_rejection(category),
                    Some(FailureDiagnostic::Setup(category)) => self.journal.party_voice_setup_failure(category),
                    None => (),
                }
                self.phase = if end.error.is_some() { "error" } else { "idle" };
                self.error = end.error;
                self.retry = end.retained;
            }
        }
    }
    pub(crate) fn view(&self) -> Value {
        let activity = self.activity.as_ref().filter(|(at, _, _)| self.phase == "connected" && at.elapsed() < Duration::from_millis(400));
        let mark = |mut row: Value, active: bool| {
            if active { row["speaking"] = true.into(); }
            row
        };
        let role = |xuid: &str| (self.owner.as_deref() == Some(xuid)).then_some("owner");
        let own = self
            .own
            .as_deref()
            .filter(|own| {
                self.phase == "connected" && self.members.iter().any(|row| row.xuid == *own)
            })
            .map(|own| mark(json!({"role":role(own)}), self.mic && activity.is_some_and(|(_, local, _)| *local)));
        let peers: Vec<_> = self
            .members
            .iter()
            .filter(|m| self.own.as_deref() != Some(&m.xuid))
            .map(|m| mark(json!({"xuid":m.xuid,"role":role(&m.xuid),"muted":self.muted.contains(&m.xuid)}),
                 self.output && !self.muted.contains(&m.xuid) && activity.is_some_and(|(_, _, ids)| ids.contains(&m.xuid))))
            .collect();
        json!({"phase":if self.phase.is_empty(){"idle"}else{self.phase}, "error":self.error,"session":self.generation.to_string(),
            "retryLeave":self.retry.is_some(),"localVoiceOnly":self.local_voice_only,"mic":self.mic,"output":self.output,"controlPending":self.audio_control_pending,"peers":peers,"selfMember":own,
            "membershipConfirmed": self.roster_current && own.is_some(), "retiredOffer":self.retired_offer,
            "invitePending":self.invitation_pending,"inviteResult":self.invitation_result})
    }
    pub(crate) fn request(
        &mut self,
        profile: &Path,
        auth: &Value,
        method: &str,
        args: Option<&[Value]>,
        can_start: bool,
    ) -> io::Result<()> {
        let bad = || invalid("Invalid main-window Xbox Party request");
        let args = args.ok_or_else(bad)?;
        // Store and player are compared independently, even for the same Xbox identity.
        let scope = Scope::from_roles(args.get(..2).ok_or_else(bad)?).ok_or_else(bad)?;
        if Scope::observed(auth).as_ref() != Some(&scope) {
            return Err(invalid("The Xbox account changed. Reopen Party."));
        }
        if matches!(method, START | CONNECT | LEAVE_EXISTING | ACCEPT) {
            if !can_start || self.busy() || self.retry.is_some() {
                return Err(invalid(
                    "Finish the active operation before changing Xbox Party.",
                ));
            }
            let (worker, phase) = match (method, &args[2..]) {
                (START, []) => (
                    Session::start(profile, scope.clone(), Entry::Create, self.journal.clone())?,
                    "connecting",
                ),
                (method @ (CONNECT | LEAVE_EXISTING), [Value::String(key)])
                    if crate::core_party_service::valid_selection(key) =>
                {
                    if method == CONNECT {
                        (
                            Session::start(profile, scope.clone(), Entry::Existing(key.clone()), self.journal.clone())?,
                            "connecting",
                        )
                    } else {
                        (
                            Session::leave_existing(profile, scope.clone(), key.clone())?,
                            "leaving",
                        )
                    }
                }
                (ACCEPT, [Value::String(key)])
                    if crate::core_party_service::valid_selection(key) =>
                {
                    (
                        Session::start(profile, scope.clone(), Entry::Invitation(key.clone()), self.journal.clone())?,
                        "connecting",
                    )
                }
                _ => return Err(bad()),
            };
            self.generation += 1;
            self.worker = Some(worker);
            self.retired_offer = None;
            self.scope = Some(scope);
            self.phase = phase;
            self.error = None;
            self.local_voice_only = false;
            self.clear_media();
            self.initial_mic = matches!(method, START | CONNECT | ACCEPT);
            return Ok(());
        }
        let session = self.generation.to_string();
        if self.scope.as_ref() != Some(&scope)
            || args.get(2).and_then(Value::as_str) != Some(session.as_str())
        {
            return Err(invalid("This Xbox Party is no longer current."));
        }
        match (method, &args[3..]) {
            (LEAVE, [Value::String(intent)]) if intent == "current" && self.phase == "connected" && self.local_voice_only => {
                self.worker.as_ref().ok_or_else(bad)?.leave_current();
                self.local_voice_only = false;
                self.phase = "leaving";
                self.clear_media();
            }
            (LEAVE, []) if matches!(self.phase, "connecting" | "connected") => {
                // A queued setup cancellation stays local even if Connected arrived first.
                self.worker.as_ref().ok_or_else(bad)?.leave();
                self.phase = "leaving";
                self.clear_media();
            }
            (LEAVE, []) if !self.busy() && self.retry.is_some() => {
                let retry = self.retry.as_ref().unwrap().clone();
                self.worker = Some(Session::retry_leave(profile, scope, retry)?);
                self.retry = None;
                self.phase = "leaving";
            }
            (MIC, [Value::Bool(true), Value::String(intent)])
                if intent == "initial" && self.initial_mic && self.phase == "connected"
                    && !self.audio_control_pending && !self.mic =>
            {
                self.initial_mic = false;
                self.worker.as_ref().ok_or_else(bad)?.microphone(profile, true, true)?;
                self.audio_control_pending = true;
            }
            (MIC, [Value::Bool(on)])
                if self.phase == "connected" && !self.audio_control_pending && *on != self.mic =>
            {
                self.initial_mic = false;
                self.worker.as_ref().ok_or_else(bad)?.microphone(profile, *on, false)?;
                self.audio_control_pending = true;
            }
            (AUDIO, [Value::Bool(on)])
                if self.phase == "connected"
                    && !self.audio_control_pending
                    && *on != self.output =>
            {
                self.worker.as_ref().ok_or_else(bad)?.output(*on)?;
                self.audio_control_pending = true;
            }
            (MUTE, [Value::String(peer), Value::Bool(muted)])
                if self.phase == "connected"
                    && !self.audio_control_pending
                    && core_social::xuid(peer)
                    && self.own.as_ref() != Some(peer)
                    && self.members.iter().any(|m| &m.xuid == peer) =>
            {
                self.worker
                    .as_ref()
                    .ok_or_else(bad)?
                    .mute_peer(peer, *muted)?;
                self.audio_control_pending = true;
            }
            (INVITE, [Value::String(peer)])
                if self.phase == "connected"
                    && !self.invitation_pending
                    && core_social::xuid(peer)
                    && self.own.as_ref().is_some_and(|own| own != peer)
                    && self.members.iter().all(|member| &member.xuid != peer) =>
            {
                self.worker.as_ref().ok_or_else(bad)?.invite(peer)?;
                self.invitation_result = None;
                self.invitation_pending = true;
            }
            _ => return Err(bad()),
        }
        self.error = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn party_local_microphone_loss_does_not_change_relay_or_complete_a_control() {
        let mut party = Party {
            phase: "connected",
            generation: 4,
            mic: true,
            audio_control_pending: true,
            ..Default::default()
        };
        party.microphone_lost();
        let view = party.view();
        assert_eq!(view["phase"], "connected");
        assert_eq!(view["session"], "4");
        assert_eq!(view["mic"], false);
        assert_eq!(view["controlPending"], true);
        assert!(view["error"]
            .as_str()
            .unwrap()
            .contains("turn the microphone on again"));
    }

    #[test]
    fn party_main_admission_refuses_foreign_scope_missing_session_and_early_audio() {
        let auth = json!({"running":false,"stored":true,"username":"fixture-store","player":"fixture-player"});
        let profile = Path::new("/not-used-by-admission");
        let args = [json!("fixture-store"), json!("fixture-player")];
        let mut party = Party::default();
        assert!(party.request(profile, &auth, START, None, true).is_err());
        assert!(party
            .request(profile, &auth, START, Some(&args), false)
            .is_err());
        assert!(party
            .request(
                profile,
                &auth,
                START,
                Some(&[json!("other-store"), args[1].clone()]),
                true
            )
            .is_err());
        party.scope = Scope::observed(&auth);
        party.generation = 8;
        party.phase = "connecting";
        assert!(party
            .request(
                profile,
                &auth,
                MIC,
                Some(&[args[0].clone(), args[1].clone(), json!("8"), json!(true)]),
                true
            )
            .is_err());
        assert!(party
            .request(
                profile,
                &auth,
                LEAVE,
                Some(&[args[0].clone(), args[1].clone(), json!("7")]),
                true
            )
            .is_err());
        assert!(!party.busy());
        party.own = Some("42".into());
        party.members = vec![
            Member {
                xuid: "42".into(),
                role: None,
            },
            Member {
                xuid: "43".into(),
                role: None,
            },
        ];
        assert_eq!(
            party.view()["peers"],
            json!([{"xuid":"43","role":null,"muted":false}])
        );
        assert!(party.view()["selfMember"].is_null());
        party.phase = "connected";
        party.owner = Some("42".into());
        assert_eq!(party.view()["selfMember"], json!({"role":"owner"}));
        party.owner = Some("43".into());
        assert_eq!(party.view()["selfMember"], json!({"role":null}));
        assert_eq!(
            party.view()["peers"],
            json!([{"xuid":"43","role":"owner","muted":false}])
        );
        assert!(!party.view().to_string().contains("fixture-store"));
        party.mic = true;
        party.output = true;
        party.activity = Some((Instant::now(), true, vec!["43".into()]));
        assert_eq!(party.view()["selfMember"]["speaking"], true);
        assert_eq!(party.view()["peers"][0]["speaking"], true);
        party.muted.insert("43".into());
        assert!(party.view()["peers"][0]["speaking"].is_null());
        party.activity.as_mut().unwrap().0 -= Duration::from_secs(1);
        assert!(party.view()["selfMember"]["speaking"].is_null());
        party.poll(&json!({"running":false,"stored":true,"username":"other-store","player":"fixture-player"}));
        assert_eq!(party.view()["peers"], json!([]));
        assert_eq!(party.view()["phase"], "idle");
    }

    #[test]
    fn party_local_voice_stop_is_scoped_and_retires_before_reentry() {
        check_local_voice_stop(false);
        check_local_voice_stop(true);
    }
    fn check_local_voice_stop(explicit: bool) {
        let auth = json!({"running":false,"stored":true,"username":"fixture-store","player":"fixture-player"});
        let scope = Scope::observed(&auth).unwrap();
        let mut party = Party {
            worker: Some(Session::fixture_local_voice(scope.clone(), explicit).unwrap()),
            scope: Some(scope), phase: "connecting", generation: 8, ..Party::default()
        };
        let profile = Path::new("/not-used-by-local-voice-fixture");
        let current = json!(["fixture-store","fixture-player","8","current"]);
        let cancel = json!(["fixture-store","fixture-player","8"]);
        assert!(party.request(profile, &auth, LEAVE, current.as_array().map(Vec::as_slice), true).is_err());
        let deadline = Instant::now() + Duration::from_secs(2);
        while party.view()["phase"] != "connected" && Instant::now() < deadline {
            party.poll(&auth);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(party.view()["phase"], "connected");
        assert_eq!(party.view()["mic"], false);
        assert_eq!(party.view()["localVoiceOnly"], true);
        assert_eq!(party.view()["membershipConfirmed"], true);
        assert_eq!(party.view()["retiredOffer"], "a".repeat(64));
        party.roster_current = false;
        assert_eq!(party.view()["membershipConfirmed"], false);
        party.roster_current = true;
        for arguments in [json!(["other-store","fixture-player","8"]), json!(["fixture-store","fixture-player","7"])] {
            assert!(party.request(profile, &auth, LEAVE, arguments.as_array().map(Vec::as_slice), true).is_err());
            assert_eq!(party.view()["phase"], "connected");
        }
        let args = if explicit { current } else { cancel };
        party.request(profile, &auth, LEAVE, args.as_array().map(Vec::as_slice), true).unwrap();
        assert_eq!(party.view()["phase"], "leaving");
        assert_eq!(party.view()["localVoiceOnly"], !explicit);
        assert_eq!(party.view()["membershipConfirmed"], false);
        assert!(party.request(profile, &auth, LEAVE, args.as_array().map(Vec::as_slice), true).is_err());
        let start = json!(["fixture-store","fixture-player"]);
        assert!(party.request(profile, &auth, START, start.as_array().map(Vec::as_slice), true).is_err());
        let deadline = Instant::now() + Duration::from_secs(2);
        while party.busy() && Instant::now() < deadline {
            party.poll(&auth);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(party.view()["phase"], "idle");
        assert_eq!(party.view()["localVoiceOnly"], false);
        assert_eq!(party.view()["retryLeave"], false);
        assert_eq!(party.view()["retiredOffer"], "a".repeat(64));
        party.poll(&Value::Null);
        assert!(party.view()["retiredOffer"].is_null());
    }

    #[test]
    fn party_terminal_diagnostic_reaps_once_and_disregards_prior_stop_or_account_replacement() {
        let auth = json!({"running":false,"stored":true,"username":"fixture-store","player":"fixture-player"});
        let replaced = json!({"running":false,"stored":true,"username":"replacement-store","player":"fixture-player"});
        for (setup, suffix) in [(false, " party-relay-answer: json"),
            (true, " party-voice-setup: offer-pending coordinator neither")] {
        for (current_auth, stop, expected) in [(&auth, "none", true), (&auth, "quit", false),
            (&auth, "user", false), (&replaced, "none", false)] {
            let journal = Journal::default();
            let scope = Scope::observed(&auth).unwrap();
            let worker = Session::fixture_terminal_diagnostic(scope.clone(), setup).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !worker.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(worker.is_finished());
            let mut party = Party { journal: journal.clone(), scope: Some(scope), phase: "connecting", generation: 8,
                worker: Some(worker), ..Party::default() };
            match stop {
                "quit" => party.leave_for_quit(),
                "user" => party.request(Path::new("/not-used-by-relay-fixture"), &auth, LEAVE,
                    Some(&[json!("fixture-store"), json!("fixture-player"), json!("8")]), true).unwrap(),
                _ => (),
            }
            party.poll(current_auth);
            party.poll(current_auth);
            assert!(!party.busy());
            let report = journal.read();
            let body = report["content"].as_str().unwrap();
            assert_eq!(body.lines().filter(|row| row.ends_with(suffix)).count(), usize::from(expected));
            assert!(!body.contains("fixture-store") && !body.contains("fixture-player"));
            assert_eq!(party.view()["retryLeave"], false);
        }
        }
    }
}
