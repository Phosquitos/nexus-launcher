use super::*;

const CONKER: &str = "BVFB8CBS75R6";
const KOTOR: &str = "BS8LFD7729CL";

fn proof_from(rows: Vec<Value>, now: DateTime<Utc>) -> LibraryProof {
    let data = json!({"schema":1,"account":"fixture","market":"US","checkedAt":now.to_rfc3339(),"entitlements":rows});
    assert!(Entitlements::parse(&data, "other", "US", now).is_none());
    assert!(Entitlements::parse(&data, "fixture", "PL", now).is_none());
    assert!(Entitlements::parse(&data, "fixture", "US", now + chrono::Duration::seconds(61)).is_none());
    let rights = Entitlements::parse(&data, "fixture", "US", now).unwrap();
    project_library("fixture", "US", &data, &rights, now)
}

fn grant(id: &str, parent: Option<&str>, until: DateTime<Utc>) -> Value {
    json!({"productId":id,"status":"Active","isTrial":false,"sharingSource":"None","special":false,
        "endDate":until.to_rfc3339(),"satisfiedByProductId":parent})
}

#[test]
fn legacy_sources_and_sellable_by_cannot_replace_the_actual_game_row() {
    let now = Utc::now();
    let until = now + chrono::Duration::minutes(1);
    for (id, source) in [(CONKER, "C24MQQS3KPVN"), (KOTOR, "C38H9P83F7TG")] {
        let parent = grant(source, None, until);
        let child = grant(id, Some(source), until);
        let cold = proof_from(vec![parent.clone(), grant("BW4KSMB6Z73C", None, until)], now);
        assert!(!cold.entries.contains_key(id));
        let verified = proof_from(vec![parent.clone(), child.clone()], now);
        assert_eq!(verified.entries[id].0, "owned");
        assert!(!verified.purchased_roots.contains_key(id));
        for rows in [vec![child.clone()], vec![grant(source, None, now), child.clone()],
            vec![parent.clone(), grant(id, Some(""), until)], vec![parent.clone(), child.clone(), child.clone()]] {
            assert!(!proof_from(rows, now).entries.contains_key(id));
        }
        for (field, bad) in [("isTrial", json!(true)), ("status", json!("Revoked")), ("sharingSource", json!("Family"))] {
            let mut invalid = parent.clone();
            invalid[field] = bad;
            assert!(!proof_from(vec![invalid, child.clone()], now).entries.contains_key(id));
        }
    }
}

#[test]
fn fresh_library_checks_are_session_bound_not_cached_rights() {
    let now = Utc::now();
    let until = now + chrono::Duration::minutes(1);
    let proof = proof_from(vec![grant(CONKER, None, until), grant(KOTOR, Some(PLANS[0]), until)], now);
    let mut hints = StoreCandidates::default();
    let requested = [CONKER, KOTOR, "9AAAAAAAAAAA"];
    hints.remember(&proof, "generation", &requested, until);
    assert!(hints.ids.is_empty());
    for _ in 0..2 { hints.remember(&proof, "generation", &requested, now); }
    assert_eq!(hints.ids_for("fixture", "US"), [CONKER]);
    assert!(hints.ids_for("other", "US").is_empty());
    assert!(hints.ids_for("fixture", "CZ").is_empty());
    let scope = Scope::Library(&hints);
    let old = b"  --include-pc-game-pass\n  --product-ids <PRODUCT_IDS>\n";
    let new = b"  --include-pc-game-pass\n  --library-candidates <LIBRARY_CANDIDATES>\n";
    assert_eq!(scope.supported_by(old), Scope::PcGamePass);
    assert_eq!(scope.supported_by(new), scope);
    for (help, readonly, account, market, expected) in [(new.as_slice(), true, "fixture", "US", true),
        (old.as_slice(), true, "fixture", "US", false), (new, false, "fixture", "US", false),
        (new, true, "other", "US", false), (new, true, "fixture", "PL", false)] {
        let mut cmd = std::process::Command::new("unused");
        scope.supported_by(help).append(&mut cmd, readonly, account, market);
        let args = cmd.get_args().collect::<Vec<_>>();
        assert_eq!(args[0], "--include-pc-game-pass");
        assert_eq!(args.iter().any(|id| *id == CONKER), expected);
        assert_eq!(cmd.get_envs().any(|(key, _)| key == "NEXUS_LIBRARY_BINDING"), expected);
    }
    assert!(proof_from(vec![], now).entries.is_empty());
    hints.remember(&proof, "new", &[KOTOR], now);
    assert!(hints.ids.is_empty());
    let ids = (0..40).map(|i| format!("AAA{i:09}")).collect::<Vec<_>>();
    let proof = proof_from(ids.iter().map(|id| grant(id, None, until)).collect(), now);
    hints.remember(&proof, "new", &ids.iter().map(String::as_str).collect::<Vec<_>>(), now);
    assert_eq!(hints.ids.len(), 32);
    assert_eq!(hints.ids[0], ids[39]);
}
