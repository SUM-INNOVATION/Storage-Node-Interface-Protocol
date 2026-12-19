//! Audited recovery of a stuck journal record (SNIP #57).
//!
//! Publication stops at a recorded transaction that `Failed`, and keeps
//! waiting on one the chain reports `Unknown`, because signing a new one
//! could pay a second fee or register twice. [`IngestPipeline::recover_prepared`]
//! (`sum-node publish-recover`) is the operator's way past such a record.
//! It reads the chain and allows a new signature only when the recorded
//! transaction's outcome is definitive, or the chain's rules prevent it
//! from executing later. A lookup that does not find the transaction is
//! never enough on its own.
//!
//! ## What the chain enforces (and what this relies on)
//!
//! * A transaction executes only at `nonce == the sender's next nonce`,
//!   and the nonce only grows. Once a finalized block has moved the
//!   account past nonce `n`, no transaction at `n` can ever execute; at
//!   most it is included again as a free `invalid nonce` failure.
//! * `chain_getTransactionStatus` answers `Unknown` both for a transaction
//!   the node never saw and for one its mempool evicted (`Dropped` is
//!   reserved and not emitted). `Unknown` proves nothing.
//! * `Failed { block_height }` is a receipt in that block, and is final
//!   only once the block is at or below the finalized height.
//! * A failure before execution (bad nonce, insufficient balance, fee too
//!   low, a protocol gate) charges no fee and leaves the nonce unused, and
//!   the mempool admits a transaction by hash alone, so such a
//!   transaction's bytes can be sent again and still execute. A storage
//!   operation that fails its validity checks
//!   (`RegisterFilePendingV2 validity check failed`, `ActivateFileV2
//!   validity check failed`) or exceeds the write-set bound has charged
//!   its fee and used its nonce.
//! * The chain has no expiry for transactions.
//!
//! ## Rules
//!
//! The recorded transaction `T` (nonce `n`) of the current generation is
//! classified, in this order:
//!
//! | Evidence | Verdict |
//! |---|---|
//! | `T` is `Finalized` | **Adopted**: it succeeded; nothing is set aside, publish uses it. |
//! | `T` is `Pending` or `Included` | **Refused**: it can still finalize. |
//! | A witness `W` (given by hash): a transaction of this account, not `T`, at nonce `>= n`, `Finalized` | **Set aside**, rule `witness`: nonce `n` is used in finalized history, so `T` can never execute. The replacement takes the current nonce. |
//! | `T` is `Failed` in a finalized block, with a reason that shows it executed after its fee, and the account's nonce is past `n` | **Set aside**, rule `failed_consumed_nonce`: definitive failure that used nonce `n`. The replacement takes the current nonce. |
//! | `T` is `Failed` in a finalized block, and the account's nonce is still `n` | **Set aside**, rule `failed_same_nonce`: definitive failure, but its bytes could still execute at `n`, so the replacement is pinned to nonce `n`: at most one of them can ever execute. |
//! | anything else (`Unknown` without a witness, `Failed` not yet final, `Failed` with the nonce moved by something unproven) | **Refused**. |
//!
//! A set-aside writes `journal/<kind>.set-aside-<generation>.json` (never
//! replaced) with the rule, the evidence and the pinned nonce, and leaves
//! the record itself in place. It allows exactly one new record, the next
//! generation; that one, if it gets stuck too, needs its own recovery. A
//! replacement that would repeat the set-aside transaction's bytes (same
//! nonce, same fee) is signed with one more base unit of fee, so that each
//! generation's status names its own transaction.
//!
//! If a replacement is pinned to a nonce that the account then uses for
//! something else before the replacement is signed, publication refuses;
//! a recovery with a witness for that nonce writes
//! `journal/<kind>.lift-<generation>.json`, after which the replacement
//! takes the current nonce.
//!
//! Nothing is signed or sent by the recovery itself.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use sum_types::rpc_types::TxStatusV2;

use super::{
    JournaledTx, LiftRecord, Prepared, PublishJournal, RecordedTx, SetAsideEvidence,
    WitnessEvidence, status_json,
};
use crate::ingest_v2::{IngestPipeline, PeerResolver, V2IngestNet, V2IngestRpc};

/// Why a record may be set aside: the rule a set-aside record names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetAsideRule {
    /// A finalized, successful transaction of the same account at the
    /// recorded nonce or above shows the nonce is used.
    Witness,
    /// The recorded transaction failed in a finalized block after its fee
    /// was charged, so it used its nonce.
    FailedConsumedNonce,
    /// The recorded transaction failed in a finalized block without using
    /// its nonce; the replacement must take that same nonce.
    FailedSameNonce,
    /// The chain reported the recorded transaction `Dropped` while the
    /// account's nonce was still the recorded one; the replacement takes
    /// that same nonce. Applied by publication itself.
    DroppedSameNonce,
}

impl SetAsideRule {
    /// The rule's name in a set-aside record and in `publish-recover`'s
    /// output.
    pub fn name(self) -> &'static str {
        match self {
            SetAsideRule::Witness => "witness",
            SetAsideRule::FailedConsumedNonce => "failed_consumed_nonce",
            SetAsideRule::FailedSameNonce => "failed_same_nonce",
            SetAsideRule::DroppedSameNonce => "dropped_same_nonce",
        }
    }
}

/// What [`IngestPipeline::recover_prepared`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryVerdict {
    /// The recorded transaction is finalized: it succeeded. Nothing was set
    /// aside; publication continues with it.
    Adopted {
        /// Its block.
        block_height: u64,
    },
    /// The record was set aside; exactly one new transaction may be
    /// signed, by publishing again.
    SetAside {
        /// The rule that allowed it.
        rule: SetAsideRule,
        /// The nonce the new transaction must use (`None`: the account's
        /// current nonce).
        replacement_nonce: Option<u64>,
        /// The set-aside record written.
        record: PathBuf,
    },
    /// The record had been set aside with its replacement pinned to its
    /// nonce, no replacement was recorded yet, and a witness shows that
    /// nonce is used for good: the pin is lifted, and the replacement may
    /// take the account's current nonce.
    PinLifted {
        /// The lift record written.
        record: PathBuf,
    },
    /// Not set aside: the chain does not show the recorded transaction
    /// cannot execute later.
    Refused {
        /// Why, and what would change it.
        reason: String,
    },
}

/// The outcome of [`IngestPipeline::recover_prepared`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    /// The kind of record examined.
    pub kind: JournaledTx,
    /// Its generation (0 for `<kind>.json`).
    pub generation: u32,
    /// The recorded transaction's hash.
    pub tx_hash: String,
    /// The recorded transaction's nonce.
    pub nonce: u64,
    /// The recorded transaction's status, as the chain reported it.
    pub status: TxStatusV2,
    /// The decision.
    pub verdict: RecoveryVerdict,
}

impl<R, N, P> IngestPipeline<R, N, P>
where
    R: V2IngestRpc + 'static,
    N: V2IngestNet + 'static,
    P: PeerResolver + 'static,
{
    /// Audited recovery of the current `kind` record of the prepared
    /// directory `dir` (see the [module docs](self) for the rules). Reads
    /// the chain only; sends nothing and signs nothing.
    ///
    /// `witness` is the hash of a transaction of this account that used
    /// the recorded nonce (or a later one), for a record the chain does not
    /// know. It is checked on chain: sender, chain, nonce, and a
    /// `Finalized` status.
    ///
    /// `Err` means the recovery could not decide (no record, a record this
    /// account did not sign, a failed read): nothing was written. A
    /// refusal is `Ok` with [`RecoveryVerdict::Refused`].
    pub async fn recover_prepared(
        &self,
        dir: &Path,
        kind: JournaledTx,
        witness: Option<&str>,
    ) -> Result<RecoveryReport> {
        let prepared = Prepared::open(dir).context("publish-recover")?;
        if !prepared.dir().join(super::JOURNAL_DIR).is_dir() {
            return Err(anyhow!(
                "publish-recover: {} has no journal; it was never published, and there is \
                 nothing to recover",
                dir.display()
            ));
        }
        let journal = PublishJournal::open(prepared.dir(), prepared.merkle_root())?;
        let generation = journal.generation(kind)?;
        let Some(rec) = journal.read_record(kind, generation)? else {
            return self
                .lift_pin(&journal, kind, generation, witness, dir)
                .await;
        };
        self.check_recorded(&rec, kind, &journal.merkle_root())
            .context("publish-recover")?;

        let status = self
            .rpc
            .get_transaction_status(&rec.tx_hash)
            .await
            .with_context(|| format!("publish-recover: status of {}", rec.tx_hash))?;
        let finalized_height = self
            .rpc
            .chain_get_block_height()
            .await
            .context("publish-recover: finalized height")?
            .height;
        let account_nonce = self
            .rpc
            .get_nonce(&self.my_addr_base58)
            .await
            .context("publish-recover: account nonce")?;
        // A witness matters only for a record that did not succeed and is
        // not still settling.
        let witness = match (witness, &status) {
            (Some(hash), TxStatusV2::Failed { .. } | TxStatusV2::Unknown | TxStatusV2::Dropped) => {
                match self.check_witness(hash, &rec).await? {
                    Ok(w) => Some(w),
                    Err(reason) => {
                        return Ok(report(kind, generation, &rec, status, refused(reason)));
                    }
                }
            }
            _ => None,
        };

        let decision = decide(
            kind,
            &rec,
            &status,
            finalized_height,
            account_nonce,
            witness.is_some(),
        );
        let verdict = match decision {
            Decision::Adopt { block_height } => RecoveryVerdict::Adopted { block_height },
            Decision::Refuse(reason) => refused(reason),
            Decision::SetAside {
                rule,
                replacement_nonce,
            } => {
                let record = self.set_aside_record(
                    kind,
                    generation,
                    &rec,
                    rule,
                    replacement_nonce,
                    SetAsideEvidence {
                        status: status_json(&status),
                        finalized_height,
                        account_nonce,
                        witness,
                    },
                );
                let record = journal.write_set_aside(kind, &record)?;
                RecoveryVerdict::SetAside {
                    rule,
                    replacement_nonce,
                    record,
                }
            }
        };
        Ok(report(kind, generation, &rec, status, verdict))
    }

    /// No record at the current generation `generation`: the latest
    /// set-aside, if its replacement is pinned and not yet signed, can have
    /// its pin lifted given a witness for the pinned nonce.
    async fn lift_pin(
        &self,
        journal: &PublishJournal,
        kind: JournaledTx,
        generation: u32,
        witness: Option<&str>,
        dir: &Path,
    ) -> Result<RecoveryReport> {
        let nothing = || {
            anyhow!(
                "publish-recover: no {} record of generation {generation} in {}; there is \
                 nothing to recover",
                kind.name(),
                dir.display()
            )
        };
        let Some(previous) = generation.checked_sub(1) else {
            return Err(nothing());
        };
        let set_aside = journal.set_aside_of(kind, previous)?.ok_or_else(nothing)?;
        let Some(pinned) = set_aside.replacement_nonce else {
            return Err(nothing());
        };
        if journal.lift_of(kind, previous)?.is_some() {
            return Err(nothing());
        }
        let rec = journal.read_record(kind, previous)?.ok_or_else(nothing)?;
        self.check_recorded(&rec, kind, &journal.merkle_root())
            .context("publish-recover")?;
        let status = self
            .rpc
            .get_transaction_status(&rec.tx_hash)
            .await
            .with_context(|| format!("publish-recover: status of {}", rec.tx_hash))?;
        let verdict = match (&status, witness) {
            (TxStatusV2::Finalized { block_height }, _) => RecoveryVerdict::Adopted {
                block_height: *block_height,
            },
            (TxStatusV2::Pending | TxStatusV2::Included { .. }, _) => refused(format!(
                "the {} set aside at generation {previous} is {status:?}: it can still \
                 finalize. Publish again to wait for it.",
                kind.name()
            )),
            (_, None) => refused(format!(
                "the {} of generation {previous} was set aside with its replacement pinned to \
                 nonce {pinned}, and none was signed yet. Publishing signs it at that nonce. If \
                 the account's nonce has moved past {pinned}, pass --witness with the \
                 transaction that used it.",
                kind.name()
            )),
            (_, Some(hash)) => match self.check_witness(hash, &rec).await? {
                Err(reason) => refused(reason),
                Ok(witness) => {
                    let lift = LiftRecord {
                        kind: kind.name().to_string(),
                        merkle_root: rec.merkle_root.clone(),
                        generation: previous,
                        tx_hash: rec.tx_hash.clone(),
                        pinned_nonce: pinned,
                        account: self.my_addr_base58.clone(),
                        chain_id: self.params.chain_id,
                        status: status_json(&status),
                        witness,
                        decided_at_unix_secs: unix_secs(),
                    };
                    RecoveryVerdict::PinLifted {
                        record: journal.write_lift(kind, &lift)?,
                    }
                }
            },
        };
        Ok(report(kind, previous, &rec, status, verdict))
    }

    /// `Ok(Ok(evidence))` if `hash` is a finalized, successful transaction
    /// of this account on this chain, other than `rec`, at `rec`'s nonce
    /// or above; `Ok(Err(reason))` if it is not; `Err` if a read failed.
    async fn check_witness(
        &self,
        hash: &str,
        rec: &RecordedTx,
    ) -> Result<std::result::Result<WitnessEvidence, String>> {
        let hash = normalize_hash(hash);
        if hash == normalize_hash(&rec.tx_hash) {
            return Ok(Err(format!(
                "the witness {hash} is the recorded transaction itself"
            )));
        }
        let Some(info) = self
            .rpc
            .get_transaction_info(&hash)
            .await
            .with_context(|| format!("publish-recover: get_transaction({hash})"))?
        else {
            return Ok(Err(format!("the chain does not know the witness {hash}")));
        };
        if normalize_hash(&info.hash) != hash {
            return Ok(Err(format!(
                "get_transaction({hash}) answered for {}",
                info.hash
            )));
        }
        if info.from != self.my_addr_base58 {
            return Ok(Err(format!(
                "the witness {hash} was sent by {}, not by this account ({})",
                info.from, self.my_addr_base58
            )));
        }
        if info.chain_id != self.params.chain_id {
            return Ok(Err(format!(
                "the witness {hash} is for chain {}, not {}",
                info.chain_id, self.params.chain_id
            )));
        }
        if info.nonce < rec.nonce {
            return Ok(Err(format!(
                "the witness {hash} has nonce {}, below the recorded nonce {}",
                info.nonce, rec.nonce
            )));
        }
        let status = self
            .rpc
            .get_transaction_status(&hash)
            .await
            .with_context(|| format!("publish-recover: status of the witness {hash}"))?;
        match status {
            TxStatusV2::Finalized { block_height } => Ok(Ok(WitnessEvidence {
                tx_hash: hash,
                nonce: info.nonce,
                block_height,
            })),
            other => Ok(Err(format!(
                "the witness {hash} is {other:?}, not Finalized: only a finalized, successful \
                 transaction shows the nonce is used for good"
            ))),
        }
    }
}

/// What [`decide`] allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Adopt {
        block_height: u64,
    },
    SetAside {
        rule: SetAsideRule,
        replacement_nonce: Option<u64>,
    },
    Refuse(String),
}

/// The rules of the [module docs](self), on what the chain reported:
/// the recorded transaction's `status`, the finalized height, the
/// account's next nonce, and whether a witness was verified.
pub(crate) fn decide(
    kind: JournaledTx,
    rec: &RecordedTx,
    status: &TxStatusV2,
    finalized_height: u64,
    account_nonce: u64,
    witnessed: bool,
) -> Decision {
    let n = rec.nonce;
    match status {
        TxStatusV2::Finalized { block_height } => {
            return Decision::Adopt {
                block_height: *block_height,
            };
        }
        TxStatusV2::Pending | TxStatusV2::Included { .. } => {
            return Decision::Refuse(format!(
                "the recorded transaction is {status:?}: it can still finalize. Publish again to \
                 wait for it."
            ));
        }
        TxStatusV2::Failed { .. } | TxStatusV2::Unknown | TxStatusV2::Dropped => {}
    }
    if witnessed {
        return Decision::SetAside {
            rule: SetAsideRule::Witness,
            replacement_nonce: None,
        };
    }
    match status {
        TxStatusV2::Failed {
            block_height: Some(h),
            reason,
        } if *h <= finalized_height => {
            if used_its_nonce(kind, reason) {
                if account_nonce > n {
                    Decision::SetAside {
                        rule: SetAsideRule::FailedConsumedNonce,
                        replacement_nonce: None,
                    }
                } else {
                    Decision::Refuse(format!(
                        "the recorded transaction failed with {reason:?}, which uses its nonce, \
                         but the account's nonce is still {account_nonce}: the chain's answers \
                         disagree. Nothing was set aside; try again later."
                    ))
                }
            } else if account_nonce == n {
                Decision::SetAside {
                    rule: SetAsideRule::FailedSameNonce,
                    replacement_nonce: Some(n),
                }
            } else {
                Decision::Refuse(format!(
                    "the recorded transaction failed with {reason:?} without using nonce {n}, and \
                     the account's nonce is now {account_nonce}; nothing shows which transaction \
                     used nonce {n}. Pass --witness with that transaction's hash."
                ))
            }
        }
        TxStatusV2::Failed {
            block_height: Some(h),
            ..
        } => Decision::Refuse(format!(
            "the recorded transaction failed in block {h}, above the finalized height \
             {finalized_height}; that failure can still be undone. Try again once block {h} is \
             finalized."
        )),
        TxStatusV2::Failed {
            block_height: None, ..
        } => Decision::Refuse(
            "the chain reports the recorded transaction failed, but in no block; that is not a \
             final outcome"
                .to_string(),
        ),
        TxStatusV2::Dropped => Decision::Refuse(format!(
            "the chain reports the recorded transaction Dropped; its bytes can still be sent \
             and executed while nonce {n} is unused. Publishing again sets it aside and signs at \
             nonce {n} if the account's nonce is still {n} (it is {account_nonce}). If another \
             transaction of this account used nonce {n}, pass --witness with its hash."
        )),
        _ => Decision::Refuse(format!(
            "the chain reports the recorded transaction {status:?}. An unsuccessful lookup does \
             not show it cannot execute later: publishing again sends the same bytes, which \
             execute at most once. If another transaction of this account used nonce {n}, pass \
             --witness with its hash."
        )),
    }
}

/// Whether a `Failed` reason for a transaction of `kind` shows it executed
/// after its fee was charged, and so used its nonce (the chain's receipt
/// descriptions; any other reason is treated as not using it).
fn used_its_nonce(kind: JournaledTx, reason: &str) -> bool {
    const WRITE_SET_BOUND: &str = "transaction exceeded the per-transaction write-set bound";
    let validity = match kind {
        JournaledTx::Register => "RegisterFilePendingV2 validity check failed",
        JournaledTx::Activate => "ActivateFileV2 validity check failed",
    };
    reason == validity || reason == WRITE_SET_BOUND
}

pub(super) fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn normalize_hash(hash: &str) -> String {
    let digits = hash.trim().trim_start_matches("0x").to_ascii_lowercase();
    format!("0x{digits}")
}

fn refused(reason: String) -> RecoveryVerdict {
    RecoveryVerdict::Refused { reason }
}

fn report(
    kind: JournaledTx,
    generation: u32,
    rec: &RecordedTx,
    status: TxStatusV2,
    verdict: RecoveryVerdict,
) -> RecoveryReport {
    RecoveryReport {
        kind,
        generation,
        tx_hash: rec.tx_hash.clone(),
        nonce: rec.nonce,
        status,
        verdict,
    }
}
