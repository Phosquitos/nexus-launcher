//! Owns one explicit Xbox Party allocation and one credential-free media process.
//! The worker has no renderer endpoint; its caller must keep the exact account
//! roles reserved until the remote operation settles.
use crate::{
    core_logout::Roles,
    core_party_media::{
        answer_event_failure, Answer, AnswerEventFailure, Event as MediaEvent, Media, Relay,
        RelayAnswerRejection,
    },
    core_party_privacy::{Change, Privacy, Probe},
    core_party_service::{invalid, AllocationFailure, Document, Member, PartyId, Service},
    core_party_signal::{self as signal, Notice},
    core_social,
};
use serde_json::Value;
use std::{
    io,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tungstenite::stream::MaybeTlsStream;

type Socket = signal::PartySocket<MaybeTlsStream<signal::OwnedIo>>;
const TICK: Duration = Duration::from_millis(15);
pub(crate) const CREATE_UNKNOWN: &str = "Xbox did not confirm whether a Party was created. Refresh the Party overview before trying again.";
const JOIN_UNKNOWN: &str =
    "Xbox did not confirm connecting to the selected Party. Refresh before trying again.";
const ACCEPT_UNKNOWN: &str =
    "Xbox did not confirm accepting this Party invitation. Refresh before trying again.";
const INVITE_ANSWER_EXHAUSTED: &str =
    "Xbox did not provide a voice answer in time. Voice did not connect on this device.";
const PARTY_STATUS_UNAVAILABLE: &str = "Xbox Party status is unavailable.";
const RELAY_UNAVAILABLE: &str = "Xbox did not provide a Party relay connection.";
const ROSTER_UNCONFIRMED: &str = "Xbox did not verify local Party membership.";
const STALE_INVITE: &str =
    "This Party invitation expired, changed, or cannot be accepted while already in a Party.";
const STALE_EXISTING: &str = "That Xbox Party is no longer available. Refresh the Party overview.";
pub(crate) const CURRENT_LEAVE_UNKNOWN: &str = "Voice stopped. Leaving this Party could not be confirmed. Check your Party membership.";
const LEAVE_UNKNOWN: &str =
    "Xbox did not confirm leaving this Party. Retry Leave to release the same session.";
const OWNER_CHANGED: &str =
    "The Xbox account changed. Audio stopped; no leave was sent through the new account.";
const CONNECTION_LOST: &str = "The Xbox Party voice connection stopped.";
fn voice_failure(error: io::Error) -> &'static str {
    if crate::core_party_media::output_unavailable(&error) {
        crate::core_party_media::OUTPUT_UNAVAILABLE
    } else {
        CONNECTION_LOST
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Scope {
    store: Option<String>,
    player: Option<String>,
}
impl Scope {
    pub(crate) fn observed(auth: &Value) -> Option<Self> {
        let roles = Roles::observed(auth)?;
        roles.active().then(|| Self {
            store: roles.store().map(str::to_owned),
            player: roles.player().map(str::to_owned),
        })
    }
    pub(crate) fn from_roles(args: &[Value]) -> Option<Self> {
        let roles = Roles::request(args)?;
        Some(Self {
            store: roles.store().map(str::to_owned),
            player: roles.player().map(str::to_owned),
        })
    }
    fn xbox(&self) -> &str {
        self.player
            .as_deref()
            .or(self.store.as_deref())
            .expect("validated Party scope")
    }
}

#[derive(Default, Clone)]
struct Control {
    admission: crate::core_party_media::Admission,
    stop: Arc<AtomicBool>,
    explicit_leave: Arc<AtomicBool>,
    revoked: Arc<AtomicBool>,
}
impl Control {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.revoked()
    }
    fn revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }
    fn leave(&self) {
        self.admission.revoke();
        self.stop.store(true, Ordering::Release);
    }
    fn revoke(&self) {
        self.admission.revoke();
        self.revoked.store(true, Ordering::Release);
        self.leave();
    }
    fn check(&self, deadline: Instant) -> io::Result<()> {
        if self.stopping() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Xbox Party connection cancelled",
            ));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Xbox Party did not connect in time",
            ));
        }
        Ok(())
    }
}

pub(crate) enum Update {
    LocalVoiceOnly,
    RetireOffer(String),
    RosterPending,
    Connected {
        roster_current: bool,
        own: String,
        owner: Option<String>,
        members: Vec<Member>,
    },
    Members {
        owner: Option<String>,
        members: Vec<Member>,
    },
    Microphone {
        on: bool,
        ok: bool,
    },
    MicrophoneLost,
    Speaking { at: Instant, own: bool, peers: Vec<String> },
    Output {
        on: bool,
        ok: bool,
    },
    PeerMuted {
        xuid: String,
        muted: bool,
        ok: bool,
    },
    Invitation {
        confirmed: bool,
    },
    Leaving,
}

enum Command {
    Microphone { on: bool, initial: bool, input: Option<String> },
    Output(bool),
    MutePeer { xuid: String, muted: bool },
    Invite(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FailureDiagnostic {
    Allocation(AllocationFailure),
    RelayAnswer(RelayAnswerRejection),
    Setup(SetupDiagnostic),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SetupStage {
    #[default]
    OfferPending,
    OfferObserved,
    AnswerWait,
    AnswerParsed,
    AnswerSent,
    AnswerApplied,
    ActivationSent,
    Active,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SetupCause {
    #[default]
    Coordinator,
    Deadline,
    HelperWrite,
    HelperEvent,
    AnswerEvent(AnswerEventFailure),
    SignalBind,
    SignalPoll,
    RelayDisconnected,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SetupDiagnostic {
    stage: SetupStage,
    cause: SetupCause,
    transport: bool,
    relay: bool,
}

impl SetupDiagnostic {
    pub(crate) fn codes(self) -> (&'static str, &'static str, &'static str) {
        let stage = match self.stage {
            SetupStage::OfferPending => "offer-pending",
            SetupStage::OfferObserved => "offer-observed",
            SetupStage::AnswerWait => "answer-wait",
            SetupStage::AnswerParsed => "answer-parsed",
            SetupStage::AnswerSent => "answer-sent",
            SetupStage::AnswerApplied => "answer-applied",
            SetupStage::ActivationSent => "activation-sent",
            SetupStage::Active => "active-observed",
        };
        let cause = match self.cause {
            SetupCause::Coordinator => "coordinator",
            SetupCause::Deadline => "deadline",
            SetupCause::HelperWrite => "helper-write",
            SetupCause::HelperEvent => "helper-event",
            SetupCause::AnswerEvent(failure) => failure.code(),
            SetupCause::SignalBind => "signal-bind",
            SetupCause::SignalPoll => "signal-poll",
            SetupCause::RelayDisconnected => "relay-disconnect",
        };
        let confirmed = match (self.transport, self.relay) {
            (false, false) => "neither",
            (true, false) => "transport-only",
            (false, true) => "relay-only",
            (true, true) => "both",
        };
        (stage, cause, confirmed)
    }

    fn fail(&mut self, cause: SetupCause) -> &'static str {
        self.cause = cause;
        CONNECTION_LOST
    }

    fn check(&mut self, result: io::Result<()>) -> SetupResult<()> {
        result.map_err(|error| {
            self.fail(if error.kind() == io::ErrorKind::TimedOut {
                SetupCause::Deadline
            } else {
                SetupCause::Coordinator
            })
        })
    }

    fn finish<T>(
        self,
        result: SetupResult<T>,
        diagnostic: &mut Option<FailureDiagnostic>,
    ) -> SetupResult<T> {
        if matches!(&result, Err(error) if *error == CONNECTION_LOST) && diagnostic.is_none() {
            *diagnostic = Some(FailureDiagnostic::Setup(self));
        }
        result
    }
}

pub(crate) struct End {
    pub(crate) error: Option<&'static str>,
    /// Bound to the exact captured roles. May only be used for an explicit retry.
    pub(crate) retained: Option<PartyId>,
    /// Kept with the result, not a queued Update that can race worker completion.
    pub(crate) diagnostic: Option<FailureDiagnostic>,
}

pub(crate) struct Session {
    pub(crate) scope: Scope,
    control: Control,
    updates: mpsc::Receiver<Update>,
    commands: mpsc::SyncSender<Command>,
    worker: Option<JoinHandle<End>>,
}
pub(crate) enum Entry {
    Create,
    Existing(String),
    Invitation(String),
}
enum Target {
    Create,
    Existing(PartyId),
    Invitation(core_social::PartyInvite),
}
impl Session {
    pub(crate) fn start(profile: &Path, scope: Scope, entry: Entry, journal: crate::core_diagnostics::Journal) -> io::Result<Self> {
        if !crate::core_party_media::built() {
            return Err(invalid("Native Party audio is not available in this build"));
        }
        let profile = profile.to_owned();
        let worker_scope = scope.clone();
        Self::launch(scope, move |control, updates, commands| {
            let Ok(service) = Service::new(&profile, worker_scope.xbox()) else {
                return End {
                    error: Some("The pinned Xbox Party SDK is unavailable."),
                    retained: None,
                    diagnostic: None,
                };
            };
            let mut owned = None;
            let mut diagnostic = None;
            let mut setup = SetupDiagnostic::default();
            let connected = connect(
                &profile,
                worker_scope.xbox(),
                &service,
                &control,
                &mut owned,
                &mut diagnostic,
                &mut setup,
                &updates,
                entry,
                journal,
            );
            let mut current = None;
            let result = setup
                .finish(connected, &mut diagnostic)
                .and_then(|mut live| {
                    let exit = run_live(&mut live, &service, &control, &updates, commands)
                        .map_err(voice_failure)?;
                    if owned.is_none() && matches!(exit, LiveExit::Requested) {
                        current = Some((live.document.id.clone(), live.socket.identity.xuid.clone()));
                    }
                    Ok(exit)
                }); // drop media and close the socket BEFORE any leave request
            if owned.is_none() && control.explicit_leave.load(Ordering::Acquire) {
                return leave_current(current, &control,
                    |key| service.existing_with_player(key, || control.revoked()),
                    |id| service.leave(id, || control.revoked()));
            }
            let failure = match result {
                Ok(LiveExit::Requested) => None,
                Ok(LiveExit::Ended) => {
                    owned = None;
                    None
                }
                Ok(LiveExit::Kicked) => {
                    owned = None;
                    Some("Xbox removed you from the Party.")
                }
                Err(error @ (CREATE_UNKNOWN | JOIN_UNKNOWN | ACCEPT_UNKNOWN)) => Some(error),
                Err(_) if control.stopping() => None,
                Err(error) => Some(error),
            };
            if owned.is_some() && !control.revoked() {
                let _ = updates.send(Update::Leaving);
            }
            End {
                diagnostic,
                ..retire(owned, &control, failure, |id| {
                    service.leave(id, || control.revoked())
                })
            }
        })
    }
    pub(crate) fn leave_existing(profile: &Path, scope: Scope, key: String) -> io::Result<Self> {
        let profile = profile.to_owned();
        let worker_scope = scope.clone();
        Self::launch(scope, move |control, updates, _| {
            let service = Service::new(&profile, worker_scope.xbox());
            let selected = service
                .as_ref()
                .ok()
                .and_then(|service| service.existing(&key, || control.stopping()).ok());
            if control.stopping() {
                return End {
                    error: None,
                    retained: None,
                    diagnostic: None,
                };
            }
            let (Some(selected), Ok(service)) = (selected, service) else {
                return End {
                    error: Some(STALE_EXISTING),
                    retained: None,
                    diagnostic: None,
                };
            };
            let _ = updates.send(Update::Leaving);
            retire(Some(selected), &control, None, |id| {
                service.leave(id, || control.revoked())
            })
        })
    }
    pub(crate) fn retry_leave(profile: &Path, scope: Scope, id: PartyId) -> io::Result<Self> {
        let profile = profile.to_owned();
        let worker_scope = scope.clone();
        Self::launch(scope, move |control, updates, _| {
            let _ = updates.send(Update::Leaving);
            retire(Some(id), &control, None, |id| {
                Service::new(&profile, worker_scope.xbox())?.leave(id, || control.revoked())
            })
        })
    }
    fn launch(
        scope: Scope,
        work: impl FnOnce(Control, mpsc::Sender<Update>, mpsc::Receiver<Command>) -> End
            + Send
            + 'static,
    ) -> io::Result<Self> {
        let control = Control::default();
        let shared = control.clone();
        let (update_tx, updates) = mpsc::channel();
        let (commands, command_rx) = mpsc::sync_channel(2);
        let worker = thread::Builder::new()
            .name("nexus-xbox-party".into())
            .spawn(move || work(shared, update_tx, command_rx))?;
        Ok(Self {
            scope,
            control,
            updates,
            commands,
            worker: Some(worker),
        })
    }
    pub(crate) fn leave(&self) {
        self.control.leave();
    }
    pub(crate) fn leave_current(&self) {
        // Only a scoped click on a connected session grants this intent.
        self.control.explicit_leave.store(true, Ordering::Release);
        self.control.leave();
    }
    pub(crate) fn revoke(&self) {
        self.control.revoke();
    }
    pub(crate) fn microphone(&self, profile: &Path, on: bool, initial: bool) -> io::Result<()> {
        let input = if on { crate::core_party_media::selected_input(profile)
            .map_err(|_| invalid("Could not enable the Party microphone."))? } else { None };
        self.command(Command::Microphone { on, initial, input })
    }
    pub(crate) fn output(&self, on: bool) -> io::Result<()> {
        self.command(Command::Output(on))
    }
    pub(crate) fn mute_peer(&self, xuid: &str, muted: bool) -> io::Result<()> {
        if !core_social::xuid(xuid) {
            return Err(invalid("Choose a current Party member"));
        }
        self.command(Command::MutePeer {
            xuid: xuid.into(),
            muted,
        })
    }
    pub(crate) fn invite(&self, peer: &str) -> io::Result<()> {
        if !core_social::xuid(peer) {
            return Err(invalid("Choose an Xbox friend"));
        }
        self.command(Command::Invite(peer.into()))
    }
    fn command(&self, command: Command) -> io::Result<()> {
        if self.control.stopping() {
            return Err(invalid("The Xbox Party is closing"));
        }
        self.commands
            .try_send(command)
            .map_err(|_| invalid("The Party audio control is busy"))
    }
    pub(crate) fn poll(&self) -> Option<Update> {
        self.updates.try_recv().ok()
    }
    pub(crate) fn is_finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
    }
    pub(crate) fn finish(mut self) -> End {
        assert!(
            self.is_finished(),
            "do not block Core on the network worker"
        );
        let mut end = self.worker.take().unwrap().join().unwrap_or(End {
            error: Some(CONNECTION_LOST),
            retained: None,
            diagnostic: None,
        });
        if self.control.stopping() {
            end.diagnostic = None;
        }
        end
    }

    #[cfg(test)]
    pub(crate) fn fixture_local_voice(scope: Scope, explicit: bool) -> io::Result<Self> {
        Self::launch(scope, move |control, updates, _| {
            let _ = updates.send(Update::LocalVoiceOnly);
            let _ = updates.send(Update::RetireOffer("a".repeat(64)));
            let _ = updates.send(Update::Connected {
                roster_current: true,
                own: "42".into(),
                owner: None,
                members: vec![Member { xuid: "42".into(), role: None }],
            });
            while !control.stopping() {
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(control.explicit_leave.load(Ordering::Acquire), explicit);
            if !explicit {
                return retire(None, &control, None, |_| panic!("cancel cannot leave"));
            }
            let id = PartyId::parse(&serde_json::json!("fixture")).unwrap();
            leave_current(Some((id.clone(), "42".into())), &control,
                |key| { assert_eq!(key, id.selection()); Ok((id.clone(), "42".into())) },
                |selected| { assert!(selected == &id); Ok(()) })
        })
    }

    #[cfg(test)]
    pub(crate) fn fixture_terminal_diagnostic(scope: Scope, setup: bool) -> io::Result<Self> {
        Self::launch(scope, move |_, _, _| End {
            error: Some(if setup {
                CONNECTION_LOST
            } else {
                "Xbox returned an invalid Party relay answer."
            }),
            retained: None,
            diagnostic: Some(if setup {
                FailureDiagnostic::Setup(SetupDiagnostic::default())
            } else {
                FailureDiagnostic::RelayAnswer(RelayAnswerRejection::Json)
            }),
        })
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.control.leave();
    }
}

// Never turn an unconfirmed setup into owned cleanup or a bare-ID retry.
fn leave_current(
    current: Option<(PartyId, String)>,
    control: &Control,
    verify: impl FnOnce(&str) -> io::Result<(PartyId, String)>,
    leave: impl FnOnce(&PartyId) -> io::Result<()>,
) -> End {
    let confirmed = current.is_some_and(|(id, player)| {
        !control.revoked() && control.explicit_leave.swap(false, Ordering::AcqRel)
            && verify(&id.selection()).is_ok_and(|(active, own)| active == id && own == player)
            && !control.revoked() && leave(&id).is_ok()
    });
    End { error: (!confirmed).then_some(CURRENT_LEAVE_UNKNOWN), retained: None, diagnostic: None }
}

fn retire(
    owned: Option<PartyId>,
    control: &Control,
    failure: Option<&'static str>,
    leave: impl FnOnce(&PartyId) -> io::Result<()>,
) -> End {
    if control.revoked() {
        return End {
            error: Some(OWNER_CHANGED),
            retained: None,
            diagnostic: None,
        };
    }
    let Some(id) = owned else {
        return End {
            error: failure,
            retained: None,
            diagnostic: None,
        };
    };
    let outcome = leave(&id);
    if control.revoked() {
        End {
            error: Some(OWNER_CHANGED),
            retained: None,
            diagnostic: None,
        }
    } else if outcome.is_ok() {
        End {
            error: failure,
            retained: None,
            diagnostic: None,
        }
    } else {
        End {
            error: Some(LEAVE_UNKNOWN),
            retained: Some(id),
            diagnostic: None,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum AllocationError {
    Stopped,
    Revoked,
    Unconfirmed(Option<AllocationFailure>),
}

fn contradicts_creator(doc: &Document, xuid: &str) -> bool {
    doc.owner.as_deref().is_some_and(|owner| owner != xuid)
        || doc.members.iter().any(|member| member.role.as_deref() == Some("owner") && member.xuid != xuid)
}

fn checked_setup_read(next: Document, target: &Target, xuid: &str) -> io::Result<Document> {
    if matches!(target, Target::Create) && contradicts_creator(&next, xuid) {
        return Err(invalid("Xbox returned a different Party owner"));
    }
    Ok(next)
}

// In-flight creates are not interrupted by a user's Leave. Capture the exact
// confirmed ID first so the caller can retire it even if media never connects.
fn allocate(
    owned: &mut Option<PartyId>,
    control: &Control,
    xuid: &str,
    target: &Target,
    request: impl FnOnce() -> io::Result<Document>,
) -> Result<Document, AllocationError> {
    use AllocationError::{Revoked, Stopped, Unconfirmed};
    if control.stopping() {
        return Err(Stopped);
    }
    let reply = request();
    if control.revoked() {
        return Err(Revoked);
    }
    let doc = reply.map_err(|error| {
        if error.kind() == io::ErrorKind::Interrupted && control.stopping() {
            Stopped
        } else {
            Unconfirmed(AllocationFailure::from_error(&error))
        }
    })?;
    if match target {
        Target::Existing(id) => doc.id != *id,
        Target::Create if doc.empty_setup_transport => contradicts_creator(&doc, xuid),
        Target::Create => doc.owner.as_deref().is_some_and(|owner| owner != xuid),
        Target::Invitation(_) => false,
    } {
        return Err(Unconfirmed(Some(AllocationFailure::TargetMismatch)));
    }
    if !doc.has_member(xuid) {
        return Err(Unconfirmed(Some(AllocationFailure::SelfUnconfirmed)));
    }
    if doc.empty_setup_transport {
        if !matches!(target, Target::Invitation(_) | Target::Create) {
            return Err(Unconfirmed(Some(AllocationFailure::ReplyTransportEmpty)));
        }
        // This response identifies the Party but does not confirm ownership
        // of account-wide membership. No later roster or relay event upgrades it.
    } else {
        *owned = Some(doc.id.clone());
    }
    if control.stopping() {
        return Err(Stopped);
    }
    Ok(doc)
}

struct Live {
    media: Media,
    socket: Socket,
    document: Document,
    pending_media: Vec<MediaEvent>,
    pending_roster: Option<u64>,
}

type SetupResult<T> = Result<T, &'static str>;

fn wait_for_relay_answer(
    doc: &mut Document,
    xuid: &str,
    control: &Control,
    deadline: Instant,
    cadence: Duration,
    mut read: impl FnMut(&PartyId, Duration) -> io::Result<Document>,
    report: impl FnOnce(RelayAnswerRejection),
) -> SetupResult<Answer> {
    let local_only = doc.empty_setup_transport;
    let target = doc.id.clone();
    let check = |ordinary| {
        control.check(deadline).map_err(|error| {
            if local_only && error.kind() == io::ErrorKind::TimedOut {
                INVITE_ANSWER_EXHAUSTED
            } else {
                ordinary
            }
        })
    };
    let read_error = if local_only {
        PARTY_STATUS_UNAVAILABLE
    } else {
        "Xbox did not return the newly created Party."
    };
    loop {
        check(RELAY_UNAVAILABLE)?;
        if let Some(answer) = doc.answer.take() {
            return Answer::from_relay(&answer).map_err(|category| {
                report(category);
                "Xbox returned an invalid Party relay answer."
            });
        }
        let retry = Instant::now() + cadence;
        while Instant::now() < retry {
            check(CONNECTION_LOST)?;
            thread::sleep(TICK);
        }
        if local_only {
            check(CONNECTION_LOST)?;
        }
        let next = read(&target, deadline.saturating_duration_since(Instant::now()));
        if local_only {
            check(CONNECTION_LOST)?;
        }
        let mut next = next.map_err(|_| read_error)?;
        if next.id != target {
            return Err(read_error);
        }
        if !next.has_member(xuid) {
            return Err(ROSTER_UNCONFIRMED);
        }
        if local_only {
            if next
                .change
                .zip(doc.change)
                .is_some_and(|(next, previous)| next < previous)
            {
                return Err(read_error);
            }
            // A missing changeNumber does not erase the last observed floor.
            next.change = next.change.or(doc.change);
        }
        *doc = next;
    }
}

fn connect(
    profile: &Path,
    owner: &str,
    service: &Service,
    control: &Control,
    owned: &mut Option<PartyId>,
    diagnostic: &mut Option<FailureDiagnostic>,
    setup: &mut SetupDiagnostic,
    updates: &mpsc::Sender<Update>,
    entry: Entry,
    journal: crate::core_diagnostics::Journal,
) -> SetupResult<Live> {
    let mut media = Media::spawn(journal, &control.admission).map_err(|_| "Native Party audio could not start.")?;
    media
        .start()
        .map_err(|_| "Native Party audio could not prepare an offer.")?;
    let deadline = Instant::now() + Duration::from_secs(8);
    let offer = loop {
        setup.check(control.check(deadline))?;
        match media
            .poll()
            .map_err(|_| setup.fail(SetupCause::HelperEvent))?
        {
            Some(MediaEvent::Offer(offer)) => break offer,
            Some(_) => return Err(CONNECTION_LOST),
            None => thread::sleep(TICK),
        }
    };
    setup.stage = SetupStage::OfferObserved;
    let mut socket = signal::open(profile, owner, control.stop.clone())
        .map_err(|_| "Could not connect to Xbox Party notifications.")?;
    let identity = &socket.identity;
    let target = match entry {
        Entry::Create => Target::Create,
        Entry::Existing(key) => Target::Existing(
            service
                .existing(&key, || control.stopping())
                .map_err(|_| STALE_EXISTING)?,
        ),
        Entry::Invitation(key) => Target::Invitation(
            service
                .invitation(&key, &identity.xuid, || control.stopping())
                .map_err(|_| STALE_INVITE)?,
        ),
    };
    let mut gone = false;
    let mut doc = allocate(owned, control, &identity.xuid, &target, || match &target {
        Target::Create => service.create(&offer, identity, || control.revoked()),
        Target::Existing(id) => service.join(id, &offer, identity, || control.revoked()),
        Target::Invitation(invite) => {
            let result = service.accept(invite, &offer, identity, || control.revoked())?;
            gone = result.is_none();
            if gone || result.as_ref().is_some_and(|doc| doc.has_member(&identity.xuid)) {
                // A successful membership PUT consumes the offer even when
                // the subsequent media connection fails. Never retire on ACK.
                let _ = updates.send(Update::RetireOffer(invite.selection.clone()));
            }
            result.ok_or_else(|| invalid(STALE_INVITE))
        }
    })
    .map_err(|error| match error {
        AllocationError::Stopped => CONNECTION_LOST,
        AllocationError::Revoked => OWNER_CHANGED,
        AllocationError::Unconfirmed(_) if gone => STALE_INVITE,
        AllocationError::Unconfirmed(category) => {
            *diagnostic = category.map(FailureDiagnostic::Allocation);
            match target {
                Target::Create => CREATE_UNKNOWN,
                Target::Existing(_) => JOIN_UNKNOWN,
                Target::Invitation(_) => ACCEPT_UNKNOWN,
            }
        }
    })?;
    setup.stage = SetupStage::AnswerWait;
    let local_only = doc.empty_setup_transport;
    if local_only {
        updates
            .send(Update::LocalVoiceOnly)
            .map_err(|_| setup.fail(SetupCause::Coordinator))?;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let answer = wait_for_relay_answer(
        &mut doc,
        &identity.xuid,
        control,
        deadline,
        Duration::from_millis(900),
        |id, limit| {
            if local_only {
                let next = service.get_pending_setup(id, limit, || control.stopping())?;
                checked_setup_read(next, &target, &identity.xuid)
            } else {
                service.get(id, limit, || control.stopping())
            }
        },
        |category| *diagnostic = Some(FailureDiagnostic::RelayAnswer(category)),
    )
    .map_err(|error| {
        // The only generic wait error is a failed cadence Control check.
        // Interrupted/revoked results will be suppressed on reap as before.
        if error == CONNECTION_LOST && !control.stopping() {
            setup.fail(SetupCause::Deadline);
        }
        error
    })?;
    apply_setup_answer(
        setup,
        || socket.bind_party(doc.id.as_str(), doc.change),
        || media.use_answer(answer),
    )?;
    let deadline = Instant::now() + Duration::from_secs(45);
    let (pending_media, pending_roster) = await_setup_activation(
        setup,
        &mut media,
        || control.check(deadline),
        Media::poll,
        Media::activate,
        || socket.poll(),
        || *owned = None,
    )?;
    Ok(Live {
        media,
        socket,
        document: doc,
        pending_media,
        pending_roster,
    })
}

fn apply_setup_answer(
    setup: &mut SetupDiagnostic,
    bind: impl FnOnce() -> io::Result<()>,
    send: impl FnOnce() -> io::Result<()>,
) -> SetupResult<()> {
    setup.stage = SetupStage::AnswerParsed;
    bind().map_err(|_| setup.fail(SetupCause::SignalBind))?;
    send().map_err(|_| setup.fail(SetupCause::HelperWrite))?;
    setup.stage = SetupStage::AnswerSent;
    Ok(())
}

fn await_setup_activation<M>(
    setup: &mut SetupDiagnostic,
    media: &mut M,
    mut check: impl FnMut() -> io::Result<()>,
    mut poll: impl FnMut(&mut M) -> io::Result<Option<MediaEvent>>,
    mut activate: impl FnMut(&mut M) -> io::Result<()>,
    mut notification: impl FnMut() -> io::Result<Option<Notice>>,
    kicked: impl FnOnce(),
) -> SetupResult<(Vec<MediaEvent>, Option<u64>)> {
    let mut activating = false;
    let mut peers = Vec::new();
    let mut pending_roster = None;
    loop {
        setup.check(check())?;
        while let Some(event) = poll(media).map_err(|error| {
            let detail = answer_event_failure(&error);
            let message = voice_failure(error);
            if message == CONNECTION_LOST {
                setup.fail(match (setup.stage, detail) {
                    (SetupStage::AnswerSent, Some(failure)) => SetupCause::AnswerEvent(failure),
                    _ => SetupCause::HelperEvent,
                });
            }
            message
        })? {
            setup.check(check())?;
            match event {
                MediaEvent::TransportReady => setup.transport = true,
                MediaEvent::Relay(Relay::Connected(on)) => setup.relay = on,
                MediaEvent::Relay(Relay::Disconnect) => {
                    setup.relay = false;
                    return Err(setup.fail(SetupCause::RelayDisconnected));
                }
                MediaEvent::Active if setup.transport && setup.relay && activating => {
                    setup.stage = SetupStage::Active;
                    return Ok((peers, pending_roster));
                }
                event @ (MediaEvent::Track(_) | MediaEvent::Removed(_) | MediaEvent::Relay(_))
                    if peers.len() < 48 =>
                {
                    peers.push(event)
                }
                MediaEvent::AnswerApplied => setup.stage = SetupStage::AnswerApplied,
                _ => return Err(setup.fail(SetupCause::Coordinator)),
            }
            if setup.transport && setup.relay && !activating {
                activate(media).map_err(|_| setup.fail(SetupCause::HelperWrite))?;
                setup.stage = SetupStage::ActivationSent;
                activating = true;
            }
        }
        match notification().map_err(|_| setup.fail(SetupCause::SignalPoll))? {
            Some(Notice::Kicked) => {
                kicked();
                return Err("Xbox removed you from the Party.");
            }
            Some(Notice::Changed(version)) => pending_roster = Some(version),
            None => (),
        }
    }
}

enum LiveExit {
    Requested,
    Ended,
    Kicked,
}
fn apply(media: &mut Media, changes: Vec<Change>, control: &Control) -> io::Result<()> {
    for change in changes {
        if control.stopping() {
            return Err(invalid(CONNECTION_LOST));
        }
        change.apply(media)?;
    }
    Ok(())
}

fn media_changes(event: MediaEvent, privacy: &mut Privacy) -> io::Result<Vec<Change>> {
    match event {
        MediaEvent::Track(track) => privacy.add_track(track),
        MediaEvent::Removed(track) => Ok(privacy.remove_track(&track)),
        MediaEvent::Relay(Relay::PeerAdded { xuid, mid }) => privacy.add_peer(xuid, mid),
        MediaEvent::Relay(Relay::PeerRemoved(xuid)) => Ok(privacy.remove_peer(&xuid)),
        MediaEvent::Relay(Relay::PrivacyChanged) => Ok(privacy.refresh()),
        MediaEvent::Relay(Relay::Disconnect | Relay::Connected(false)) => {
            Err(invalid(CONNECTION_LOST))
        }
        _ => Ok(Vec::new()),
    }
}

// One cancellable network worker for the active session. Media, account
// revocation and local mute do not wait for SDK requests on the audio loop.
enum ReadRequest {
    Policy(Probe),
    Roster,
    Invite(String),
}
enum ReadReply {
    Policy(Probe, bool),
    Roster(io::Result<Option<Document>>),
    Invite(bool),
}

fn run_live(
    live: &mut Live,
    service: &Service,
    control: &Control,
    updates: &mpsc::Sender<Update>,
    commands: mpsc::Receiver<Command>,
) -> io::Result<LiveExit> {
    let (jobs, rx) = mpsc::sync_channel(1);
    let (tx, replies) = mpsc::sync_channel(1);
    let id = live.document.id.clone();
    let player = live.socket.identity.xuid.clone();
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let (rx, tx) = (rx, tx);
            let cancelled = || control.stopping() || stop.load(Ordering::Acquire);
            while !cancelled() {
                let Ok(query) = rx.recv() else {
                    break;
                };
                if cancelled() {
                    break;
                }
                let reply = match query {
                    ReadRequest::Policy(probe) => {
                        let allowed = service
                            .voice_allowed(&probe.xuid, cancelled)
                            .unwrap_or(false);
                        ReadReply::Policy(probe, allowed)
                    }
                    ReadRequest::Roster => {
                        ReadReply::Roster(service.live_roster(&id, &player, cancelled))
                    }
                    ReadRequest::Invite(peer) => {
                        ReadReply::Invite(service.invite(&id, &peer, cancelled).is_ok())
                    }
                };
                if cancelled() || tx.try_send(reply).is_err() {
                    break;
                }
            }
        });
        let outcome = serve_live(live, control, updates, commands, &jobs, &replies);
        control.admission.revoke();
        stop.store(true, Ordering::Release);
        drop(jobs);
        outcome
    })
}

// Scoped to one live session and its single in-flight SDK read. A relay
// departure is a hint, never permission to remove a Party member.
struct RosterRefresh {
    floor: Option<u64>,
    dirty: bool,
    next: Instant,
    earliest: Instant,
}
enum RosterResult { Retry, Ended, Current { publish: bool, reset_policy: bool } }

impl RosterRefresh {
    fn new(now: Instant, floor: Option<u64>) -> Self {
        Self { floor, dirty: floor.is_some(), next: now + Duration::from_secs(12), earliest: now }
    }
    fn due(&self, now: Instant) -> bool {
        now >= self.earliest && (self.dirty || now >= self.next)
    }
    fn dispatch(&mut self, now: Instant) {
        self.dirty = false;
        self.earliest = now + Duration::from_secs(2);
    }
    fn receive(&mut self, now: Instant, current: &mut Document, own: &str,
               reply: io::Result<Option<Document>>) -> RosterResult {
        self.next = now + Duration::from_secs(4);
        // A hint after dispatch requires a new read, even without a sequence.
        if self.dirty { return RosterResult::Retry; }
        let Ok(reply) = reply else { return RosterResult::Retry; };
        let Some(doc) = reply else { return RosterResult::Ended; };
        if current.id != doc.id || doc.change < current.change.max(self.floor) {
            return RosterResult::Retry;
        }
        if !doc.has_member(own) { return RosterResult::Ended; }
        let pending = self.floor.take().is_some();
        let reset_policy = pending || doc.members.len() != current.members.len()
            || doc.members.iter().any(|m| !current.has_member(&m.xuid));
        let publish = reset_policy || served_roster_owner(current) != served_roster_owner(&doc)
            || doc.members.iter().any(|m| !current.members.contains(m));
        *current = doc;
        self.next = now + Duration::from_secs(12);
        RosterResult::Current { publish, reset_policy }
    }
}

fn served_roster_owner(doc: &Document) -> Option<String> {
    if let Some(owner) = &doc.owner {
        return doc.has_member(owner).then(|| owner.clone());
    }
    let mut candidates = doc
        .members
        .iter()
        .filter(|member| member.role.as_deref() == Some("owner"));
    let candidate = candidates.next()?;
    candidates.next().is_none().then(|| candidate.xuid.clone())
}

fn serve_live(
    live: &mut Live,
    control: &Control,
    updates: &mpsc::Sender<Update>,
    commands: mpsc::Receiver<Command>,
    jobs: &mpsc::SyncSender<ReadRequest>,
    replies: &mpsc::Receiver<ReadReply>,
) -> io::Result<LiveExit> {
    if control.stopping() {
        return Ok(LiveExit::Requested);
    }
    let own = live.socket.identity.xuid.clone();
    let mut roster = RosterRefresh::new(Instant::now(), live.pending_roster.take());
    let mut privacy = Privacy::new(&own, &live.document.members);
    for event in std::mem::take(&mut live.pending_media) {
        roster.dirty |= matches!(event, MediaEvent::Relay(Relay::PeerRemoved(_)));
        let changes = media_changes(event, &mut privacy)?;
        apply(&mut live.media, changes, control)?;
    }
    if updates
        .send(Update::Connected {
            // After an empty allocation, wait_for_relay_answer has already
            // re-read the exact Party and verified the bound socket player.
            // This evidence does not grant ownership for automatic cleanup.
            roster_current: roster.floor.is_none(),
            own: own.clone(),
            owner: served_roster_owner(&live.document),
            members: live.document.members.clone(),
        })
        .is_err()
    {
        return Ok(LiveExit::Requested);
    }
    let mut mic_pending: Option<Instant> = None;
    let mut output_pending: Option<Instant> = None;
    let mut read_pending = false;
    let mut invitation: Option<String> = None;
    if roster.floor.is_some() {
        apply(&mut live.media, privacy.suspend_roster(), control)?;
    }
    let mut policy_recheck = Instant::now() + Duration::from_secs(60);
    loop {
        if control.stopping() {
            return Ok(LiveExit::Requested);
        }
        // Process revocations and current media mappings BEFORE any SDK reply.
        match live.socket.poll()? {
            Some(Notice::Kicked) => return Ok(LiveExit::Kicked),
            Some(Notice::Changed(version))
                if live.document.change.is_none_or(|current| version > current) =>
            {
                if roster.floor.is_none() && updates.send(Update::RosterPending).is_err() {
                    return Ok(LiveExit::Requested);
                }
                roster.floor = roster.floor.max(Some(version));
                roster.dirty = true;
                apply(&mut live.media, privacy.suspend_roster(), control)?;
            }
            _ => (),
        }
        if control.stopping() {
            return Ok(LiveExit::Requested);
        }
        for _ in 0..32 {
            let Some(event) = live.media.poll()? else {
                break;
            };
            roster.dirty |= matches!(event, MediaEvent::Relay(Relay::PeerRemoved(_)));
            match event {
                MediaEvent::Speaking { own, tracks } => {
                    let peers = privacy.speakers(&tracks);
                    if updates.send(Update::Speaking { at: Instant::now(), own, peers }).is_err() {
                        return Ok(LiveExit::Requested);
                    }
                }
                MediaEvent::Microphone { on, ok } if mic_pending.is_some() => {
                    mic_pending = None;
                    if updates.send(Update::Microphone { on, ok }).is_err() {
                        return Ok(LiveExit::Requested);
                    }
                }
                MediaEvent::Microphone { .. } => return Err(invalid(CONNECTION_LOST)),
                MediaEvent::MicrophoneLost => {
                    // This is not the reply to a pending mute/unmute. The
                    // helper has already cut capture; keep the control ordered.
                    if updates.send(Update::MicrophoneLost).is_err() {
                        return Ok(LiveExit::Requested);
                    }
                }
                MediaEvent::Output { on, ok } if output_pending.is_some() => {
                    output_pending = None;
                    if updates.send(Update::Output { on, ok }).is_err() {
                        return Ok(LiveExit::Requested);
                    }
                }
                MediaEvent::Output { .. } => return Err(invalid(CONNECTION_LOST)),
                event => apply(
                    &mut live.media,
                    media_changes(event, &mut privacy)?,
                    control,
                )?,
            }
        }
        if Instant::now() >= policy_recheck {
            policy_recheck = Instant::now() + Duration::from_secs(60);
            apply(&mut live.media, privacy.refresh(), control)?;
        }
        if mic_pending.is_some_and(|end| Instant::now() >= end) {
            return Err(invalid(CONNECTION_LOST));
        }
        if output_pending.is_some_and(|end| Instant::now() >= end) {
            return Err(invalid(CONNECTION_LOST));
        }
        if mic_pending.is_none() && output_pending.is_none() {
            match commands.try_recv() {
                Ok(Command::Microphone { on, initial, input }) => {
                    if control.stopping() {
                        return Ok(LiveExit::Requested);
                    }
                    live.media.microphone(on, initial, input)?;
                    mic_pending = Some(Instant::now() + Duration::from_secs(2));
                }
                Ok(Command::Output(on)) => {
                    if control.stopping() {
                        return Ok(LiveExit::Requested);
                    }
                    live.media.output(on)?;
                    output_pending = Some(Instant::now() + Duration::from_secs(2));
                }
                Ok(Command::MutePeer { xuid, muted }) => {
                    let changes = privacy.mute(&xuid, muted);
                    let ok = changes.is_some();
                    if let Some(changes) = changes {
                        apply(&mut live.media, changes, control)?;
                    }
                    if updates.send(Update::PeerMuted { xuid, muted, ok }).is_err() {
                        return Ok(LiveExit::Requested);
                    }
                }
                Ok(Command::Invite(peer)) => {
                    if invitation.is_some() || peer == own || live.document.has_member(&peer) {
                        if updates
                            .send(Update::Invitation { confirmed: false })
                            .is_err()
                        {
                            return Ok(LiveExit::Requested);
                        }
                    } else {
                        invitation = Some(peer);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => return Ok(LiveExit::Requested),
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        if control.stopping() {
            return Ok(LiveExit::Requested);
        }
        match replies.try_recv() {
            Ok(reply) => {
                read_pending = false;
                match reply {
                    ReadReply::Policy(probe, allowed) => {
                        apply(&mut live.media, privacy.reply(probe, allowed), control)?
                    }
                    ReadReply::Invite(confirmed) => {
                        if updates.send(Update::Invitation { confirmed }).is_err() {
                            return Ok(LiveExit::Requested);
                        }
                    }
                    ReadReply::Roster(reply) => {
                        let (publish, reset_policy) = match roster.receive(Instant::now(), &mut live.document, &own, reply) {
                            RosterResult::Retry => continue,
                            RosterResult::Ended => return Ok(LiveExit::Ended),
                            RosterResult::Current { publish, reset_policy } => (publish, reset_policy),
                        };
                        if reset_policy {
                            apply(&mut live.media, privacy.accept_roster(&live.document.members), control)?;
                        }
                        if publish && updates.send(Update::Members {
                            owner: served_roster_owner(&live.document),
                            members: live.document.members.clone(),
                        }).is_err() {
                            return Ok(LiveExit::Requested);
                        }
                    }
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => return Err(invalid(CONNECTION_LOST)),
            Err(mpsc::TryRecvError::Empty) => (),
        }
        if !read_pending {
            let next = if roster.due(Instant::now()) {
                roster.dispatch(Instant::now());
                Some(ReadRequest::Roster)
            } else if let Some(peer) = invitation.take() {
                if live.document.has_member(&peer) {
                    if updates
                        .send(Update::Invitation { confirmed: false })
                        .is_err()
                    {
                        return Ok(LiveExit::Requested);
                    }
                    None
                } else {
                    Some(ReadRequest::Invite(peer))
                }
            } else {
                privacy.next_probe().map(ReadRequest::Policy)
            };
            if let Some(next) = next {
                jobs.try_send(next).map_err(|_| invalid(CONNECTION_LOST))?;
                read_pending = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn allocated(xuid: &str) -> Document {
        Document {
            id: PartyId::parse(&json!("confirmed-party")).unwrap(),
            owner: Some(xuid.into()),
            members: vec![Member {
                xuid: xuid.into(),
                role: Some("owner".into()),
            }],
            change: Some(1),
            answer: None,
            empty_setup_transport: false,
        }
    }

    fn pending_invite_target() -> Target {
        let rows = json!({"recipient":"42","items":[{"id":"fixture-invitation","kind":"party",
            "gamertag":"Fixture friend","sender":"43","handle":"invite-not-the-party-id",
            "handleType":"mpsd","expiration":"2030-01-01T00:00:00Z"}]});
        Target::Invitation(
            core_social::party_invites(&rows, 0, Some("42"))
                .unwrap()
                .pop()
                .unwrap(),
        )
    }

    fn empty_invite_reply() -> Document {
        let mut reply = allocated("42");
        reply.empty_setup_transport = true;
        reply
    }

    #[test]
    fn party_current_leave_requires_explicit_intent_and_same_fresh_membership_once() {
        for case in ["ok", "quit", "removed", "error", "revoked", "other", "player", "missing", "late", "failed"] {
            let control = Control::default();
            control.explicit_leave.store(case != "quit", Ordering::Release);
            control.leave();
            if case == "revoked" { control.revoke(); }
            let id = allocated("42").id;
            let target = (!matches!(case, "removed" | "error")).then(|| (id.clone(), "42".to_owned()));
            let mut calls = 0;
            let end = leave_current(target.clone(), &control, |key| {
                assert!(!matches!(case, "quit" | "revoked" | "removed" | "error"));
                assert_eq!(key, id.selection());
                if case == "late" { control.revoke(); }
                if case == "missing" { return Err(invalid("no membership")); }
                let active = if case == "other" { PartyId::parse(&json!("other")).unwrap() } else { id.clone() };
                Ok((active, if case == "player" { "43" } else { "42" }.into()))
            }, |selected| {
                assert!(selected == &id);
                calls += 1;
                if case == "failed" { Err(invalid("unconfirmed")) } else { Ok(()) }
            });
            assert_eq!(calls, usize::from(matches!(case, "ok" | "failed")));
            assert_eq!(end.error.is_none(), case == "ok");
            assert!(end.retained.is_none());
            leave_current(target, &control, |_| panic!("duplicate lookup"), |_| panic!("duplicate leave"));
        }
    }

    fn ready_relay_reply() -> Document {
        let mut reply = allocated("42");
        reply.answer = Some(
            json!({"sdpType":"answer","status":"success", "sdp":"v=0\r\n", "iceCandidates":[]})
                .to_string(),
        );
        reply
    }

    #[test]
    fn party_empty_create_waits_for_exact_relay_once_without_acquiring_remote_leave() {
        for case in ["ready", "expired", "mismatch", "owner", "nonmember", "malformed", "cancel", "revoke"] {
            let control = Control::default();
            let mut owned = None;
            let mut creates = 0;
            let mut doc = allocate(&mut owned, &control, "42", &Target::Create, || {
                creates += 1;
                Document::parse_pending_setup(&json!({"id":"confirmed-party","owner":"42",
                    "members":[{"xuid":"42"}],"changeNumber":1,"transportResponse":""}))
            }).unwrap();
            assert!(doc.empty_setup_transport && owned.is_none());
            let mut reads = 0;
            let deadline = Instant::now() + if case=="expired" { Duration::ZERO } else { Duration::from_secs(2) };
            let result = wait_for_relay_answer(&mut doc, "42", &control, deadline, Duration::ZERO, |id, _| {
                assert_eq!(id.as_str(), "confirmed-party");
                reads += 1;
                assert!(reads <= 3);
                let mut next = ready_relay_reply();
                match case {
                    "ready" if reads==1 => next = empty_invite_reply(),
                    "ready" if reads==2 => next = allocated("42"),
                    "mismatch" => next.id = PartyId::parse(&json!("other")).unwrap(),
                    "owner" => next.owner = Some("43".into()),
                    "nonmember" => next.members.clear(),
                    "malformed" => next.answer = Some("not an answer".into()),
                    "cancel" => control.leave(),
                    "revoke" => control.revoke(),
                    _ => (),
                }
                checked_setup_read(next, &Target::Create, "42")
            }, |_| assert_eq!(case,"malformed"));
            assert_eq!(result.is_ok(),case=="ready", "{case}");
            assert_eq!(reads,match case {"ready"=>3,"expired"=>0,_=>1});
            assert_eq!(creates,1);
            assert!(owned.is_none());
            assert!(retire(owned,&control,None,|_|panic!("no account Leave")).retained.is_none());
        }
        for case in ["owner", "role", "missing-self", "stopped", "revoked"] {
            let control = Control::default();
            let mut owned = None;
            let result = allocate(&mut owned, &control, "42", &Target::Create, || {
                let mut doc=empty_invite_reply();
                match case {
                    "owner" => doc.owner=Some("43".into()),
                    "role" => doc.members.push(Member{xuid:"43".into(),role:Some("owner".into())}),
                    "missing-self" => doc.members.clear(),
                    "stopped" => control.leave(),
                    _ => control.revoke(),
                }
                Ok(doc)
            });
            assert!(result.is_err() && owned.is_none(),"{case}");
        }
    }

    #[test]
    fn party_empty_accept_waits_on_exact_party_without_owning_membership_even_after_readiness() {
        let control = Control::default();
        let mut owned = None;
        let mut accepts = 0;
        let mut doc = allocate(&mut owned, &control, "42", &pending_invite_target(), || {
            accepts += 1;
            Ok(empty_invite_reply())
        })
        .unwrap();
        assert!(owned.is_none());
        let mut missing = allocated("42");
        missing.change = None;
        let mut reads = [empty_invite_reply(), missing, ready_relay_reply()].into_iter();
        let mut remaining = Duration::from_secs(2);
        assert!(wait_for_relay_answer(
            &mut doc,
            "42",
            &control,
            Instant::now() + remaining,
            Duration::ZERO,
            |id, limit| {
                assert_eq!(
                    id.as_str(),
                    "confirmed-party",
                    "Get uses the server Party ID, not the invite handle"
                );
                assert!(limit <= remaining);
                remaining = limit;
                Ok(reads.next().expect("only three read-only polls"))
            },
            |_| panic!("a valid fixture answer must not record a rejection"),
        )
        .is_ok());
        assert!(reads.next().is_none());
        assert_eq!(accepts, 1);
        assert_eq!(doc.change, Some(1));
        // A later validated answer is not proof of account-wide ownership.
        control.leave();
        let end = retire(owned, &control, None, |_| {
            panic!("explicit disconnect is local only")
        });
        assert!(end.error.is_none() && end.retained.is_none());
    }

    #[test]
    fn party_empty_accept_rejects_bad_reads_and_expiry_without_remote_cleanup() {
        for case in [
            "bridge",
            "different",
            "nonmember",
            "malformed",
            "whitespace",
            "regression",
            "expiry",
            "cancel",
            "revoke",
        ] {
            let control = Control::default();
            let mut owned = None;
            let mut accepts = 0;
            let mut doc = allocate(&mut owned, &control, "42", &pending_invite_target(), || {
                accepts += 1;
                let mut doc = empty_invite_reply();
                doc.change = Some(2);
                Ok(doc)
            })
            .unwrap();
            let expires = if case == "expiry" {
                Duration::ZERO
            } else {
                Duration::from_secs(2)
            };
            let mut observed = None;
            let result = wait_for_relay_answer(
                &mut doc,
                "42",
                &control,
                Instant::now() + expires,
                Duration::ZERO,
                |_, _| {
                    let mut reply = ready_relay_reply();
                    if case != "regression" {
                        reply.change = Some(2);
                    }
                    match case {
                        "bridge" => return Err(invalid("fixture bridge failure")),
                        "different" => reply.id = PartyId::parse(&json!("other-party")).unwrap(),
                        "nonmember" => reply.members.clear(),
                        "malformed" => reply.answer = Some("not an answer".into()),
                        "whitespace" => reply.answer = Some(" \n\t".into()),
                        "cancel" => control.leave(),
                        "revoke" => control.revoke(),
                        "expiry" => panic!("must not poll an expired wait"),
                        _ => (),
                    }
                    Ok(reply)
                },
                |category| {
                    assert!(observed.replace(category).is_none());
                },
            );
            assert_eq!(
                observed,
                matches!(case, "malformed" | "whitespace").then_some(RelayAnswerRejection::Json)
            );
            assert_eq!(
                result.err(),
                Some(match case {
                    "expiry" => INVITE_ANSWER_EXHAUSTED,
                    "nonmember" => ROSTER_UNCONFIRMED,
                    "malformed" | "whitespace" => "Xbox returned an invalid Party relay answer.",
                    "cancel" | "revoke" => CONNECTION_LOST,
                    _ => PARTY_STATUS_UNAVAILABLE,
                })
            );
            assert_eq!(accepts, 1);
            assert!(owned.is_none());
            let end = retire(owned, &control, None, |_| {
                panic!("unowned Party must not receive Leave")
            });
            assert!(end.retained.is_none());
        }
    }

    #[test]
    fn party_late_empty_accept_after_stop_does_not_acquire_leave_target() {
        for revoke in [false, true] {
            let control = Control::default();
            let mut owned = None;
            let result = allocate(&mut owned, &control, "42", &pending_invite_target(), || {
                if revoke {
                    control.revoke();
                } else {
                    control.leave();
                }
                Ok(empty_invite_reply())
            });
            let expected = if revoke {
                AllocationError::Revoked
            } else {
                AllocationError::Stopped
            };
            assert_eq!(result.err(), Some(expected));
            assert!(owned.is_none());
        }
    }

    #[test]
    fn party_normal_confirmed_accept_still_leaves_the_exact_party_once() {
        let control = Control::default();
        let mut owned = None;
        let doc = allocate(&mut owned, &control, "42", &pending_invite_target(), || {
            Ok(allocated("42"))
        })
        .unwrap();
        assert!(doc.answer.is_none() && !doc.empty_setup_transport);
        control.leave();
        let mut writes = 0;
        let end = retire(owned, &control, None, |id| {
            assert_eq!(id.as_str(), "confirmed-party");
            writes += 1;
            Ok(())
        });
        assert_eq!(writes, 1);
        assert!(end.error.is_none() && end.retained.is_none());
    }

    #[test]
    fn party_normal_accept_malformed_nonempty_answer_retains_original_cleanup() {
        let control = Control::default();
        let mut owned = None;
        let mut doc = allocate(&mut owned, &control, "42", &pending_invite_target(), || {
            let mut reply = allocated("42");
            reply.answer = Some(" \n\t".into());
            Ok(reply)
        })
        .unwrap();
        let failure = wait_for_relay_answer(
            &mut doc,
            "42",
            &control,
            Instant::now() + Duration::from_secs(2),
            Duration::ZERO,
            |_, _| panic!("a malformed nonempty answer is not a pending answer"),
            |category| assert_eq!(category, RelayAnswerRejection::Json),
        )
        .err();
        assert_eq!(
            failure,
            Some("Xbox returned an invalid Party relay answer.")
        );
        let mut writes = 0;
        let end = retire(owned, &control, failure, |id| {
            assert_eq!(id.as_str(), "confirmed-party");
            writes += 1;
            Ok(())
        });
        assert_eq!(writes, 1);
        assert_eq!(end.error, failure);
        assert!(end.retained.is_none());
    }

    #[test]
    fn party_live_roster_refreshes_after_departure_without_churning_unchanged_audio() {
        let now = Instant::now();
        let mut r = RosterRefresh::new(now, None);
        assert!(!r.due(now));
        assert!(r.due(now + Duration::from_secs(12)));
        let mut current = allocated("43");
        current.members.push(Member { xuid:"42".into(), role:None });
        r.dirty = true;
        assert!(r.due(now));
        r.dispatch(now);
        r.dirty = true;
        assert!(!r.due(now));
        assert!(matches!(r.receive(now, &mut current, "42", Ok(None)), RosterResult::Retry));
        let next = now + Duration::from_secs(2);
        assert!(r.due(next));
        r.dispatch(next);
        let mut migrated = allocated("42");
        migrated.change = Some(2);
        assert!(matches!(r.receive(next, &mut current, "42", Ok(Some(migrated))),
            RosterResult::Current {publish:true, reset_policy:true}));
        assert!(!current.has_member("43"));
        assert_eq!(served_roster_owner(&current).as_deref(), Some("42"));
        let mut same = allocated("42");
        same.change = Some(3);
        assert!(matches!(r.receive(next, &mut current, "42", Ok(Some(same))),
            RosterResult::Current {publish:false, reset_policy:false}));
        assert_eq!(current.change, Some(3));
    }

    #[test]
    fn party_live_roster_rejects_stale_absence_before_deciding_to_end() {
        let now = Instant::now();
        let mut current = allocated("42");
        let mut r = RosterRefresh::new(now, Some(3));
        r.dispatch(now);
        let mut foreign = allocated("43");
        foreign.change = Some(4);
        foreign.id = PartyId::parse(&json!("other")).unwrap();
        let mut unversioned = allocated("43");
        unversioned.change = None;
        for reply in [Err(invalid("timeout")), Ok(Some(allocated("43"))), Ok(Some(foreign)), Ok(Some(unversioned))] {
            assert!(matches!(r.receive(now,&mut current,"42",reply), RosterResult::Retry));
            assert_eq!(r.floor, Some(3));
            assert!(current.has_member("42"));
            assert!(!r.due(now + Duration::from_secs(3)));
        }
        let mut same = allocated("42");
        same.change = Some(3);
        assert!(matches!(r.receive(now,&mut current,"42",Ok(Some(same))),
            RosterResult::Current { publish:true, reset_policy:true }));
        assert_eq!(r.floor,None);
        assert!(matches!(r.receive(now,&mut current,"42",Ok(Some(allocated("43")))), RosterResult::Retry));
        let mut ended = allocated("43");
        ended.change = Some(4);
        assert!(matches!(r.receive(now,&mut current,"42",Ok(Some(ended))), RosterResult::Ended));
        assert!(matches!(r.receive(now,&mut current,"42",Ok(None)), RosterResult::Ended));
    }

    #[test]
    fn party_roster_owner_requires_current_membership_or_unique_verified_role() {
        let mut doc = allocated("42");
        doc.members.push(Member {
            xuid: "43".into(),
            role: None,
        });
        assert_eq!(served_roster_owner(&doc).as_deref(), Some("42"));
        doc.owner = Some("43".into());
        assert_eq!(served_roster_owner(&doc).as_deref(), Some("43"));
        doc.owner = Some("99".into());
        assert_eq!(served_roster_owner(&doc), None);
        doc.owner = None;
        assert_eq!(served_roster_owner(&doc).as_deref(), Some("42"));
        doc.members[1].role = Some("owner".into());
        assert_eq!(served_roster_owner(&doc), None);
    }

    #[test]
    fn party_session_late_create_after_user_leave_retires_the_exact_owned_id_once() {
        let control = Control::default();
        let mut owned = None;
        assert!(allocate(&mut owned, &control, "42", &Target::Create, || {
            control.leave();
            Ok(allocated("42"))
        })
        .is_err());
        let mut writes = 0;
        let end = retire(owned, &control, None, |id| {
            assert_eq!(id.as_str(), "confirmed-party");
            writes += 1;
            Ok(())
        });
        assert_eq!(writes, 1);
        assert!(end.error.is_none() && end.retained.is_none());
        assert!(
            allocate(&mut None, &control, "42", &Target::Create, || panic!(
                "early Leave must suppress allocation"
            ))
            .is_err()
        );
    }

    #[test]
    fn party_session_unconfirmed_leave_retains_only_the_current_scope_and_id() {
        let control = Control::default();
        let mut owned = None;
        assert!(allocate(&mut owned, &control, "42", &Target::Create, || Ok(
            allocated("43")
        ))
        .is_err());
        assert!(owned.is_none());
        allocate(&mut owned, &control, "42", &Target::Create, || {
            Ok(allocated("42"))
        })
        .unwrap();
        let end = retire(owned, &control, Some(CONNECTION_LOST), |_| {
            Err(invalid("fixture failed"))
        });
        assert_eq!(end.error, Some(LEAVE_UNKNOWN));
        assert_eq!(end.retained.as_ref().unwrap().as_str(), "confirmed-party");
        control.revoke();
        let end = retire(end.retained, &control, None, |_| {
            panic!("a replaced account must not send Leave")
        });
        assert_eq!(end.error, Some(OWNER_CHANGED));
        assert!(end.retained.is_none());
    }

    #[test]
    fn party_session_rejoin_captures_only_the_selected_active_party_even_with_another_owner() {
        let control = Control::default();
        let mut owned = None;
        let target = PartyId::parse(&json!("confirmed-party")).unwrap();
        let doc = || {
            let mut doc = allocated("42");
            doc.owner = Some("43".into());
            doc
        };
        let wrong = PartyId::parse(&json!("other-party")).unwrap();
        assert!(
            allocate(&mut owned, &control, "42", &Target::Existing(wrong), || Ok(
                doc()
            ))
            .is_err()
        );
        assert!(owned.is_none());
        assert!(allocate(
            &mut owned,
            &control,
            "42",
            &Target::Existing(target),
            || Ok(doc())
        )
        .is_ok());
        assert_eq!(owned.as_ref().unwrap().as_str(), "confirmed-party");
    }

    #[test]
    fn party_allocation_distinguishes_self_unconfirmed_from_mismatch_and_never_retires_them() {
        let control = Control::default();
        let target = Target::Existing(allocated("42").id);
        let mut owned = None;
        assert!(matches!(
            allocate(&mut owned, &control, "42", &target, || Ok(allocated("43"))),
            Err(AllocationError::Unconfirmed(Some(
                AllocationFailure::SelfUnconfirmed
            )))
        ));
        assert!(matches!(
            allocate(&mut owned, &control, "42", &target, || {
                let mut doc = allocated("42");
                doc.id = PartyId::parse(&json!("other-party")).unwrap();
                Ok(doc)
            }),
            Err(AllocationError::Unconfirmed(Some(
                AllocationFailure::TargetMismatch
            )))
        ));
        let end = retire(owned, &control, Some(JOIN_UNKNOWN), |_| {
            panic!("No verified ownership")
        });
        assert_eq!(end.error, Some(JOIN_UNKNOWN));
        assert!(end.retained.is_none());
    }

    #[test]
    fn party_stopping_and_revocation_do_not_report_diagnostics() {
        let scope = || Scope::from_roles(&[json!("fixture-store"), Value::Null]).unwrap();
        for diagnostic in [
            FailureDiagnostic::Allocation(AllocationFailure::Timeout),
            FailureDiagnostic::RelayAnswer(RelayAnswerRejection::Status),
            FailureDiagnostic::Setup(SetupDiagnostic::default()),
        ] {
            for (stop, revoke) in [(false, false), (true, false), (false, true)] {
                let session = Session::launch(scope(), move |_, _, _| End {
                    error: Some(JOIN_UNKNOWN),
                    retained: None,
                    diagnostic: Some(diagnostic),
                })
                .unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while !session.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
                assert!(session.is_finished());
                // Once captured, a category still must not survive stop/revoke before reap.
                if revoke {
                    session.revoke();
                }
                if stop {
                    session.leave();
                }
                assert_eq!(
                    session.finish().diagnostic,
                    (!stop && !revoke).then_some(diagnostic)
                );
            }
        }
        let control = Control::default();
        let mut owned = None;
        let result = allocate(&mut owned, &control, "42", &Target::Create, || {
            control.revoke();
            Ok(allocated("42"))
        });
        assert!(matches!(result, Err(AllocationError::Revoked)));
        assert!(owned.is_none());
    }

    #[test]
    fn party_setup_records_answer_submission_and_only_generic_setup_errors() {
        use std::cell::Cell;
        let bound = Cell::new(false);
        let mut setup = SetupDiagnostic::default();
        let result = apply_setup_answer(
            &mut setup,
            || Err(invalid("private fixture detail")),
            || panic!("must never send after failed bind"),
        );
        let mut journal = None;
        assert_eq!(setup.finish(result, &mut journal), Err(CONNECTION_LOST));
        assert_eq!(setup.codes(), ("answer-parsed", "signal-bind", "neither"));
        assert_eq!(journal, Some(FailureDiagnostic::Setup(setup)));

        let result = apply_setup_answer(
            &mut setup,
            || {
                bound.set(true);
                Ok(())
            },
            || {
                assert!(bound.get());
                Err(invalid("private fixture detail"))
            },
        );
        assert_eq!(result, Err(CONNECTION_LOST));
        assert_eq!(setup.codes(), ("answer-parsed", "helper-write", "neither"));
        let prior = journal;
        let _ = setup.finish(result, &mut journal);
        assert_eq!(journal, prior);

        for earlier in [
            FailureDiagnostic::Allocation(AllocationFailure::Timeout),
            FailureDiagnostic::RelayAnswer(RelayAnswerRejection::Status),
        ] {
            journal = Some(earlier);
            let _ = setup.finish::<()>(Err(CONNECTION_LOST), &mut journal);
            assert_eq!(journal, Some(earlier));
        }
        for error in [
            crate::core_party_media::OUTPUT_UNAVAILABLE,
            ACCEPT_UNKNOWN,
            "Xbox returned an invalid Party relay answer.",
        ] {
            journal = None;
            let _ = setup.finish::<()>(Err(error), &mut journal);
            assert_eq!(journal, None);
        }
        journal = None;
        let result = setup
            .finish(Ok(()), &mut journal)
            .and_then(|_| Err::<(), _>(CONNECTION_LOST));
        assert_eq!(result, Err(CONNECTION_LOST));
        assert_eq!(journal, None, "live error must not be recorded as setup");
    }

    #[test]
    fn party_setup_limits_typed_answer_failure_to_before_answer_ack() {
        use std::collections::VecDeque;
        for (events, stage, cause) in [
            (vec![], "answer-sent", "native-answer-route"),
            (
                vec![MediaEvent::AnswerApplied],
                "answer-applied",
                "helper-event",
            ),
        ] {
            let mut setup = SetupDiagnostic::default();
            let mut events = VecDeque::from(events);
            apply_setup_answer(&mut setup, || Ok(()), || Ok(())).unwrap();
            let result = await_setup_activation(
                &mut setup,
                &mut events,
                || Ok(()),
                |events| {
                    events.pop_front().map(Some).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, AnswerEventFailure::NativeRoute)
                    })
                },
                |_| panic!("never active"),
                || panic!("no real notification"),
                || panic!("no real kick"),
            );
            let mut diagnostic = None;
            assert!(matches!(
                setup.finish(result, &mut diagnostic),
                Err(CONNECTION_LOST)
            ));
            assert_eq!(setup.codes(), (stage, cause, "neither"));
            assert_eq!(diagnostic, Some(FailureDiagnostic::Setup(setup)));
        }
    }

    #[test]
    fn party_setup_reports_only_observed_helper_milestones_and_current_confirmations() {
        use std::cell::Cell;
        use MediaEvent::{Active, AnswerApplied, Relay as EventRelay, TransportReady};
        let timeout = |events: Vec<MediaEvent>, fail_activate, fail_signal, eof| {
            let mut setup = SetupDiagnostic::default();
            apply_setup_answer(&mut setup, || Ok(()), || Ok(())).unwrap();
            let exhausted = Cell::new(false);
            let attempts = Cell::new(0);
            let mut events = events.into_iter();
            let result = await_setup_activation(
                &mut setup,
                &mut events,
                || {
                    if exhausted.get() {
                        Err(io::Error::from(io::ErrorKind::TimedOut))
                    } else {
                        Ok(())
                    }
                },
                |events| match events.next() {
                    None if eof => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                    event => Ok(event),
                },
                |_| {
                    attempts.set(attempts.get() + 1);
                    if fail_activate {
                        Err(invalid("private helper write"))
                    } else {
                        Ok(())
                    }
                },
                || {
                    exhausted.set(true);
                    if fail_signal {
                        Err(invalid("private notification"))
                    } else {
                        Ok(None)
                    }
                },
                || panic!("no real notification"),
            );
            let mut journal = None;
            let result = setup.finish(result, &mut journal);
            (result.is_ok(), setup.codes(), journal, attempts.get())
        };
        let connected = || EventRelay(Relay::Connected(true));
        let disconnected = || EventRelay(Relay::Connected(false));
        for (events, fail_activate, fail_signal, eof, codes, attempts) in [
            (
                vec![],
                false,
                false,
                true,
                ("answer-sent", "helper-event", "neither"),
                0,
            ),
            (
                vec![AnswerApplied],
                false,
                false,
                false,
                ("answer-applied", "deadline", "neither"),
                0,
            ),
            (
                vec![AnswerApplied, TransportReady],
                false,
                false,
                false,
                ("answer-applied", "deadline", "transport-only"),
                0,
            ),
            (
                vec![AnswerApplied, connected()],
                false,
                false,
                false,
                ("answer-applied", "deadline", "relay-only"),
                0,
            ),
            (
                vec![AnswerApplied, connected(), disconnected(), TransportReady],
                false,
                false,
                false,
                ("answer-applied", "deadline", "transport-only"),
                0,
            ),
            (
                vec![AnswerApplied, connected(), EventRelay(Relay::Disconnect)],
                false,
                false,
                false,
                ("answer-applied", "relay-disconnect", "neither"),
                0,
            ),
            (
                vec![AnswerApplied],
                false,
                true,
                false,
                ("answer-applied", "signal-poll", "neither"),
                0,
            ),
            (
                vec![AnswerApplied, TransportReady, connected()],
                true,
                false,
                false,
                ("answer-applied", "helper-write", "both"),
                1,
            ),
            (
                vec![AnswerApplied, TransportReady, connected(), disconnected()],
                false,
                false,
                false,
                ("activation-sent", "deadline", "transport-only"),
                1,
            ),
            (
                vec![AnswerApplied, TransportReady, connected()],
                false,
                false,
                false,
                ("activation-sent", "deadline", "both"),
                1,
            ),
        ] {
            let (ok, seen, record, activations) = timeout(events, fail_activate, fail_signal, eof);
            assert!(!ok);
            assert_eq!(seen, codes);
            assert!(matches!(record, Some(FailureDiagnostic::Setup(_))));
            assert_eq!(activations, attempts);
        }
        assert_eq!(
            timeout(
                vec![AnswerApplied, connected(), TransportReady, Active],
                false,
                false,
                false
            ),
            (true, ("active-observed", "coordinator", "both"), None, 1)
        );
    }

    #[test]
    fn party_session_same_player_with_distinct_store_is_not_the_same_owner() {
        let snapshot =
            |store| json!({"running":false,"stored":true,"username":store,"player":"same-player"});
        let scope = Scope::observed(&snapshot("store-one")).unwrap();
        assert_eq!(scope.xbox(), "same-player");
        assert_ne!(Some(scope.clone()), Scope::observed(&snapshot("store-two")));
        assert_eq!(
            Some(scope),
            Scope::from_roles(&[json!("store-one"), json!("same-player")])
        );
        let mut busy = snapshot("store-one");
        busy["running"] = true.into();
        assert!(Scope::observed(&busy).is_none());
    }
}
