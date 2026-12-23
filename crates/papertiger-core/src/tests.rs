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
    assert_eq!(res2.conflicts[0].field, WorkField::Acceptance);
    assert!(res2.conflicts[0].invalidates_proofs);
    assert_eq!(res2.merged, local_conflict);
    let mut both = base.clone();
    both.acceptance[0].checked = true;
    both.title = "New".into();
    assert_eq!(both.obligation_digest(), base.obligation_digest());
    both.proof.push("report, trace".into());
    let same = reconcile_three_way(&base, &both, &both, "");
    assert!(
        same.changed_locally
            && same.changed_remotely
            && same.conflicts.is_empty()
            && !same.acceptance_changed
    );
    assert_ne!(base.obligation_digest(), both.obligation_digest());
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
    assert_eq!(parsed.verification, contract.verification);
    assert_eq!(parsed.analysis.dialect, BodyDialect::Plain);
    let mut invalid = contract.clone();
    invalid.verification[0].check = "Proof: ambiguous".into();
    assert!(render_github_markdown(&invalid).is_err());
    let mut invalid = contract.clone();
    invalid
        .outcome
        .push_str("\n\n## Acceptance\n\n- [ ] injected");
    assert!(render_github_markdown(&invalid).is_err());
    let mut invalid = contract;
    invalid.acceptance[0].text.push_str("\n- [x] additional");
    assert!(render_github_markdown(&invalid).is_err());

    let unstructured = parse_github_markdown("Maya rewrote the issue completely in free prose.");
    assert!(!unstructured.structured_complete);
    assert_eq!(
        unstructured.outcome,
        "Maya rewrote the issue completely in free prose."
    );
}

#[test]
fn plain_parser_refuses_unknown_duplicate_mixed_and_fenced_headings() {
    let canonical = "## Outcome\n\nShip café ☕.\n";
    assert!(parse_github_markdown(canonical).analysis.round_trips);
    for body in [
        format!("preamble\n{canonical}"),
        format!("{canonical}\n## Notes\n\nDo not discard.\n"),
        format!("{canonical}\n{canonical}"),
        format!("{canonical}\n### What\n\nNative\n"),
        format!("{canonical}\n## Acceptance\n\n- [ ] one\n  continuation\n"),
        format!("{canonical}\n## Scope\n\n- `broken\n"),
        format!("{canonical}\n## Verification\n\n- Proof: one\n- command\n"),
        format!("{canonical}<!--\n## Acceptance\n-->\n"),
        format!("{canonical}<!-- hidden"),
        format!("{canonical}```\nno end\n"),
        format!("````\n```\n{canonical}````\n"),
        format!("~~~md\n{canonical}~~~\n"),
        canonical.replace('\n', "\r\n"),
        canonical.trim_end().into(),
        "## Outcome\n\n\n".into(),
    ] {
        let parsed = parse_github_markdown(&body);
        assert!(!parsed.structured_complete, "{body:?}");
        assert!(!parsed.analysis.round_trips);
        assert_eq!(parsed.outcome, body);
        assert_eq!(parsed.analysis.unknown_ranges, [(0, body.len())]);
    }
}

#[test]
fn redtape_hand_and_form_preserve_gherkin_scope_exit_and_comments() {
    for (heading, dialect, fence) in [
        ("##", BodyDialect::RedtapeHand, "```"),
        ("###", BodyDialect::RedtapeForm, "~~~~"),
    ] {
        let acceptance = format!(
            "{fence}gherkin\r\nGiven a café\r\nWhen opened\r\nThen focus returns\r\n_Rules out:_ stale focus\r\n## Not a heading\r\n{fence}\r\n"
        );
        let body = format!(
            "<!-- template\r\n## What\r\n-->\r\n{heading} What\r\n\r\nRestore focus\r\n{heading} Scope\r\n- **Where:** `src/a.rs`, `src/b.rs`\r\n- **Creates**: `tests/focus.rs`\r\n- **Out of scope:** No changes to tabs.\r\n{heading} Needs\r\n- org/repo#12\r\n{heading} Acceptance\r\n{acceptance}{heading} Spec\r\nspec/focus\r\n{heading} Attribution\r\nteam\r\n{heading} Done-check\r\n{fence}sh\r\nexample check\r\n{fence}\r\nExit 2, matching `ok.*`.\r\n"
        );
        let parsed = parse_github_markdown(&body);
        assert!(!parsed.structured_complete);
        assert_eq!(parsed.analysis.dialect, dialect);
        assert_eq!(parsed.outcome, "Restore focus");
        assert_eq!(parsed.scope, ["src/a.rs", "src/b.rs"]);
        assert_eq!(parsed.analysis.creates, ["tests/focus.rs"]);
        assert_eq!(parsed.analysis.exclusions, ["No changes to tabs."]);
        assert_eq!(parsed.analysis.acceptance_blocks, [acceptance]);
        assert_eq!(parsed.analysis.needs, ["- org/repo#12"]);
        assert_eq!(parsed.analysis.spec.as_deref(), Some("spec/focus"));
        assert_eq!(parsed.analysis.attribution.as_deref(), Some("team"));
        let (start, end) = parsed.analysis.unknown_ranges[0];
        assert!(body[start..end].starts_with("<!-- template"));
        assert_eq!(
            parsed.analysis.done_check,
            Some(DoneCheck {
                command: "example check".into(),
                exit: Some(2),
                match_text: Some("ok.*".into()),
                fenced: true
            })
        );
        assert!(parsed.verification.is_empty() && parsed.proof.is_empty());
    }
    let hand = "## What\nRestore focus\n## Where\n- `ui/`\n## Creates\n- `ui/test`\n## Out of scope\nTabs\n## Acceptance\nGiven a panel\nWhen dismissed\nThen focus returns\nRules out: focus loss\n## Done-check\nexample check\n";
    let parsed = parse_github_markdown(hand);
    assert_eq!(parsed.scope, ["ui/"]);
    assert_eq!(parsed.analysis.creates, ["ui/test"]);
    assert!(parsed.analysis.acceptance_blocks[0].contains("Rules out"));
    assert_eq!(parsed.analysis.done_check.unwrap().exit, None);
    for invalid in [
        "Exit 999",
        "Exit 0\nExit 1",
        "## Done-check\nother",
        "```sh\nmissing end",
        "```sh\na\n```\n```sh\nb\n```",
    ] {
        let parsed = parse_github_markdown(&format!("{hand}{invalid}"));
        assert!(parsed.analysis.done_check.is_none());
        assert_eq!(parsed.analysis.dialect, BodyDialect::Ambiguous);
    }
    let none_needs =
        "## What\nFix parser\n## Needs\n\nnone\n\n## Done-check\n```sh\ncargo test\n```\nExit 0.\n";
    let parsed_none = parse_github_markdown(none_needs);
    assert!(parsed_none.analysis.needs.is_empty());
}

#[test]
fn redtape_rv1_renderer_and_comment_folds_are_lossless_and_deterministic() {
    let contract = WorkContract {
        schema: crate::work::WORK_CONTRACT_SCHEMA.into(),
        uid: "01900000-0000-7000-8000-000000000001".into(),
        title: "Harden Redtape pin parser".into(),
        kind: TaskKind::Feature,
        outcome: "Reject edited pins before batch composition.".into(),
        acceptance: vec![AcceptanceCriterion {
            text: "An edited pin fails validation.".into(),
            checked: false,
        }],
        scope: vec!["stack/redtape/scripts/issue-pin.mjs".into()],
        verification: vec![VerificationSpec {
            check: "bun test stack/redtape/scripts/issue-pin.test.mjs".into(),
        }],
        proof: vec![],
        parent_uid: None,
        needs_uids: vec![],
    };
    let md = render_redtape_rv1_markdown(&contract).unwrap();
    assert!(md.contains("> **Task:** `harden-redtape-pin-parser`"));
    assert!(md.contains(
        "> **Model:** `t2` · **Settlement:** `agent` · **Size:** `S` · **Proof:** `unit test`"
    ));
    assert!(md.contains("> **Needs:** none"));
    assert!(md.contains("## What\n\nReject edited pins"));
    assert!(md.contains("## Scope\n\n- **Where** — `stack/redtape/scripts/issue-pin.mjs`"));
    assert!(md.contains("## Done-check\n\n```sh\nbun test stack/redtape/scripts/issue-pin.test.mjs\n```\n\nExit 0.\n"));
    let parsed_rv1 = parse_issue_body(&md, &["task".into()]);
    assert_eq!(parsed_rv1.analysis.dialect, BodyDialect::RedtapeHand);
    assert!(parsed_rv1.analysis.unknown_ranges.is_empty());
    assert_eq!(
        parsed_rv1.scope,
        vec!["stack/redtape/scripts/issue-pin.mjs"]
    );

    let digest = "a".repeat(64);
    let base = "b".repeat(40);
    let comments = vec![
        IssueCommentRecord {
            id: 20,
            author: "alice".into(),
            author_type: Some("User".into()),
            association: "MEMBER".into(),
            created_at: "2026-12-18T10:01:00Z".into(),
            updated_at: "2026-12-18T10:01:00Z".into(),
            body: format!(
                "Pinned.\n\n<!-- btl-pin v1 {{\"task\":\"sdk#issue-42\",\"claim\":10,\"claimer\":\"alice/box\",\"digest\":\"{digest}\",\"base\":\"{base}\",\"replaces\":null}} -->"
            ),
        },
        IssueCommentRecord {
            id: 10,
            author: "alice".into(),
            author_type: Some("User".into()),
            association: "MEMBER".into(),
            created_at: "2026-12-18T10:00:00Z".into(),
            updated_at: "2026-12-18T10:00:00Z".into(),
            body: "Claiming.\n\n<!-- btl-claim v1 {\"op\":\"claim\",\"task\":\"42\",\"claimer\":\"alice/box\"} -->".into(),
        },
        IssueCommentRecord {
            id: 15,
            author: "mallory".into(),
            author_type: Some("User".into()),
            association: "MEMBER".into(),
            created_at: "2026-12-18T10:00:30Z".into(),
            updated_at: "2026-12-18T10:00:30Z".into(),
            body: "Spoof release.\n\n<!-- btl-claim v1 {\"op\":\"release\",\"task\":\"42\",\"claimer\":\"alice/box\",\"of\":10} -->".into(),
        },
        IssueCommentRecord {
            id: 30,
            author: "github-actions[bot]".into(),
            author_type: Some("Bot".into()),
            association: "NONE".into(),
            created_at: "2026-12-18T11:00:00Z".into(),
            updated_at: "2026-12-18T11:00:00Z".into(),
            body: format!(
                "Closed by its CI receipt:\n\n```json\n{{\"issue\":42,\"sha\":\"{base}\",\"digest\":\"{digest}\",\"passed\":true}}\n```"
            ),
        },
    ];
    let fold = fold_redtape_claims(42, &comments, &[]);
    let holder = fold
        .holder
        .expect("mallory spoof release must not drop alice claim");
    assert_eq!(holder.comment_id, 10);
    assert_eq!(holder.author, "alice");
    let pin =
        fold_redtape_pin("sdk#issue-42", &digest, &holder, &comments, &[]).expect("valid pin");
    assert_eq!(pin.comment_id, 20);
    let receipt = fold_redtape_receipt(42, &comments, &[]).expect("valid bot receipt");
    assert!(receipt.passed);
    assert_eq!(receipt.sha, base);

    let payload = OutboxPayload::CreateIssue {
        repo: RepoRef {
            id: 1,
            full_name: "org/repo".into(),
        },
        title: "Title".into(),
        body: md,
        labels: vec!["task".into()],
    };
    let (_, bytes) = payload.request().unwrap();
    let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(val["labels"], serde_json::json!(["task"]));
}

#[test]
fn pack_requires_marker_and_label_not_btl_handle() {
    let labels = ["task-pack".into()];
    let marker = "<!-- task-pack example.v1#first-Step digest=1ac -->";
    assert_eq!(
        parse_issue_body(marker, &labels).analysis.dialect,
        BodyDialect::GeneratedPack
    );
    assert_ne!(
        parse_github_markdown(marker).analysis.dialect,
        BodyDialect::GeneratedPack
    );
    for body in [
        "<!-- btl-handle example -->".into(),
        marker.replace("1ac", "1AC"),
        marker.replace("#first", "#First"),
        format!("```\n{marker}\n```"),
        String::new(),
        format!("{marker}{marker}"),
    ] {
        assert_ne!(
            parse_issue_body(&body, &labels).analysis.dialect,
            BodyDialect::GeneratedPack
        );
    }
}
#[test]
fn privacy_covers_unc_temp_drives_home_mount_uuid_and_session_forms() {
    for bad in [
        r"\\server\share",
        "//host/share",
        "x=/tmp/secret",
        "`/var/folders/x`",
        "(/f/work)",
        "[a](file:///Users/u)",
        "~\\x",
        "\u{2603}_g-19_",
        "F%2d123",
        "papertiger://local",
        "--session sample",
        "CODEX_THREAD_ID=sample",
        "cursor:sample",
        "0123456789abcdef0123456789abcdef",
    ] {
        assert!(find_leak(bad).is_some(), "{bad}");
        assert!(
            !require_leak_free("text", bad)
                .unwrap_err()
                .to_string()
                .contains(bad)
        );
    }
    for good in [
        "https://github.com/a/repo/issues/1",
        "RFC-123 src/x.rs #3",
        &"a".repeat(40),
        &"9".repeat(64),
    ] {
        assert!(find_leak(good).is_none(), "{good}");
    }
    for bad in ["/src", "a//b", "dir/../x", "dir/%2e%2e/x", "*.rs"] {
        assert!(privacy::validate_scope(bad).is_err());
    }
}

#[test]
fn done_check_digest_normalizes_crlf_whitespace_and_preserves_rv1_callouts() {
    let lf = "> **Task:** `align-digest`\n> **Spec:** `spec/redtape.yaml`\n> **Priority:** `prio:p1`\n> **Model:** `t2` · **Settlement:** `agent` · **Size:** `S`\n> **Needs:** none\n\n## What\n\nAlign digest computation.\n\n## Done-check\n\n```sh\n  cargo test --workspace\n  git diff --check  \n```\n\nExit 0.\n";
    let crlf_h3 = "### What\r\n\r\nAlign digest computation.\r\n\r\n### Done-check\r\n\r\n```sh\r\n  cargo test --workspace\r\n  git diff --check  \r\n```\r\n\r\nExit 0.\r\n";

    let expected =
        sha256_hex(b"```sh\n  cargo test --workspace\n  git diff --check  \n```\n\nExit 0.");
    assert_eq!(done_check_digest(lf).as_deref(), Some(expected.as_str()));
    assert_eq!(
        done_check_digest(crlf_h3).as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(
        done_check_command_digest(
            " \r\n```sh\r\n  cargo test --workspace\r\n  git diff --check  \r\n```\r\n\r\nExit 0.\r\n "
        ),
        expected
    );

    // Tilde fence, lowercase heading, duplicate, or unclosed Done-check fails closed to None (matching task-contract.mjs).
    assert!(done_check_digest("## Done-check\n~~~sh\ntrue\n~~~\n").is_none());
    assert!(done_check_digest("## done-check\n```sh\ntrue\n```\n").is_none());
    assert!(
        done_check_digest("## Done-check\n```sh\ntrue\n```\n## Done-check\n```sh\ntrue\n```")
            .is_none()
    );
    assert!(done_check_digest("## Done-check\n```sh\ntrue\n").is_none());
    assert!(done_check_digest("## Outcome\n\nNo done check here.\n").is_none());

    // Optional RV1 callout fields Spec, Priority, Settlement are preserved cleanly.
    let parsed = parse_issue_body(lf, &["task".into()]);
    assert_eq!(parsed.analysis.dialect, BodyDialect::RedtapeHand);
    assert!(parsed.analysis.unknown_ranges.is_empty());
    assert_eq!(parsed.analysis.spec.as_deref(), Some("spec/redtape.yaml"));
    assert_eq!(parsed.analysis.priority.as_deref(), Some("prio:p1"));
    assert_eq!(parsed.analysis.settlement.as_deref(), Some("agent"));
}

#[test]
fn redtape_fold_supports_replaces_pin_chains_and_task_digest_receipts() {
    let old_digest = "1".repeat(64);
    let mid_digest = "2".repeat(64);
    let new_digest = "3".repeat(64);
    let base = "b".repeat(40);
    let holder = ClaimHolder {
        claimer: "alice/box".into(),
        author: "alice".into(),
        comment_id: 10,
        last_activity: "2026-12-18T10:00:00Z".into(),
    };
    let mk_pin = |id: i64, digest: &str, replaces: Option<i64>, edited: bool| IssueCommentRecord {
        id,
        author: "alice".into(),
        author_type: Some("User".into()),
        association: "MEMBER".into(),
        created_at: "2026-12-18T10:01:00Z".into(),
        updated_at: if edited {
            "2026-12-18T10:02:00Z".into()
        } else {
            "2026-12-18T10:01:00Z".into()
        },
        body: format!(
            "Pin.\n\n<!-- btl-pin v1 {{\"task\":\"sdk#issue-42\",\"claim\":10,\"claimer\":\"alice/box\",\"digest\":\"{digest}\",\"base\":\"{base}\",\"replaces\":{}}} -->",
            replaces
                .map(|r| r.to_string())
                .unwrap_or_else(|| "null".into())
        ),
    };

    // Valid 3-link linear replaces chain: 20 -> 25 -> 30
    let chain = vec![
        mk_pin(25, &mid_digest, Some(20), false),
        mk_pin(20, &old_digest, None, false),
        mk_pin(30, &new_digest, Some(25), false),
    ];
    let head = fold_redtape_pin("sdk#issue-42", &new_digest, &holder, &chain, &[])
        .expect("linear replaces chain must resolve");
    assert_eq!(head.comment_id, 30);
    assert_eq!(head.replaces, Some(25));
    assert_eq!(head.digest, new_digest);

    // Forked chain (two pins replacing 20) fails closed.
    let forked = vec![
        mk_pin(20, &old_digest, None, false),
        mk_pin(25, &mid_digest, Some(20), false),
        mk_pin(30, &new_digest, Some(20), false),
    ];
    assert!(fold_redtape_pin("sdk#issue-42", &new_digest, &holder, &forked, &[]).is_none());

    // Unchained duplicate pin (two replaces: null) fails closed.
    let unchained = vec![
        mk_pin(20, &old_digest, None, false),
        mk_pin(25, &new_digest, None, false),
    ];
    assert!(fold_redtape_pin("sdk#issue-42", &new_digest, &holder, &unchained, &[]).is_none());

    // Edited earlier pin in chain fails closed.
    let edited_chain = vec![
        mk_pin(20, &old_digest, None, true),
        mk_pin(25, &new_digest, Some(20), false),
    ];
    assert!(fold_redtape_pin("sdk#issue-42", &new_digest, &holder, &edited_chain, &[]).is_none());

    // Task-Digest trailer receipt and fail marker receipt from github-actions[bot]
    let fail_marker = IssueCommentRecord {
        id: 40,
        author: "github-actions[bot]".into(),
        author_type: Some("Bot".into()),
        association: "NONE".into(),
        created_at: "2026-12-18T11:00:00Z".into(),
        updated_at: "2026-12-18T11:00:00Z".into(),
        body: format!(
            "Failed on {base}.\n\n<!-- task-receipt-fail v1 {{\"issue\":42,\"sha\":\"{base}\",\"digest\":\"{new_digest}\"}} -->"
        ),
    };
    let failed = fold_redtape_receipt(42, std::slice::from_ref(&fail_marker), &[])
        .expect("fail marker receipt must parse");
    assert!(!failed.passed);
    assert!(failed.matches_digest(&new_digest));

    let trailer_receipt = IssueCommentRecord {
        id: 45,
        author: "github-actions[bot]".into(),
        author_type: Some("Bot".into()),
        association: "NONE".into(),
        created_at: "2026-12-18T11:10:00Z".into(),
        updated_at: "2026-12-18T11:10:00Z".into(),
        body: format!("Task: #42\nTask-Digest: {new_digest}\nCommit: {base}\nStatus: passed\n"),
    };
    let untrusted_user = IssueCommentRecord {
        id: 50,
        author: "random-user".into(),
        author_type: Some("User".into()),
        association: "NONE".into(),
        created_at: "2026-12-18T11:20:00Z".into(),
        updated_at: "2026-12-18T11:20:00Z".into(),
        body: format!("Task: #42\nTask-Digest: {old_digest}\nCommit: {base}\nStatus: failed\n"),
    };
    let receipt = fold_redtape_receipt(42, &[fail_marker, trailer_receipt, untrusted_user], &[])
        .expect("trailer receipt must parse and ignore untrusted user");
    assert!(receipt.passed);
    assert_eq!(receipt.comment_id, 45);
    assert_eq!(receipt.task_digest.as_deref(), Some(new_digest.as_str()));
    assert!(receipt.matches_digest(&new_digest));
}

#[test]
fn tolerant_result_block_and_task_digest_extractors_handle_agent_variations() {
    let digest = "a".repeat(64);
    let head = "d".repeat(40);
    let text = format!(
        "Prompt template:\nRESULT\nstatus: ok|blocked\ntask-digest: <64-hex>\nEND RESULT\n\nFinal run:\r\n```text\r\n**RESULT**\r\n- **Status:** `ok`\r\n- Task: #42\r\n- Task_Digest: `{}`\r\n- Head: {head}\r\n- Checks: cargo test => pass\r\n- PR: https://github.com/org/repo/pull/99\r\n- Gaps: none\r\n**END RESULT**\r\n```\r\n\r\nTask-Digest: {digest}\r\n",
        digest.to_uppercase()
    );
    let blocks = parse_result_blocks(&text);
    assert_eq!(blocks.len(), 2);
    let last = parse_result_block(&text).expect("last block");
    assert_eq!(last.status.as_deref(), Some("ok"));
    assert_eq!(last.task.as_deref(), Some("#42"));
    assert_eq!(last.task_digest.as_deref(), Some(digest.as_str()));
    assert_eq!(last.head.as_deref(), Some(head.as_str()));
    assert_eq!(last.checks, vec!["cargo test => pass"]);
    assert_eq!(
        last.pr.as_deref(),
        Some("https://github.com/org/repo/pull/99")
    );
    assert_eq!(last.gaps.as_deref(), Some("none"));

    let trailers = extract_task_digests(&text);
    assert_eq!(trailers.len(), 1);
    assert!(trailers[0].valid);
    assert_eq!(trailers[0].digest, digest);
    assert!(trailers[0].task_ref.is_none());

    let scoped = extract_task_digests(&format!(
        "Task-Digest: #42 {digest}\nTask-Digest: bad-digest\n<!-- Task-Digest: {} -->\n",
        "c".repeat(64)
    ));
    assert_eq!(scoped.len(), 2);
    assert_eq!(scoped[0].task_ref.as_deref(), Some("#42"));
    assert!(scoped[0].valid);
    assert!(!scoped[1].valid);
}
