use super::*;

#[test]
fn sha256_matches_nist_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    // Multi-block streaming check
    let mut h = Sha256::new();
    for chunk in b"The quick brown fox jumps over the lazy dog".chunks(7) {
        h.update(chunk);
    }
    assert_eq!(
        h.finalize_hex(),
        "d7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592"
    );
}

#[test]
fn rfc3339_roundtrips_and_offsets() {
    let ts = parse_rfc3339("2026-12-12T20:38:37.123Z").unwrap();
    assert_eq!(ts.to_canonical_utc_millis(), "2026-12-12T20:38:37.123Z");

    let offset = parse_rfc3339("2026-12-12T21:38:37.123+01:00").unwrap();
    assert_eq!(offset.unix_millis, ts.unix_millis);

    assert!(parse_rfc3339("2026-02-29T00:00:00Z").is_err());
    assert!(parse_rfc3339("2024-02-29T00:00:00Z").is_ok());
    assert!(parse_rfc3339("2026-12-12T20:38:37").is_err());
}

#[test]
fn uuidv7_has_valid_version_and_variant() {
    let uid = build_uuid_v7(1_765_571_917_000, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]).unwrap();
    validate_uuid_v7(&uid).unwrap();
    assert_eq!(&uid[14..15], "7");
    assert!("89ab".contains(&uid[19..20]));
}

#[test]
fn engineering_tokenizer_splits_paths_camel_and_snake_without_stemming_hex() {
    let toks = tokenize_engineering("src/read_model.rs::ResidentBrain deadbeef1234");
    assert!(toks.contains(&"src/read_model.rs::residentbrain".to_owned()));
    assert!(toks.contains(&"read_model.rs".to_owned()));
    assert!(toks.contains(&"read".to_owned()));
    assert!(toks.contains(&"model".to_owned()));
    assert!(toks.contains(&"resident".to_owned()));
    assert!(toks.contains(&"brain".to_owned()));
    assert!(toks.contains(&"deadbeef1234".to_owned()));
    assert_eq!(classify_query("F-441"), QueryClass::TaskHandle(441));
    assert_eq!(
        classify_query("9ac841ef0"),
        QueryClass::CommitPrefix("9ac841ef0".to_owned())
    );
}

#[test]
fn leak_guard_blocks_handles_paths_and_uuids_but_allows_clean_prose() {
    assert_eq!(
        find_leak("Follow up F-924 soon").unwrap().class,
        LeakClass::Handle
    );
    assert_eq!(
        find_leak("Open F:/AI/papertiger/src/lib.rs").unwrap().class,
        LeakClass::LocalPath
    );
    assert_eq!(
        find_leak("session 0190c3a2-7b1e-7c4d-9f00-123456789abc")
            .unwrap()
            .class,
        LeakClass::Uuid
    );
    assert!(find_leak("Fix src/lib.rs per issue #42 and RFC-9562").is_none());
}

#[test]
fn three_way_reconciliation_merges_disjoint_and_surfaces_conflicts() {
    let base = WorkContract {
        schema: work::WORK_CONTRACT_SCHEMA.into(),
        uid: "019b3f05-4d70-7add-9233-b44d1788d777".into(),
        title: "Restore focus".into(),
        kind: TaskKind::Change,
        outcome: "Return focus to opener.".into(),
        acceptance: vec![AcceptanceCriterion {
            text: "Closing restores focus.".into(),
            checked: false,
        }],
        scope: vec!["src/profile/".into()],
        verification: vec![VerificationSpec {
            check: "profile-focus".into(),
        }],
        proof: vec!["desktop".into()],
        parent_uid: None,
        needs_uids: vec![],
    };

    // Disjoint: local updates scope, remote updates acceptance -> clean merge!
    let mut local = base.clone();
    local.scope.push("src/modal/".into());
    let mut remote = base.clone();
    remote.acceptance.push(AcceptanceCriterion {
        text: "Screen reader announces opener.".into(),
        checked: false,
    });
    let res = reconcile_three_way(&base, &local, &remote, "2026-12-12T20:00:00.000Z");
    assert!(res.conflicts.is_empty());
    assert!(res.changed_locally && res.changed_remotely && res.acceptance_changed);
    assert_eq!(res.merged.scope.len(), 2);
    assert_eq!(res.merged.acceptance.len(), 2);

    // Concurrent edit to same acceptance -> explicit conflict object!
    let mut local_conflict = base.clone();
    local_conflict.acceptance[0].text = "Closing restores focus to last active control.".into();
    let res2 = reconcile_three_way(&base, &local_conflict, &remote, "2026-12-12T20:00:00.000Z");
    assert_eq!(res2.conflicts.len(), 1);
    assert_eq!(res2.conflicts[0].field, "acceptance");
    assert!(res2.conflicts[0].invalidates_proofs);
}

#[test]
fn github_markdown_roundtrips_and_detects_unstructured_human_edits() {
    let contract = WorkContract {
        schema: work::WORK_CONTRACT_SCHEMA.into(),
        uid: "019b3f05-4d70-7add-9233-b44d1788d777".into(),
        title: "Restore focus".into(),
        kind: TaskKind::Change,
        outcome: "Return focus to opener.".into(),
        acceptance: vec![
            AcceptanceCriterion {
                text: "Desktop works".into(),
                checked: true,
            },
            AcceptanceCriterion {
                text: "Mobile works".into(),
                checked: false,
            },
        ],
        scope: vec!["src/profile/".into()],
        verification: vec![VerificationSpec {
            check: "cargo test".into(),
        }],
        proof: vec!["mobile-390".into()],
        parent_uid: None,
        needs_uids: vec![],
    };
    let md = render_github_markdown(&contract).unwrap();
    assert!(!md.contains("papertiger"));
    let parsed = parse_github_markdown(&md);
    assert!(parsed.structured_complete);
    assert_eq!(parsed.outcome, "Return focus to opener.");
    assert_eq!(parsed.acceptance.len(), 2);
    assert!(parsed.acceptance[0].checked);
    assert_eq!(parsed.scope, vec!["src/profile/"]);
    assert_eq!(parsed.proof, vec!["mobile-390"]);

    let unstructured = parse_github_markdown("Maya rewrote the issue completely in free prose.");
    assert!(!unstructured.structured_complete);
    assert_eq!(
        unstructured.outcome,
        "Maya rewrote the issue completely in free prose."
    );
}
