use super::*;
use std::os::unix::fs::{symlink, DirBuilderExt};

#[test]
fn diagnostics_process_classifies_only_accepted_frames_in_report() {
    use crate::{core_auth_attempt::{Attempt, AuthView, Settlement}, core_auth_protocol::Session, core_signer::Signer};
    struct Mock;
    impl AuthView for Mock {
        fn open(&mut self, _: u64, _: url::Url, _: std::collections::BTreeMap<String, String>) -> io::Result<()> { Ok(()) }
        fn context(&mut self, _: u64, _: String) -> io::Result<()> { unreachable!() }
        fn close_leg(&mut self, _: u64) -> io::Result<()> { Ok(()) }
        fn poll_reply(&mut self, _: &Session) -> io::Result<Option<Value>> { Ok(None) }
        fn dispose(&mut self) -> io::Result<()> { Ok(()) }
    }
    for (mode, expected) in [
        ("early", "login: failed [backend-exit:nonzero] last=none"),
        ("incomplete", "login: failed [backend-exit:zero] last=open"),
        ("error", "login: failed [backend-exit:nonzero] last=open"),
        ("invalid", "login: failed [backend-protocol] last=open"),
        ("complete", "login: ok"),
    ] {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.env_clear().args(["-c", r#"
            printf '%s\n' 'STDERR_CANARY' >&2
            [ "$1" = early ] && exit 2
            printf '%s\n' 'NEXUS_AUTH_V1 {"type":"ready","version":1}'
            IFS= read -r line && [ "$line" = '{"type":"hello","version":1}' ] || exit 9
            printf '%s\n' 'NEXUS_AUTH_V1 {"type":"open","session":1,"url":"https://login.live.com/URL_CANARY","headers":{}}'
            case "$1" in
              error) exit 1;;
              invalid) printf '%s\n' 'NEXUS_AUTH_V1 {"type":"close","session":2}';;
              complete) printf '%s\n' 'NEXUS_AUTH_V1 {"type":"close","session":1}';;
            esac
            exit 0
        "#, "fixture", mode]);
        let journal = Journal::default();
        journal.begin("ID_CANARY", "login", &["login"]);
        let mut attempt = Attempt::new(Signer::test_child(&mut cmd).unwrap(), Mock);
        let start = Instant::now();
        let settled = loop {
            if let Some(s) = attempt.poll() { break s; }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        };
        if let Settlement::Failed(f) = settled {
            journal.note_login_failure("ID_CANARY", f.diagnostic(), attempt.last_frame());
        }
        // The successful response stands in for account verification, not a real login.
        assert_eq!(settled == Settlement::TransportComplete, mode == "complete");
        journal.observe(&json!({"kind":"response","id":"ID_CANARY","ok":settled==Settlement::TransportComplete}));
        let dir = tempfile::tempdir().unwrap();
        let result = report(dir.path(), &state(), &journal, None).unwrap();
        assert!(result.contains(expected), "{mode}");
        assert!(!result.contains("CANARY") && !result.contains("login.live.com"));
    }
}

#[test]
fn diagnostics_interleaved_operations_keep_their_own_first_failure() {
    use failure::Stage;
    use std::os::unix::process::ExitStatusExt;
    let journal = Journal::default();
    for (id, method) in [("a_CANARY", "launch-game"), ("b_CANARY", "component-updates-apply"),
        ("c_CANARY", "launch-game"), ("d_CANARY", "runtime-family-check")] {
        journal.begin(id, method, &[method]);
    }
    let launch = journal.operation("c_CANARY");
    std::thread::scope(|scope| {
        scope.spawn(|| {
            journal.note_error("a_CANARY", &Stage::SocketConnect.with_os(invalid("CANARY"), Some(nix::libc::ECONNREFUSED)));
            journal.note_error("a_CANARY", &Stage::ServiceStart.wrap(invalid("CANARY")));
            journal.observe(&json!({"kind":"response","id":"a_CANARY","ok":false}));
        });
        scope.spawn(|| {
            journal.component_state("b_CANARY", &json!({"items":[
                {"id":"runtime-nexus","outcome":"committed-needs-attention","committed":true,"message":"CANARY"},
                {"id":"CANARY","outcome":"failed-before-commit","committed":false},
                {"id":"backend","outcome":"updated","committed":true}]}));
            journal.observe(&json!({"kind":"response","id":"b_CANARY","ok":true}));
            journal.observe(&json!({"kind":"response","id":"c_CANARY","ok":true}));
            journal.runner_exit(launch, std::process::ExitStatus::from_raw(1 << 8));
        });
    });
    journal.note_error("d_CANARY", &Stage::ComponentHttp(503).wrap(invalid("CANARY")));
    journal.observe(&json!({"kind":"response","id":"d_CANARY","ok":false}));
    let view = journal.read();
    let text = view["content"].as_str().unwrap();
    for expected in ["UTC op=1 launch-game: failed stage=service.ready timeout last=socket-connect os=ECONNREFUSED",
        "op=2 component.plan runtime-standard: committed-needs-attention", "op=2 component-updates-apply: ok",
        "op=3 launch-game: ok", "op=3 runner.exit: nonzero", "op=4 runtime-family-check: failed stage=component.fetch http=503"] {
        assert!(text.contains(expected), "{expected}");
    }
    assert!(!text.contains("CANARY") && !text.contains("service.start") && !text.contains("backend"));
}

#[test]
fn diagnostics_pending_pressure_does_not_clear_other_operations() {
    let journal = Journal::default();
    for i in 0..129 { journal.begin(&i.to_string(), "login", &["login"]); }
    assert_eq!(journal.operation("0"), Some(1));
    assert_eq!(journal.operation("128"), None);
    journal.begin("1", "login", &["login"]);
    assert_eq!(journal.operation("1"), None);
    assert_eq!(journal.read()["truncated"], true);
}
fn state() -> Value {
    json!({"backend":{"available":true,"version":"fixture"},"runtime":{"name":"Standard","installed":true,"commit":"fixture"},"auth":{"username":"PRIVATE_PERSON_CANARY"},"games":[{"id":"fixture-game","title":"Fixture game","storeId":"BASE00000001","installedVersion":"1.0.0.0","installState":"imported"}],"downloads":[],"gameOperation":null})
}
fn profile() -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::Builder::new()
        .prefix("diagnostics-check-")
        .tempdir_in(crate::core::profiles_root())
        .unwrap();
    let profile = root.path().join("service");
    fs::DirBuilder::new().mode(0o700).create(&profile).unwrap();
    (root, profile)
}
fn finish(mut saving: Saving) -> io::Result<Value> {
    saving.0.take().unwrap().join().unwrap()
}
#[test]
fn diagnostics_redacts_known_secret_records_paths_urls_keys_and_tokens() {
    let secret_lines = [
        "Authorization: Bearer BEARER_CANARY",
        "refresh_token=REFRESH_CANARY",
        "Cookie: COOKIE_CANARY",
        "xuid=12345678901234567",
        "hostname=HOST_CANARY",
        "gamertag=TAG_CANARY",
        "NEXUS_INVITE_KEY=INVITATION_CAPABILITY_CANARY",
    ];
    let mut input = secret_lines.join("\n");
    input.push_str("\nsafe status: completed\nhttps://fixture.invalid/signed?private=URL_CANARY\nmailbox MAIL_CANARY@example.invalid\n/home/PATH_CANARY/file /run/user/918273/file\nC:\\Users\\WIN_CANARY\\file\nPRIVATE_PERSON_CANARY\nAAAAAAAA.BBBBBBBBBB.CCCCCCCCCC\n-----BEGIN RSA PRIVATE KEY-----\nKEY_CANARY\n-----END RSA PRIVATE KEY-----\n\x1b[31mred\x1b[0m\0");
    let output = redact(&input, &["PRIVATE_PERSON_CANARY".into()]);
    for secret in [
        "BEARER_CANARY",
        "REFRESH_CANARY",
        "COOKIE_CANARY",
        "12345678901234567",
        "HOST_CANARY",
        "TAG_CANARY",
        "INVITATION_CAPABILITY_CANARY",
        "URL_CANARY",
        "MAIL_CANARY",
        "PATH_CANARY",
        "918273",
        "WIN_CANARY",
        "PRIVATE_PERSON_CANARY",
        "AAAAAAAA.BBBBBBBBBB.CCCCCCCCCC",
        "KEY_CANARY",
    ] {
        assert!(!output.contains(secret), "unredacted fixture: {secret}");
    }
    assert!(output.contains("safe status: completed"));
    assert!(output.contains("red"));
    assert!(!output.contains(['\x1b', '\0']));
}
#[test]
fn diagnostics_log_tail_bounds_do_not_strip_secret_labels_or_mislabel_captured_runtime() {
    let (_root, path) = profile();
    let mut data = state();
    let secret = "BOUNDARY_CANARY";
    let prefix = "Authorization: ";
    let mut logs = vec![format!(
        "{prefix}{}{secret}",
        " ".repeat(8192 - prefix.len() - secret.len())
    )];
    logs.extend((0..7).map(|_| "x".repeat(8192)));
    data["downloads"] = json!([{"title":"Fixture","log":logs}]);
    let digest = "a".repeat(64);
    data["gameOperation"] = json!({"gameId":"fixture-game","runtimeRoot":format!("/private/captured/cachyos/releases/{digest}")});
    let text = report(&path, &data, &Journal::default(), Some("fixture-game")).unwrap();
    assert!(!text.contains(secret));
    assert!(text.contains("Default runtime snapshot: Standard"));
    assert!(text.contains(&format!("Captured runtime build: {digest}")));
    assert!(!text.contains("/private/captured"));
}
#[test]
fn diagnostics_journal_keeps_only_allowlisted_method_outcomes_not_payloads() {
    let journal = Journal::default();
    journal.begin("PRIVATE_REQUEST_CANARY", "get-snapshot", &["get-snapshot"]);
    journal.observe(&json!({"kind":"response","id":"PRIVATE_REQUEST_CANARY","ok":false,"error":{"code":"CODE_CANARY","message":"MESSAGE_CANARY"},"result":{"token":"PAYLOAD_CANARY"}}));
    journal.begin("unknown", "INJECTED_METHOD_CANARY", &["get-snapshot"]);
    journal.observe(&json!({"kind":"response","id":"unknown","ok":true}));
    let text = journal.read()["content"].as_str().unwrap().to_owned();
    assert!(text.contains("get-snapshot: failed"));
    for canary in [
        "PRIVATE_REQUEST_CANARY",
        "CODE_CANARY",
        "MESSAGE_CANARY",
        "PAYLOAD_CANARY",
        "INJECTED_METHOD_CANARY",
    ] {
        assert!(!text.contains(canary));
    }
    let view = journal.read();
    assert_eq!(view["sessionOnly"], true);
    assert_eq!(view["truncated"], false);
}

#[test]
fn diagnostics_login_failure_keeps_only_a_fixed_typed_outcome() {
    use crate::core_auth_protocol::LastFrame;
    let journal = Journal::default();
    journal.begin("PRIVATE_REQUEST_CANARY", "login", &["login"]);
    journal.note_login_failure("PRIVATE_REQUEST_CANARY", "backend-exit:signal", LastFrame::Open);
    journal.note_login_failure("PRIVATE_REQUEST_CANARY", "cleanup", LastFrame::None);
    journal.observe(&json!({"kind":"response","id":"PRIVATE_REQUEST_CANARY","ok":false,
        "error":{"code":"SIGN_IN_INCOMPLETE","message":"MESSAGE_CANARY","retryable":true}}));
    let text = journal.read()["content"].as_str().unwrap().to_owned();
    assert!(text.contains("UTC op=1 login: failed [backend-exit:signal] last=open"));

    journal.begin("RAW_INPUT_CANARY", "login", &["login"]);
    journal.note_login_failure("RAW_INPUT_CANARY", "RAW_OUTCOME_CANARY", LastFrame::None);
    journal.begin("OTHER_METHOD_CANARY", "cancel-login", &["cancel-login"]);
    journal.note_login_failure("OTHER_METHOD_CANARY", "backend-exit:signal", LastFrame::None);
    for id in ["RAW_INPUT_CANARY", "OTHER_METHOD_CANARY"] {
        journal.observe(&json!({"kind":"response","id":id,"ok":false,
            "error":{"code":"CODE_CANARY","message":"MESSAGE_CANARY"}}));
    }
    let text = journal.read()["content"].as_str().unwrap().to_owned();
    let lines = text.lines().collect::<Vec<_>>();
    assert!(lines.iter().any(|line| line.ends_with("login: failed")));
    assert!(lines.iter().any(|line| line.ends_with("cancel-login: failed")));
    for canary in ["RAW_INPUT_CANARY", "RAW_OUTCOME_CANARY", "OTHER_METHOD_CANARY",
        "PRIVATE_REQUEST_CANARY", "CODE_CANARY", "MESSAGE_CANARY"] {
        assert!(!text.contains(canary));
    }
}

#[test]
fn diagnostics_party_events_share_capacity_without_reassigning_pending_operations() {
    let journal = Journal::default();
    journal.begin("private-id", "login", &["login"]);
    for _ in 0..36 {
        journal.party_allocation_failure(crate::core_party_service::AllocationFailure::Timeout);
    }
    assert_eq!(journal.operation("private-id"), Some(1));
    journal.observe(&json!({"kind":"response", "id":"private-id", "ok":true}));
    let view = journal.read();
    let text = view["content"].as_str().unwrap();
    assert_eq!(view["truncated"], true);
    assert_eq!(text.matches("party-allocation: timeout").count(), 35);
    assert!(text.ends_with("UTC op=1 login: ok"));
    assert!(!text.contains("private-id"));
}

#[test]
fn diagnostics_party_allocation_is_readable_as_fixed_codes_in_the_bounded_journal() {
    use crate::core_party_service::AllocationFailure::*;
    let journal = Journal::default();
    for (category, expected) in [(Timeout, "timeout"), (RpcUnconfirmed, "rpc-unconfirmed"),
        (ReplyTooLarge, "reply-too-large"), (ReplyJson, "reply-json"), (ReplyEnvelope, "reply-envelope"),
        (ReplyDocument, "reply-document"), (ReplyMetadata, "reply-metadata"),
        (ReplyTransportEmpty, "reply-transport-empty"), (ReplyTransportField, "reply-transport-field"),
        (TargetMismatch, "target-mismatch"),
        (SelfUnconfirmed, "self-unconfirmed")] {
        journal.party_allocation_failure(category);
        let view = journal.read();
        let last = view["content"].as_str().unwrap().lines().last().unwrap();
        assert_eq!(last.split_once(' ').unwrap().1, format!("party-allocation: {expected}"));
        assert_eq!(view["sessionOnly"], true);
    }
    for _ in 0..36 { journal.party_allocation_failure(Timeout); }
    let view = journal.read();
    assert_eq!(view["truncated"], true);
    assert_eq!(view["content"].as_str().unwrap().lines().count(), 37);
}

#[test]
fn diagnostics_party_relay_answer_records_only_fixed_codes_in_the_session_ring() {
    use crate::core_party_media::RelayAnswerRejection::*;
    let journal = Journal::default();
    for (category, expected) in [(Size, "size"), (Json, "json"), (Type, "type"), (Status, "status"),
        (Description, "sdp"), (CandidateList, "candidate-list"), (Candidate, "candidate"), (CandidateRoute, "candidate-route")] {
        journal.party_relay_answer_rejection(category);
        let view = journal.read();
        assert_eq!(view["content"].as_str().unwrap().lines().last().unwrap().split_once(' ').unwrap().1,
            format!("party-relay-answer: {expected}"));
        assert_eq!(view["sessionOnly"], true);
    }
    for _ in 0..36 { journal.party_relay_answer_rejection(Json); }
    let view = journal.read();
    assert_eq!(view["truncated"], true);
    assert_eq!(view["content"].as_str().unwrap().lines().count(), 37);
}

#[test]
fn diagnostics_ring_still_limits_nonroutine_results() {
    let journal = Journal::default();
    for i in 0..80 {
        let id = i.to_string();
        journal.begin(&id, "update-installed-game", &["update-installed-game"]);
        journal.observe(&json!({"kind":"response","id":id,"ok":true}));
    }
    let view = journal.read();
    assert_eq!(view["sessionOnly"], true);
    assert_eq!(view["truncated"], true);
    assert!(view["content"].as_str().unwrap().lines().count() <= 40);
    assert!(view["content"].as_str().unwrap().len() <= 8192);
}

#[test]
fn diagnostics_summarizes_routine_checks_without_burying_failures_or_exporting_old_versions() {
    let (_root, path) = profile();
    let journal = Journal::default();
    let methods = ["get-snapshot", "backend-refresh", "launch-game", "update-installed-game"];
    let record = |id: &str, method: &str, ok: bool| {
        journal.begin(id, method, &methods);
        journal.observe(&json!({"kind":"response","id":id,"ok":ok,"result":{"backendVersion":"HISTORICAL_BACKEND_CANARY"}}));
    };
    record("1", "launch-game", false);
    record("2", "backend-refresh", false);
    for _ in 0..1537 {
        record("3", "get-snapshot", true);
        record("4", "backend-refresh", true);
    }
    record("5", "update-installed-game", true);
    let view = journal.read();
    assert_eq!(view["truncated"], false);
    let content = view["content"].as_str().unwrap();
    assert_eq!(content.lines().count(), 5);
    assert!(content.contains("get-snapshot: 1537, backend-refresh: 1537"));
    assert!(content.contains("launch-game: failed"));
    assert!(content.contains("backend-refresh: failed"));
    assert!(content.contains("update-installed-game: ok"));
    let mut data = state();
    data["backend"]["version"] = "OLD_BACKEND_CANARY".into();
    data["nativeBackendVersion"] = "0.2.20".into();
    let text = report(&path, &data, &journal, None).unwrap();
    assert_eq!(text.matches("0.2.20").count(), 1);
    assert!(!text.contains("BACKEND_CANARY"));
    assert!(text.contains("launch-game: failed"));
    data["nativeBackendUnavailable"] = true.into();
    let unavailable = report(&path, &data, &journal, None).unwrap();
    assert!(unavailable.contains("Backend: unavailable"));
    assert!(!unavailable.contains("0.2.20"));
}
#[test]
fn diagnostics_preview_is_immutable_private_and_export_token_single_use() {
    let (_root, path) = profile();
    let mut reports = Reports::default();
    let mut data = state();
    data["downloads"] = json!([{"title":"Fixture","status":"failed","log":["Authorization: TOKEN_CANARY","safe failure stage"]}]);
    let before = data.clone();
    let preview = reports
        .create(&path, &data, &Journal::default(), Some("fixture-game"))
        .unwrap();
    assert_eq!(data, before);
    let text = preview["content"].as_str().unwrap();
    assert!(text.contains("Fixture game"));
    assert!(!text.contains("PRIVATE_PERSON_CANARY"));
    assert!(!text.contains("TOKEN_CANARY"));
    assert!(!text.contains(path.to_str().unwrap()));
    let token = preview["exportToken"].as_str().unwrap();
    assert_eq!(token.len(), 36);
    let output = path.join("chosen report.txt");
    let result = finish(reports.save(token, &output).unwrap()).unwrap();
    assert_eq!(result["saved"], true);
    assert_eq!(result["name"], preview["name"]);
    assert_eq!(fs::read_to_string(&output).unwrap(), text);
    assert_eq!(fs::metadata(&output).unwrap().mode() & 0o777, 0o600);
    assert!(reports.save(token, &path.join("replayed.txt")).is_err());
    assert!(!path.join("replayed.txt").exists());
}
#[test]
fn diagnostics_export_never_overwrites_existing_files_or_follows_destination_links() {
    let (_root, path) = profile();
    let mut reports = Reports::default();
    let existing = path.join("existing.txt");
    fs::write(&existing, b"original bytes").unwrap();
    let link = path.join("redirect.txt");
    symlink(&existing, &link).unwrap();
    for destination in [&existing, &link] {
        let preview = reports
            .create(&path, &state(), &Journal::default(), None)
            .unwrap();
        assert!(finish(
            reports
                .save(preview["exportToken"].as_str().unwrap(), destination)
                .unwrap()
        )
        .is_err());
        assert_eq!(fs::read(&existing).unwrap(), b"original bytes");
    }
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
}
#[test]
fn diagnostics_expired_foreign_or_unreviewed_tokens_cannot_create_files() {
    let (_root, path) = profile();
    let mut reports = Reports::default();
    let preview = reports
        .create(&path, &state(), &Journal::default(), None)
        .unwrap();
    let token = preview["exportToken"].as_str().unwrap();
    assert!(reports
        .save("foreign-token", &path.join("foreign.txt"))
        .is_err());
    assert!(reports
        .save(token, &path.join("not-a-report.desktop"))
        .is_err());
    assert_eq!(reports.previews.len(), 1);
    reports.previews[0].expires = Instant::now() - Duration::from_secs(1);
    assert!(reports.save(token, &path.join("expired.txt")).is_err());
    assert!(!path.join("expired.txt").exists());
    assert!(!path.join("foreign.txt").exists());
    assert!(reports
        .create(&path, &state(), &Journal::default(), Some("missing-game"))
        .is_err());
}
#[test]
fn diagnostics_game_log_read_is_current_game_scoped_bounded_and_nofollow() {
    let (_root, path) = profile();
    let runner = tempfile::Builder::new()
        .prefix("runner-")
        .tempdir_in(&path)
        .unwrap();
    let log = runner.path().join("sdk.log");
    let mut data = state();
    data["gameOperation"] = json!({"gameId":"fixture-game","diagnosticsPath":log});
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&log)
        .unwrap();
    file.write_all(&vec![b'A'; LOG_LIMIT as usize + 32])
        .unwrap();
    file.write_all(b"\nsafe final line\n").unwrap();
    drop(file);
    let (tail, truncated) = game_tail(&path, &data, "fixture-game").unwrap();
    assert!(truncated);
    assert_eq!(tail, "safe final line\n");
    assert!(game_tail(&path, &data, "other-game").is_err());
    let outside = path.join("protected.txt");
    fs::write(&outside, b"PROTECTED_CANARY").unwrap();
    let redirected = tempfile::Builder::new()
        .prefix("runner-linked-")
        .tempdir_in(&path)
        .unwrap();
    let linked = redirected.path().join("sdk.log");
    symlink(&outside, &linked).unwrap();
    data["gameOperation"]["diagnosticsPath"] = json!(linked);
    assert!(game_tail(&path, &data, "fixture-game").is_err());
    data["gameOperation"]["diagnosticsPath"] = json!(outside);
    assert!(game_tail(&path, &data, "fixture-game").is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"PROTECTED_CANARY");
}

#[test]
fn edited_report_exports_exact_reviewed_text_once_and_preserves_original_preview(){
 let(_root,path)=profile();let mut reports=Reports::default();let preview=reports.create(&path,&state(),&Journal::default(),None).unwrap();let token=preview["exportToken"].as_str().unwrap();let original=preview["content"].as_str().unwrap().to_owned();let edited="User-reviewed text\nRemoved private lines.\nLiteral <script> is plain text.\n";let target=path.join("reviewed.txt");finish(reports.save_reviewed(token,&target,Some(edited)).unwrap()).unwrap();assert_eq!(fs::read_to_string(&target).unwrap(),edited);assert_eq!(preview["content"],original);assert_eq!(fs::metadata(&target).unwrap().mode()&0o777,0o600);assert!(reports.save_reviewed(token,&path.join("replay.txt"),Some(edited)).is_err());assert!(!path.join("replay.txt").exists());
}
#[test]
fn edited_report_validation_token_and_no_clobber_stay_fail_closed(){
 let(_root,path)=profile();let mut reports=Reports::default();let preview=reports.create(&path,&state(),&Journal::default(),None).unwrap();let token=preview["exportToken"].as_str().unwrap();let target=path.join("never.txt");for invalid in ["".to_owned()," \n".to_owned(),"bad\0text".to_owned(),"x".repeat(REPORT_LIMIT+1)]{assert!(reports.save_reviewed(token,&target,Some(&invalid)).is_err());assert!(!target.exists());}assert!(reports.save_reviewed("foreign",&target,Some("reviewed")).is_err());assert!(!target.exists());fs::write(&target,"ORIGINAL_CANARY").unwrap();assert!(finish(reports.save_reviewed(token,&target,Some("reviewed")).unwrap()).is_err());assert_eq!(fs::read_to_string(&target).unwrap(),"ORIGINAL_CANARY");
}
