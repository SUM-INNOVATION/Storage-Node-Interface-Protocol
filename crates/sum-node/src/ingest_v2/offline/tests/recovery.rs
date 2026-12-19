//! Audited recovery of stuck journal records: every refusal and every
//! allowed path, and exactly one new signature after a set-aside.

use super::*;

/// A Public preparation whose publication was killed before its
/// registration reached the node: the record exists (nonce 0) and the
/// chain does not know it.
async fn stuck_registration() -> (Arc<World>, PreparedPublic, RecordedTx, tempfile::TempDir) {
    stuck_at(
        Trap::BeforeAccept(JournaledTx::Register),
        JournaledTx::Register,
    )
    .await
}

async fn stuck_at(
    trap: Trap,
    kind: JournaledTx,
) -> (Arc<World>, PreparedPublic, RecordedTx, tempfile::TempDir) {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    assert!(matches!(
        publish(&world, OWNER_SEED, prepared.dir(), Some(trap)).await,
        Run::Killed
    ));
    let rec = recorded(&prepared, kind);
    (world, prepared, rec, tmp)
}

async fn recover(
    world: &Arc<World>,
    dir: &Path,
    kind: JournaledTx,
    witness: Option<&str>,
) -> RecoveryReport {
    world
        .pipeline(OWNER_SEED)
        .recover_prepared(dir, kind, witness)
        .await
        .unwrap()
}

/// The recorded transaction executed and failed in the latest block, with
/// `reason`; `uses_nonce` says whether it advanced the nonce and paid.
fn fail_recorded(
    world: &World,
    rec: &RecordedTx,
    kind: JournaledTx,
    reason: &str,
    uses_nonce: bool,
) {
    if uses_nonce {
        let _ = world.use_nonce(OWNER_SEED);
    }
    let height = world.state().height;
    world.set_status(
        &rec.tx_hash,
        kind,
        TxStatusV2::Failed {
            block_height: Some(height),
            reason: reason.to_string(),
        },
    );
}

fn assert_refused(report: &RecoveryReport, contains: &str) {
    match &report.verdict {
        RecoveryVerdict::Refused { reason } => {
            assert!(reason.contains(contains), "{reason}")
        }
        other => panic!("expected a refusal containing {contains:?}, got {other:?}"),
    }
}

fn set_aside_rule(report: &RecoveryReport) -> (SetAsideRule, Option<u64>) {
    match &report.verdict {
        RecoveryVerdict::SetAside {
            rule,
            replacement_nonce,
            record,
        } => {
            assert!(record.is_file());
            (*rule, *replacement_nonce)
        }
        other => panic!("expected a set-aside, got {other:?}"),
    }
}

// ── Refusals ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_unknown_record_without_a_witness_is_refused() {
    let (world, prepared, rec, _tmp) = stuck_registration().await;
    let report = recover(&world, prepared.dir(), JournaledTx::Register, None).await;
    assert_eq!(report.status, TxStatusV2::Unknown);
    assert_eq!((report.generation, report.nonce), (0, 0));
    assert_eq!(report.tx_hash, rec.tx_hash);
    assert_refused(&report, "unsuccessful lookup");
    assert_eq!(journal_files(prepared.dir()), ["register.json"]);

    // Publication keeps sending the same bytes; nothing new is signed.
    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert!(
        matches!(outcome, IngestOutcome::Activated { .. }),
        "{outcome:?}"
    );
    let sends = world.state().sends_of(JournaledTx::Register);
    assert_eq!(sends, [rec.tx_hex.clone(), rec.tx_hex]);
}

#[tokio::test]
async fn a_pending_or_included_record_is_refused() {
    let (world, prepared, rec, _tmp) = stuck_registration().await;
    let witness = world.use_nonce(OWNER_SEED);
    for status in [
        TxStatusV2::Pending,
        TxStatusV2::Included { block_height: 7 },
    ] {
        world.set_status(&rec.tx_hash, JournaledTx::Register, status.clone());
        // Not even a valid witness sets aside a transaction still settling.
        let report = recover(
            &world,
            prepared.dir(),
            JournaledTx::Register,
            Some(&witness),
        )
        .await;
        assert_refused(&report, "can still finalize");
    }
    assert_eq!(journal_files(prepared.dir()), ["register.json"]);
}

#[tokio::test]
async fn a_failure_above_the_finalized_height_or_in_no_block_is_refused() {
    let (world, prepared, rec, _tmp) = stuck_registration().await;
    let height = world.state().height;
    world.set_status(
        &rec.tx_hash,
        JournaledTx::Register,
        TxStatusV2::Failed {
            block_height: Some(height + 3),
            reason: "RegisterFilePendingV2 validity check failed".into(),
        },
    );
    let report = recover(&world, prepared.dir(), JournaledTx::Register, None).await;
    assert_refused(&report, "above the finalized height");

    world.set_status(
        &rec.tx_hash,
        JournaledTx::Register,
        TxStatusV2::Failed {
            block_height: None,
            reason: "insufficient balance".into(),
        },
    );
    let report = recover(&world, prepared.dir(), JournaledTx::Register, None).await;
    assert_refused(&report, "in no block");
    assert_eq!(journal_files(prepared.dir()), ["register.json"]);
}

#[tokio::test]
async fn a_failure_whose_nonce_moved_without_evidence_is_refused() {
    let (world, prepared, rec, _tmp) = stuck_registration().await;
    // Failed before execution (no fee, nonce unused), then something else
    // used the nonce: nothing on the record shows what.
    let witness = world.use_nonce(OWNER_SEED);
    fail_recorded(
        &world,
        &rec,
        JournaledTx::Register,
        "insufficient balance",
        false,
    );
    let report = recover(&world, prepared.dir(), JournaledTx::Register, None).await;
    assert_refused(&report, "Pass --witness");

    // With the transaction that used it, the record is set aside.
    let report = recover(
        &world,
        prepared.dir(),
        JournaledTx::Register,
        Some(&witness),
    )
    .await;
    assert_eq!(set_aside_rule(&report), (SetAsideRule::Witness, None));
}

#[tokio::test]
async fn a_failure_that_should_have_used_its_nonce_but_did_not_is_refused() {
    let (world, prepared, rec, _tmp) = stuck_registration().await;
    fail_recorded(
        &world,
        &rec,
        JournaledTx::Register,
        "RegisterFilePendingV2 validity check failed",
        false,
    );
    let report = recover(&world, prepared.dir(), JournaledTx::Register, None).await;
    assert_refused(&report, "disagree");
    assert_eq!(journal_files(prepared.dir()), ["register.json"]);
}

#[tokio::test]
async fn an_invalid_witness_is_refused() {
    let (world, prepared, rec, _tmp) = stuck_registration().await;
    let refused_with = |witness: String, contains: &'static str| {
        let world = world.clone();
        let dir = prepared.dir().to_path_buf();
        async move {
            let report = recover(&world, &dir, JournaledTx::Register, Some(&witness)).await;
            assert_refused(&report, contains);
        }
    };

    refused_with(rec.tx_hash.clone(), "the recorded transaction itself").await;
    refused_with(
        format!("0x{}", "ab".repeat(32)),
        "does not know the witness",
    )
    .await;

    // Another account's transaction.
    let other = world.use_nonce(OTHER_SEED);
    refused_with(other, "not by this account").await;

    // This account's, but not finalized yet.
    let pending = world.use_nonce(OWNER_SEED);
    world.set_status(
        &pending,
        JournaledTx::Register,
        TxStatusV2::Included { block_height: 101 },
    );
    refused_with(pending.clone(), "not Finalized").await;

    // This account's, but for another chain.
    world.state().txs.get_mut(&pending).unwrap().chain_id = CHAIN_ID + 1;
    world.set_status(
        &pending,
        JournaledTx::Register,
        TxStatusV2::Finalized { block_height: 101 },
    );
    refused_with(pending, "for chain").await;
    assert_eq!(journal_files(prepared.dir()), ["register.json"]);
}

#[tokio::test]
async fn a_witness_below_the_recorded_nonce_is_refused() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    // Nonce 0 is used first, so the registration records nonce 1.
    let earlier = world.use_nonce(OWNER_SEED);
    let trap = Trap::BeforeAccept(JournaledTx::Register);
    assert!(matches!(
        publish(&world, OWNER_SEED, prepared.dir(), Some(trap)).await,
        Run::Killed
    ));
    assert_eq!(recorded(&prepared, JournaledTx::Register).nonce, 1);
    let report = recover(
        &world,
        prepared.dir(),
        JournaledTx::Register,
        Some(&earlier),
    )
    .await;
    assert_refused(&report, "below the recorded nonce");
}

#[tokio::test]
async fn recovery_without_a_record_or_by_another_account_is_an_error() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    let err = world
        .pipeline(OWNER_SEED)
        .recover_prepared(prepared.dir(), JournaledTx::Register, None)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("nothing to recover"), "{err:#}");

    let (world, prepared, _rec, _tmp) = stuck_registration().await;
    let err = world
        .pipeline(OTHER_SEED)
        .recover_prepared(prepared.dir(), JournaledTx::Register, None)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("not by this account"),
        "{err:#}"
    );
    assert_eq!(journal_files(prepared.dir()), ["register.json"]);
}

// ── Allowed paths ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_finalized_record_is_adopted_not_replaced() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert!(matches!(outcome, IngestOutcome::Activated { .. }));
    for kind in [JournaledTx::Register, JournaledTx::Activate] {
        let report = recover(&world, prepared.dir(), kind, None).await;
        assert!(
            matches!(report.verdict, RecoveryVerdict::Adopted { .. }),
            "{report:?}"
        );
    }
    assert_eq!(
        journal_files(prepared.dir()),
        ["activate.json", "register.json"]
    );
}

#[tokio::test]
async fn an_unknown_record_with_a_witness_is_set_aside_once() {
    let (world, prepared, rec, _tmp) = stuck_registration().await;
    let witness = world.use_nonce(OWNER_SEED);
    let report = recover(
        &world,
        prepared.dir(),
        JournaledTx::Register,
        Some(&witness),
    )
    .await;
    assert_eq!(set_aside_rule(&report), (SetAsideRule::Witness, None));

    // The record stays; the audit names the evidence.
    assert_eq!(
        journal_files(prepared.dir()),
        ["register.json", "register.set-aside-0.json"]
    );
    assert_eq!(recorded(&prepared, JournaledTx::Register), rec);
    let journal = PublishJournal::open(prepared.dir(), prepared.merkle_root()).unwrap();
    let audit = journal
        .set_aside_of(JournaledTx::Register, 0)
        .unwrap()
        .unwrap();
    assert_eq!(audit.rule, "witness");
    assert_eq!(
        (audit.tx_hash.as_str(), audit.nonce),
        (rec.tx_hash.as_str(), 0)
    );
    assert_eq!(audit.account, l1_address_base58(&addr_of(OWNER_SEED)));
    assert_eq!(audit.chain_id, CHAIN_ID);
    assert_eq!(audit.evidence.account_nonce, 1);
    let w = audit.evidence.witness.as_ref().unwrap();
    assert_eq!((w.tx_hash.as_str(), w.nonce), (witness.as_str(), 0));
    assert_eq!(
        audit.evidence.status,
        serde_json::json!({"kind": "unknown"})
    );

    // Nothing more to recover until a new record is written.
    let err = world
        .pipeline(OWNER_SEED)
        .recover_prepared(prepared.dir(), JournaledTx::Register, Some(&witness))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("generation 1"), "{err:#}");

    // Exactly one new registration, at the current nonce.
    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert!(
        matches!(outcome, IngestOutcome::Activated { .. }),
        "{outcome:?}"
    );
    assert_published_once(&world, &prepared.merkle_root(), "witness", 1);
    let replacement = recorded_in(prepared.dir(), JournaledTx::Register, 1);
    assert_eq!(replacement.nonce, 1);
    assert_ne!(replacement.tx_hash, rec.tx_hash);
    // The old bytes were never executed, and can no longer be.
    assert!(
        world
            .state()
            .executed
            .iter()
            .all(|e| e.kind != JournaledTx::Register || e.nonce == 1)
    );
    // The replacement is the current record now, and it is finalized.
    let report = recover(&world, prepared.dir(), JournaledTx::Register, None).await;
    assert_eq!(report.generation, 1);
    assert!(
        matches!(report.verdict, RecoveryVerdict::Adopted { .. }),
        "{report:?}"
    );
}

#[tokio::test]
async fn a_final_failure_that_used_its_nonce_is_set_aside() {
    let (world, prepared, rec, _tmp) = stuck_registration().await;
    fail_recorded(
        &world,
        &rec,
        JournaledTx::Register,
        "RegisterFilePendingV2 validity check failed",
        true,
    );
    // Publication stops on it.
    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    let IngestOutcome::Failed { source, .. } = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        format!("{source:#}").contains("publish-recover"),
        "{source:#}"
    );

    let report = recover(&world, prepared.dir(), JournaledTx::Register, None).await;
    assert_eq!(
        set_aside_rule(&report),
        (SetAsideRule::FailedConsumedNonce, None)
    );
    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert!(
        matches!(outcome, IngestOutcome::Activated { .. }),
        "{outcome:?}"
    );
    // The failed registration's fee, plus one registration and one
    // activation.
    assert_published_once(&world, &prepared.merkle_root(), "failed", 1);
}

#[tokio::test]
async fn a_final_failure_that_left_its_nonce_unused_pins_the_replacement() {
    let (world, prepared, rec, _tmp) = stuck_registration().await;
    fail_recorded(
        &world,
        &rec,
        JournaledTx::Register,
        "insufficient balance",
        false,
    );
    let report = recover(&world, prepared.dir(), JournaledTx::Register, None).await;
    assert_eq!(
        set_aside_rule(&report),
        (SetAsideRule::FailedSameNonce, Some(0))
    );
    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert!(
        matches!(outcome, IngestOutcome::Activated { .. }),
        "{outcome:?}"
    );
    // Same nonce, so one more base unit of fee: not the failed bytes again.
    assert_published_once_paying(&world, &prepared.merkle_root(), "same nonce", 0, 1);
    let replacement = recorded_in(prepared.dir(), JournaledTx::Register, 1);
    assert_eq!(replacement.nonce, 0);
    assert_ne!(replacement.tx_hash, rec.tx_hash);
}

#[tokio::test]
async fn a_pinned_replacement_is_not_signed_once_the_nonce_moves() {
    let (world, prepared, rec, _tmp) = stuck_registration().await;
    fail_recorded(
        &world,
        &rec,
        JournaledTx::Register,
        "insufficient balance",
        false,
    );
    let report = recover(&world, prepared.dir(), JournaledTx::Register, None).await;
    assert_eq!(
        set_aside_rule(&report),
        (SetAsideRule::FailedSameNonce, Some(0))
    );
    let witness = world.use_nonce(OWNER_SEED);
    let sends = world.state().sends.len();

    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert_eq!(
        outcome.registration_tx(),
        Some(RegistrationTx::NotSent),
        "{outcome:?}"
    );
    let IngestOutcome::Failed { source, .. } = &outcome else {
        unreachable!()
    };
    assert!(format!("{source:#}").contains("same nonce 0"), "{source:#}");
    assert_eq!(world.state().sends.len(), sends, "nothing was sent");
    assert_eq!(
        journal_files(prepared.dir()),
        ["register.json", "register.set-aside-0.json"]
    );
    // Without evidence, the pin stays.
    let report = recover(&world, prepared.dir(), JournaledTx::Register, None).await;
    assert_eq!(report.generation, 0);
    assert_refused(&report, "pass --witness");
    // With the transaction that used the pinned nonce, the pin is lifted
    // (an audited record), and the replacement takes the current nonce.
    let report = recover(
        &world,
        prepared.dir(),
        JournaledTx::Register,
        Some(&witness),
    )
    .await;
    let RecoveryVerdict::PinLifted { record } = &report.verdict else {
        panic!("{report:?}");
    };
    assert!(record.is_file());
    let err = world
        .pipeline(OWNER_SEED)
        .recover_prepared(prepared.dir(), JournaledTx::Register, Some(&witness))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("nothing to recover"), "{err:#}");
    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert!(
        matches!(outcome, IngestOutcome::Activated { .. }),
        "{outcome:?}"
    );
    assert_published_once(&world, &prepared.merkle_root(), "lifted", 1);
    assert_eq!(
        journal_files(prepared.dir()),
        [
            "activate.json",
            "register.1.json",
            "register.json",
            "register.lift-0.json",
            "register.set-aside-0.json"
        ]
    );
    assert_eq!(
        recorded_in(prepared.dir(), JournaledTx::Register, 1).nonce,
        1
    );
}

#[tokio::test]
async fn a_final_failed_activation_that_used_its_nonce_is_set_aside() {
    let (world, prepared, rec, _tmp) = stuck_at(
        Trap::BeforeAccept(JournaledTx::Activate),
        JournaledTx::Activate,
    )
    .await;
    assert_eq!(rec.nonce, 1);
    fail_recorded(
        &world,
        &rec,
        JournaledTx::Activate,
        "ActivateFileV2 validity check failed",
        true,
    );
    // The activation's reason is not the registration's.
    let report = recover(&world, prepared.dir(), JournaledTx::Register, None).await;
    assert!(
        matches!(report.verdict, RecoveryVerdict::Adopted { .. }),
        "{report:?}"
    );
    let report = recover(&world, prepared.dir(), JournaledTx::Activate, None).await;
    assert_eq!(
        set_aside_rule(&report),
        (SetAsideRule::FailedConsumedNonce, None)
    );
    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert!(
        matches!(outcome, IngestOutcome::ResumedActivated { .. }),
        "{outcome:?}"
    );
    assert_published_once(&world, &prepared.merkle_root(), "activation", 1);
    assert_eq!(
        journal_files(prepared.dir()),
        [
            "activate.1.json",
            "activate.json",
            "activate.set-aside-0.json",
            "register.json"
        ]
    );
}

#[tokio::test]
async fn a_set_aside_and_its_replacement_are_each_written_once() {
    let (world, prepared, rec, _tmp) = stuck_registration().await;
    let witness = world.use_nonce(OWNER_SEED);
    recover(
        &world,
        prepared.dir(),
        JournaledTx::Register,
        Some(&witness),
    )
    .await;
    let journal = PublishJournal::open(prepared.dir(), prepared.merkle_root()).unwrap();
    let audit = journal
        .set_aside_of(JournaledTx::Register, 0)
        .unwrap()
        .unwrap();
    // A second set-aside of the same generation is refused: generation 0
    // is no longer the current one.
    let err = journal
        .write_set_aside(JournaledTx::Register, &audit)
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("not the current one"),
        "{err:#}"
    );

    // One record of generation 1; a second is refused.
    let replacement = RecordedTx {
        nonce: 1,
        ..rec.clone()
    };
    journal
        .record(JournaledTx::Register, 1, &replacement)
        .unwrap();
    let err = journal
        .record(JournaledTx::Register, 1, &RecordedTx { nonce: 2, ..rec })
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("recorded a RegisterFilePendingV2 first"),
        "{err:#}"
    );
    assert_eq!(
        journal.recorded(JournaledTx::Register).unwrap(),
        Some(replacement)
    );
}
