//! Offline preparation and restart-safe publication of Public files
//! (SNIP #57, item 2).
//!
//! Publishing is split into two steps, which can run on different machines
//! and at different times:
//!
//! 1. **Prepare** ([`PreparedPublic::create_from_file`],
//!    [`PreparedPublic::create_from_bytes`], or `client::prepare_offline`).
//!    No network and no key. The input is chunked and written to a new
//!    directory: the payload, its manifest and a descriptor. The same input
//!    (contents and file name) always gives byte-identical files and the
//!    same merkle root, so a preparation can be checked by preparing again.
//! 2. **Publish** ([`IngestPipeline::publish_prepared`]). Online, with the
//!    owner key. The directory is checked again, then the file is
//!    registered, pushed and activated, starting from what the chain
//!    already holds.
//!
//! ## Restart safety
//!
//! Publication can stop at any point (a crash, a kill, a lost connection)
//! and be started again with the same call on the same directory. It never
//! signs a second registration or activation while an earlier one could
//! still execute, so no fee is charged twice:
//!
//! * The chain is read first. A Pending row owned by this account is
//!   resumed: only the chunks the chain reports missing are pushed. An
//!   Active row means the file is published, and nothing is sent.
//! * Each transaction is signed at publish time with the account's current
//!   nonce and written to the directory's journal (`journal/`), durably,
//!   **before** it is broadcast. A later call that finds a record asks the
//!   chain for that transaction's status instead of signing again:
//!
//! | Status of the recorded transaction | What publish does |
//! |---|---|
//! | `Finalized` | Uses it and continues with the next stage. |
//! | `Pending`, `Included` | Waits for it. Sends nothing. |
//! | `Unknown` | Broadcasts the same recorded bytes again (the earlier call may have stopped before they reached the node), then waits. Same nonce, so it executes at most once. |
//! | `Dropped` | It was not included and will not be. The record is set aside and a new transaction is signed with the current nonce. |
//! | `Failed` | It executed and was refused, and its fee is spent. Publish stops: a new transaction would pay another fee, so it is not signed automatically. |
//!
//! A record is created with a link that never replaces an existing file, so
//! two publications of one directory at once cannot both record, and send,
//! a registration.
//!
//! Private files and signing at preparation time are not covered: each
//! needs a design choice first (where the file key and the ciphertext live
//! between the two steps; when the chain nonce is assigned). The guide is
//! `docs/client/offline.md`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sum_store::assignment_v2::assigned_archives;
use sum_store::chunker::BinaryChunker;
use sum_types::rpc_types::{StorageFileInfoV2, TxStatusV2};
use sum_types::storage::DataManifest;
use sumchain_wire::storage_metadata::StorageMetadataOperationV2;
use sumchain_wire::transaction::{SignedTransaction, TxInner, TxPayload};
use tracing::{info, warn};

use super::{
    IngestOutcome, IngestPipeline, IngestStage, PeerResolver, RegistrationTx, SuggestedAction,
    V2IngestNet, V2IngestRpc, eligible_archive_addresses, sent_registration_error,
};
use crate::client::check_file_name;
use crate::tx_wait::{TxWaitError, wait_for_finalized};

/// The `format` field of a prepared directory's `prepared.json`.
pub const PREPARED_FORMAT: &str = "sum-node/prepared-public";
/// The `version` field of `prepared.json` this build writes and reads.
pub const PREPARED_VERSION: u32 = 1;

const DESCRIPTOR_FILE: &str = "prepared.json";
const MANIFEST_FILE: &str = "manifest.cbor";
const PAYLOAD_DIR: &str = "payload";
const JOURNAL_DIR: &str = "journal";

// ── Prepared directory ──────────────────────────────────────────────────────

/// `prepared.json`. Every field is derived from the input, so the same
/// input gives the same bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Descriptor {
    format: String,
    version: u32,
    visibility: String,
    file_name: String,
    merkle_root: String,
    file_hash: String,
    total_size_bytes: u64,
    chunk_count: u32,
    /// BLAKE3 of `manifest.cbor`.
    manifest_blake3: String,
}

impl Descriptor {
    fn new(manifest: &DataManifest, manifest_cbor: &[u8]) -> Self {
        Self {
            format: PREPARED_FORMAT.to_string(),
            version: PREPARED_VERSION,
            visibility: "public".to_string(),
            file_name: manifest.file_name.clone(),
            merkle_root: hex0x(&manifest.merkle_root),
            file_hash: hex0x(&manifest.file_hash),
            total_size_bytes: manifest.total_size_bytes,
            chunk_count: manifest.chunk_count,
            manifest_blake3: hex0x(blake3::hash(manifest_cbor).as_bytes()),
        }
    }

    fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

/// A Public file prepared for publishing later: a directory written by
/// [`Self::create_from_file`] or [`Self::create_from_bytes`] and checked by
/// [`Self::open`].
///
/// The directory holds `prepared.json` (the descriptor), `manifest.cbor`
/// (the manifest, exactly as it is pushed to archives) and
/// `payload/<file_name>` (a copy of the input). Publishing adds `journal/`.
/// It can be copied or moved as a whole; it holds no key.
#[derive(Debug, Clone)]
pub struct PreparedPublic {
    dir: PathBuf,
    manifest: DataManifest,
}

impl PreparedPublic {
    /// Prepare `data`, under the name `file_name`, into `dir`.
    ///
    /// `file_name` must be one path component (not empty, no `/`, not `.`
    /// or `..`). `dir` must not exist, or be an empty directory, or already
    /// hold this same preparation (then it is returned unchanged). The
    /// directory is written under a temporary name next to `dir` and
    /// renamed into place once every file is on disk, so an interrupted
    /// preparation never leaves a partial `dir`.
    pub fn create_from_bytes(file_name: &str, data: &[u8], dir: &Path) -> Result<Self> {
        check_file_name(file_name).context("prepare")?;
        Self::create(dir, file_name, |payload| {
            write_new_file(payload, |f| f.write_all(data))
        })
    }

    /// Prepare the file at `src` into `dir`, under its own file name, which
    /// must be valid UTF-8. The file is copied into the directory and the
    /// copy is chunked, so a later change to `src` does not affect the
    /// preparation. See [`Self::create_from_bytes`] for `dir`.
    pub fn create_from_file(src: &Path, dir: &Path) -> Result<Self> {
        let file_name = src
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| anyhow!("prepare: {} has no UTF-8 file name", src.display()))?;
        check_file_name(file_name).context("prepare")?;
        Self::create(dir, file_name, |payload| {
            let mut input = File::open(src)?;
            write_new_file(payload, |f| io::copy(&mut input, f).map(drop))
        })
    }

    fn create(
        dir: &Path,
        file_name: &str,
        write_payload: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<Self> {
        let parent = match dir.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let staging = private_tempdir_in(parent, ".sum-prepare-").with_context(|| {
            format!(
                "prepare: create a staging directory in {}",
                parent.display()
            )
        })?;
        let payload_dir = staging.path().join(PAYLOAD_DIR);
        create_private_dir(&payload_dir)?;
        let payload = payload_dir.join(file_name);
        write_payload(&payload)
            .with_context(|| format!("prepare: write the payload {}", payload.display()))?;

        let (mmap, manifest) = BinaryChunker::chunk_file(&payload)
            .with_context(|| format!("prepare: chunk {}", payload.display()))?;
        drop(mmap);
        if manifest.chunk_count == 0 {
            bail!("prepare: {file_name} is empty; there is nothing to publish");
        }
        let manifest_bytes = manifest_cbor(&manifest)?;
        let descriptor = Descriptor::new(&manifest, &manifest_bytes);
        let descriptor_bytes = descriptor.to_bytes()?;
        write_new_file(&staging.path().join(MANIFEST_FILE), |f| {
            f.write_all(&manifest_bytes)
        })?;
        write_new_file(&staging.path().join(DESCRIPTOR_FILE), |f| {
            f.write_all(&descriptor_bytes)
        })?;
        sync_dir(&payload_dir)?;
        sync_dir(staging.path())?;

        if dir.exists() && !is_empty_dir(dir)? {
            let existing = Self::open(dir).with_context(|| {
                format!(
                    "prepare: {} exists and is not a prepared directory",
                    dir.display()
                )
            })?;
            let existing_cbor = manifest_cbor(&existing.manifest)?;
            if Descriptor::new(&existing.manifest, &existing_cbor) != descriptor {
                bail!(
                    "prepare: {} already holds a different preparation (root {}, not {})",
                    dir.display(),
                    hex0x(&existing.manifest.merkle_root),
                    descriptor.merkle_root,
                );
            }
            return Ok(existing);
        }
        // On Unix, `rename` replaces an empty directory at `dir`.
        fs::rename(staging.path(), dir).with_context(|| {
            format!(
                "prepare: move {} into place at {}",
                staging.path().display(),
                dir.display()
            )
        })?;
        // The staging name no longer exists; keep `TempDir` from removing it.
        let _ = staging.keep();
        sync_dir(parent)?;
        Self::open(dir)
    }

    /// Open the prepared directory `dir` and check it: the descriptor, the
    /// manifest, and the payload, which is chunked again and must give the
    /// recorded manifest byte for byte.
    pub fn open(dir: &Path) -> Result<Self> {
        let at = |name: &str| dir.join(name);
        let descriptor_bytes = fs::read(at(DESCRIPTOR_FILE)).with_context(|| {
            format!("prepared directory: read {}", at(DESCRIPTOR_FILE).display())
        })?;
        let descriptor: Descriptor =
            serde_json::from_slice(&descriptor_bytes).with_context(|| {
                format!(
                    "prepared directory: parse {}",
                    at(DESCRIPTOR_FILE).display()
                )
            })?;
        if descriptor.format != PREPARED_FORMAT {
            bail!(
                "prepared directory {}: format {:?}, expected {PREPARED_FORMAT:?}",
                dir.display(),
                descriptor.format
            );
        }
        if descriptor.version != PREPARED_VERSION {
            bail!(
                "prepared directory {}: version {}; this build reads version {PREPARED_VERSION}",
                dir.display(),
                descriptor.version
            );
        }
        if descriptor.visibility != "public" {
            bail!(
                "prepared directory {}: visibility {:?}; only \"public\" is supported",
                dir.display(),
                descriptor.visibility
            );
        }
        if descriptor.to_bytes()? != descriptor_bytes {
            bail!(
                "prepared directory {}: {DESCRIPTOR_FILE} is not in the form this build writes",
                dir.display()
            );
        }
        check_file_name(&descriptor.file_name).context("prepared directory")?;

        let manifest_bytes = fs::read(at(MANIFEST_FILE))
            .with_context(|| format!("prepared directory: read {}", at(MANIFEST_FILE).display()))?;
        if hex0x(blake3::hash(&manifest_bytes).as_bytes()) != descriptor.manifest_blake3 {
            bail!(
                "prepared directory {}: {MANIFEST_FILE} does not match {DESCRIPTOR_FILE}",
                dir.display()
            );
        }
        let payload = dir.join(PAYLOAD_DIR).join(&descriptor.file_name);
        let (mmap, manifest) = BinaryChunker::chunk_file(&payload)
            .with_context(|| format!("prepared directory: chunk {}", payload.display()))?;
        drop(mmap);
        if manifest_cbor(&manifest)? != manifest_bytes {
            bail!(
                "prepared directory {}: the payload does not match {MANIFEST_FILE}; it changed \
                 after preparation",
                dir.display()
            );
        }
        if Descriptor::new(&manifest, &manifest_bytes) != descriptor {
            bail!(
                "prepared directory {}: {DESCRIPTOR_FILE} does not describe {MANIFEST_FILE}",
                dir.display()
            );
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            manifest,
        })
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The file's merkle root, its identity on chain.
    pub fn merkle_root(&self) -> [u8; 32] {
        self.manifest.merkle_root
    }

    /// The manifest, as it is pushed to archives.
    pub fn manifest(&self) -> &DataManifest {
        &self.manifest
    }

    /// The payload: the copy of the input inside the directory.
    pub fn payload_path(&self) -> PathBuf {
        self.dir.join(PAYLOAD_DIR).join(&self.manifest.file_name)
    }
}

fn manifest_cbor(manifest: &DataManifest) -> Result<Vec<u8>> {
    // The encoding `s3_push_manifest` sends for a Public file.
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(manifest, &mut bytes).context("encode the manifest as CBOR")?;
    Ok(bytes)
}

fn hex0x(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(bytes))
}

// ── Journal ─────────────────────────────────────────────────────────────────

/// A transaction publication records before broadcasting it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournaledTx {
    Register,
    Activate,
}

impl JournaledTx {
    fn name(self) -> &'static str {
        match self {
            JournaledTx::Register => "register",
            JournaledTx::Activate => "activate",
        }
    }

    fn op(self) -> &'static str {
        match self {
            JournaledTx::Register => "RegisterFilePendingV2",
            JournaledTx::Activate => "ActivateFileV2",
        }
    }
}

/// One record: `journal/<kind>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedTx {
    kind: String,
    merkle_root: String,
    nonce: u64,
    tx_hash: String,
    tx_hex: String,
}

/// The journal of a prepared directory (`journal/`).
pub(crate) struct PublishJournal {
    dir: PathBuf,
    merkle_root: [u8; 32],
}

impl PublishJournal {
    pub(crate) fn open(prepared: &PreparedPublic) -> Result<Self> {
        let dir = prepared.dir().join(JOURNAL_DIR);
        if !dir.is_dir() {
            create_private_dir(&dir)?;
            sync_dir(prepared.dir())?;
        }
        Ok(Self {
            dir,
            merkle_root: prepared.merkle_root(),
        })
    }

    pub(crate) fn merkle_root(&self) -> [u8; 32] {
        self.merkle_root
    }

    fn path(&self, kind: JournaledTx) -> PathBuf {
        self.dir.join(format!("{}.json", kind.name()))
    }

    /// The record for `kind`, if one was written.
    fn recorded(&self, kind: JournaledTx) -> Result<Option<RecordedTx>> {
        let path = self.path(kind);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("journal: read {}", path.display())),
        };
        let rec: RecordedTx = serde_json::from_slice(&bytes)
            .with_context(|| format!("journal: parse {}", path.display()))?;
        if rec.kind != kind.name() || rec.merkle_root != hex0x(&self.merkle_root) {
            bail!(
                "journal: {} records a {} for root {}, not a {} for {}",
                path.display(),
                rec.kind,
                rec.merkle_root,
                kind.name(),
                hex0x(&self.merkle_root)
            );
        }
        Ok(Some(rec))
    }

    /// Write `rec` durably. Fails, writing nothing, if a record for its kind
    /// exists: the file appears in one step (a hard link to a complete,
    /// synced temporary file) and is never replaced.
    fn record(&self, kind: JournaledTx, rec: &RecordedTx) -> Result<()> {
        let path = self.path(kind);
        let mut bytes = serde_json::to_vec_pretty(rec)?;
        bytes.push(b'\n');
        let tmp = tempfile::Builder::new()
            .prefix(".record-")
            .tempfile_in(&self.dir)
            .with_context(|| {
                format!("journal: create a temporary file in {}", self.dir.display())
            })?;
        tmp.as_file().write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        match fs::hard_link(tmp.path(), &path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => bail!(
                "journal: {} exists: another publication of this directory recorded a {} \
                 first. Nothing was sent by this one.",
                path.display(),
                kind.op()
            ),
            Err(e) => return Err(e).with_context(|| format!("journal: write {}", path.display())),
        }
        drop(tmp);
        sync_dir(&self.dir)
    }

    /// Move the record for `kind` aside (to `<kind>.dropped-<hash>.json`) so
    /// that a new one can be written.
    fn set_aside(&self, kind: JournaledTx, rec: &RecordedTx) -> Result<()> {
        let from = self.path(kind);
        let short = rec.tx_hash.trim_start_matches("0x");
        let to = self.dir.join(format!(
            "{}.dropped-{}.json",
            kind.name(),
            &short[..short.len().min(16)]
        ));
        match fs::hard_link(&from, &to) {
            // The same transaction was set aside before: same content.
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("journal: keep {}", to.display())),
        }
        fs::remove_file(&from).with_context(|| format!("journal: remove {}", from.display()))?;
        sync_dir(&self.dir)
    }
}

/// Why a journaled submission did not finalize, classified as
/// [`RegistrationTx`] classifies a registration.
pub(crate) struct SubmitError {
    tx: RegistrationTx,
    source: anyhow::Error,
}

impl SubmitError {
    fn not_sent(source: anyhow::Error) -> Self {
        Self {
            tx: RegistrationTx::NotSent,
            source,
        }
    }

    fn rejected(source: anyhow::Error) -> Self {
        Self {
            tx: RegistrationTx::Rejected,
            source,
        }
    }

    fn unconfirmed(source: anyhow::Error) -> Self {
        Self {
            tx: RegistrationTx::Unconfirmed,
            source,
        }
    }

    /// The error S1 returns, read back by [`IngestOutcome::registration_tx`].
    pub(crate) fn into_registration_error(self) -> anyhow::Error {
        match self.tx {
            RegistrationTx::NotSent => self.source,
            tx => sent_registration_error(tx, self.source),
        }
    }

    pub(crate) fn into_error(self) -> anyhow::Error {
        self.source
    }
}

// ── Publish ─────────────────────────────────────────────────────────────────

impl<R, N, P> IngestPipeline<R, N, P>
where
    R: V2IngestRpc + 'static,
    N: V2IngestNet + 'static,
    P: PeerResolver + 'static,
{
    /// Publish the prepared directory `dir` (see the
    /// [module docs](crate::ingest_v2::offline)):
    /// check it, read the chain, and register, push and activate the file
    /// from where the chain stands. Call it again, on the same directory,
    /// after any failure or interruption; it never signs a transaction
    /// that could duplicate one already sent.
    ///
    /// * The root is not on chain: [`Self::run`] on the payload, with
    ///   every transaction recorded in the journal before it is broadcast.
    ///   [`IngestOutcome::Activated`] on success.
    /// * The root is Pending, registered by this account:
    ///   [`Self::resume`], with the activation recorded first. Only the
    ///   chunks the chain reports missing are pushed. If the chain reports
    ///   every chunk covered, the manifest is pushed again first, because
    ///   resume skips that step and an earlier call may have stopped
    ///   before it. [`IngestOutcome::ResumedActivated`] on success.
    /// * The root is Active: [`IngestOutcome::ActivatedOnChain`], with
    ///   nothing sent.
    /// * The root is registered by another account, or is Private:
    ///   [`IngestOutcome::Failed`], with nothing sent.
    pub async fn publish_prepared(&self, dir: &Path) -> IngestOutcome {
        let failed =
            |manifest: Option<DataManifest>, source: anyhow::Error| IngestOutcome::Failed {
                stage: IngestStage::Register,
                manifest,
                source,
            };
        let prepared = match PreparedPublic::open(dir) {
            Ok(p) => p,
            Err(e) => return failed(None, e.context("publish: nothing was sent")),
        };
        let journal = match PublishJournal::open(&prepared) {
            Ok(j) => j,
            Err(e) => {
                return failed(
                    Some(prepared.manifest().clone()),
                    e.context("publish: nothing was sent"),
                );
            }
        };
        let root = prepared.merkle_root();
        let root_hex = hex0x(&root);
        let payload = prepared.payload_path();
        let info = match self.rpc.storage_get_file_info_v2(&root_hex).await {
            Ok(info) => info,
            Err(e) => {
                return failed(
                    Some(prepared.manifest().clone()),
                    e.context(format!(
                        "publish: storage_getFileInfoV2({root_hex}) failed; nothing was sent"
                    )),
                );
            }
        };
        let Some(info) = info else {
            return self.run_with(&payload, Some(&journal)).await;
        };
        if info.owner != self.my_addr_base58 {
            return failed(
                Some(prepared.manifest().clone()),
                anyhow!(
                    "publish: {root_hex} is registered on chain by {}, not by this account ({}). \
                     Nothing was sent.",
                    info.owner,
                    self.my_addr_base58
                ),
            );
        }
        if !info.visibility.is_public() {
            return failed(
                Some(prepared.manifest().clone()),
                anyhow!(
                    "publish: {root_hex} is registered on chain as Private, but this is a Public \
                     preparation. Nothing was sent."
                ),
            );
        }
        if info.lifecycle.is_pending()
            && let Err(outcome) = self.push_manifest_if_covered(&prepared, &info).await
        {
            return *outcome;
        }
        self.resume_with(root, &payload, Some(&journal)).await
    }

    /// For a Pending file the chain reports fully covered, push the
    /// manifest to every assigned archive before [`Self::resume`], which
    /// goes straight to activation in that case. Archives accept a manifest
    /// they already hold. Any other coverage answer is left to resume,
    /// which reports it.
    async fn push_manifest_if_covered(
        &self,
        prepared: &PreparedPublic,
        info: &StorageFileInfoV2,
    ) -> Result<(), Box<IngestOutcome>> {
        let root = prepared.merkle_root();
        let manifest = prepared.manifest();
        let coverage = match self
            .rpc
            .storage_get_assignment_coverage_v2(&hex0x(&root), None, None)
            .await
        {
            Ok(Some(cov)) if cov.can_activate_now => cov,
            _ => return Ok(()),
        };
        let needs_action = |source: anyhow::Error| {
            Box::new(IngestOutcome::PendingNeedsAction {
                merkle_root: root,
                manifest: manifest.clone(),
                failed_stage: IngestStage::ManifestPush,
                last_coverage: Some(coverage.clone()),
                under_replicated_chunks: None,
                suggested: SuggestedAction::Resume,
                source: Some(source),
            })
        };
        let snapshot = match self
            .rpc
            .storage_get_active_nodes_at_height(info.assignment_height)
            .await
            .and_then(eligible_archive_addresses)
        {
            Ok(s) => s,
            Err(e) => return Err(needs_action(e.context("publish: assignment snapshot"))),
        };
        if snapshot.is_empty() {
            return Ok(());
        }
        let r = self.params.assignment_replication_factor;
        let assigned: BTreeSet<[u8; 20]> = (0..manifest.chunk_count)
            .flat_map(|i| assigned_archives(&root, &snapshot, i, r))
            .collect();
        if let Err(f) = self.await_archives(&assigned).await {
            return Err(needs_action(anyhow!(
                "publish: {f}; the manifest must reach every assigned archive before activation"
            )));
        }
        info!(
            root = %hex::encode(root),
            archives = assigned.len(),
            "publish: chain reports full coverage; pushing the manifest before activation"
        );
        self.s3_push_manifest(manifest, &assigned, None)
            .await
            .map_err(needs_action)
    }

    /// Sign (with the current nonce), record and broadcast the transaction
    /// `build` makes, or settle the one already recorded for `kind`, and
    /// wait until it finalizes. See the table in the
    /// [module docs](crate::ingest_v2::offline).
    pub(super) async fn submit_journaled<F>(
        &self,
        journal: &PublishJournal,
        kind: JournaledTx,
        build: F,
    ) -> Result<(String, u64), SubmitError>
    where
        F: Fn(u64) -> Result<String> + Send + Sync,
    {
        let op = kind.op();
        let recorded = journal
            .recorded(kind)
            .and_then(|rec| match rec {
                Some(rec) => self
                    .check_recorded(&rec, kind, &journal.merkle_root())
                    .map(|()| Some(rec)),
                None => Ok(None),
            })
            // A record exists but cannot be used: it may have been sent.
            .map_err(SubmitError::unconfirmed)?;
        if let Some(rec) = recorded {
            let status = self
                .rpc
                .get_transaction_status(&rec.tx_hash)
                .await
                .map_err(|e| {
                    SubmitError::unconfirmed(e.context(format!(
                        "{op}: status of the recorded transaction {}",
                        rec.tx_hash
                    )))
                })?;
            match status {
                TxStatusV2::Finalized { block_height } => {
                    info!(tx_hash = %rec.tx_hash, block_height, "{op}: recorded transaction is finalized");
                    return Ok((rec.tx_hash, block_height));
                }
                TxStatusV2::Failed { reason, .. } => {
                    return Err(SubmitError::rejected(anyhow!(
                        "{op} {} (nonce {}, recorded in the journal) failed on chain: {reason}. \
                         A new {op} would pay another fee, so none is signed automatically.",
                        rec.tx_hash,
                        rec.nonce
                    )));
                }
                TxStatusV2::Pending | TxStatusV2::Included { .. } => {
                    info!(tx_hash = %rec.tx_hash, "{op}: waiting for the recorded transaction");
                    return self.wait_journaled(kind, &rec.tx_hash, None).await;
                }
                TxStatusV2::Unknown => {
                    info!(tx_hash = %rec.tx_hash, "{op}: chain does not know the recorded transaction; sending it again");
                    let resend = self.rpc.send_raw_transaction(&rec.tx_hex).await.err();
                    if let Some(e) = &resend {
                        warn!(tx_hash = %rec.tx_hash, error = %e, "{op}: re-sending the recorded transaction failed; waiting for it anyway");
                    }
                    return self.wait_journaled(kind, &rec.tx_hash, resend).await;
                }
                TxStatusV2::Dropped => {
                    warn!(tx_hash = %rec.tx_hash, nonce = rec.nonce, "{op}: recorded transaction was dropped; signing a new one");
                    journal
                        .set_aside(kind, &rec)
                        .map_err(SubmitError::unconfirmed)?;
                }
            }
        }

        let nonce = self
            .rpc
            .get_nonce(&self.my_addr_base58)
            .await
            .map_err(SubmitError::not_sent)?;
        let tx_hex = build(nonce).map_err(SubmitError::not_sent)?;
        let tx_hash = SignedTransaction::from_hex(&tx_hex)
            .map_err(|e| {
                SubmitError::not_sent(anyhow!("{op}: built transaction does not decode: {e}"))
            })?
            .hash()
            .to_hex();
        let rec = RecordedTx {
            kind: kind.name().to_string(),
            merkle_root: hex0x(&journal.merkle_root()),
            nonce,
            tx_hash,
            tx_hex,
        };
        journal.record(kind, &rec).map_err(SubmitError::not_sent)?;
        match self.rpc.send_raw_transaction(&rec.tx_hex).await {
            Ok(returned) if returned != rec.tx_hash => warn!(
                recorded = %rec.tx_hash,
                returned = %returned,
                "{op}: the node returned a different transaction hash; waiting on the recorded one"
            ),
            Ok(_) => {}
            Err(e) => {
                return Err(SubmitError::unconfirmed(e.context(format!(
                    "{op}: submission failed. The transaction is recorded in the journal; \
                     publishing again reads its status and sends it again if the chain does \
                     not know it"
                ))));
            }
        }
        self.wait_journaled(kind, &rec.tx_hash, None).await
    }

    /// A record is used only for this account, this chain and this root.
    fn check_recorded(&self, rec: &RecordedTx, kind: JournaledTx, root: &[u8; 32]) -> Result<()> {
        let op = kind.op();
        let signed = SignedTransaction::from_hex(&rec.tx_hex)
            .map_err(|e| anyhow!("journal: the recorded {op} does not decode: {e}"))?;
        if signed.hash().to_hex() != rec.tx_hash {
            bail!(
                "journal: the recorded {op} does not hash to {}",
                rec.tx_hash
            );
        }
        let TxInner::V2(tx) = &signed.inner else {
            bail!("journal: the recorded {op} is not a V2 transaction");
        };
        if *tx.from.as_bytes() != self.my_addr {
            bail!(
                "journal: the recorded {op} {} was signed by {}, not by this account ({}). \
                 Publish this directory with that account.",
                rec.tx_hash,
                tx.from.to_base58(),
                self.my_addr_base58
            );
        }
        if tx.chain_id != self.params.chain_id || tx.nonce != rec.nonce {
            bail!(
                "journal: the recorded {op} {} is for chain {} with nonce {}, not chain {} with \
                 nonce {}",
                rec.tx_hash,
                tx.chain_id,
                tx.nonce,
                self.params.chain_id,
                rec.nonce
            );
        }
        let recorded_root = match (&tx.payload, kind) {
            (TxPayload::StorageMetadataV2(d), JournaledTx::Register) => match &d.operation {
                StorageMetadataOperationV2::RegisterFilePendingV2 { merkle_root, .. } => {
                    Some(merkle_root)
                }
                _ => None,
            },
            (TxPayload::StorageMetadataV2(d), JournaledTx::Activate) => match &d.operation {
                StorageMetadataOperationV2::ActivateFileV2 { merkle_root } => Some(merkle_root),
                _ => None,
            },
            _ => None,
        };
        match recorded_root {
            Some(r) if r.as_bytes() == root => Ok(()),
            _ => bail!(
                "journal: the recorded transaction {} is not a {op} of {}",
                rec.tx_hash,
                hex0x(root)
            ),
        }
    }

    async fn wait_journaled(
        &self,
        kind: JournaledTx,
        tx_hash: &str,
        resend_error: Option<anyhow::Error>,
    ) -> Result<(String, u64), SubmitError> {
        let op = kind.op();
        match wait_for_finalized(
            self.rpc.as_ref(),
            tx_hash,
            self.params.poll_interval,
            self.params.finality_timeout,
        )
        .await
        {
            Ok(height) => Ok((tx_hash.to_string(), height)),
            Err(TxWaitError::Failed { reason, .. }) => Err(SubmitError::rejected(anyhow!(
                "{op} {tx_hash} failed: {reason}. A new {op} would pay another fee, so none is \
                 signed automatically."
            ))),
            Err(TxWaitError::Dropped) => Err(SubmitError::rejected(anyhow!(
                "{op} {tx_hash} dropped; publishing again signs a new one with the current nonce"
            ))),
            Err(TxWaitError::Timeout { last_status }) => {
                let resend = resend_error
                    .map(|e| format!("; sending it again was refused: {e:#}"))
                    .unwrap_or_default();
                Err(SubmitError::unconfirmed(anyhow!(
                    "{op} {tx_hash} timeout, last status: {last_status:?}{resend}. It is \
                     recorded in the journal and is not signed again while it can still \
                     execute; publish again to keep waiting"
                )))
            }
            Err(TxWaitError::Rpc(e)) => Err(SubmitError::unconfirmed(e)),
        }
    }
}

// ── Files ───────────────────────────────────────────────────────────────────

/// A new temporary directory in `parent` that, on Unix, only the current
/// user can open (mode 0700).
fn private_tempdir_in(parent: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(parent)
}

fn create_private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .with_context(|| format!("create {}", path.display()))
}

/// Create `path` (which must not exist; mode 0600 on Unix), fill it with
/// `write`, and sync it.
fn write_new_file(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    write(&mut file)?;
    file.sync_all()
}

fn is_empty_dir(path: &Path) -> Result<bool> {
    Ok(path.is_dir()
        && fs::read_dir(path)
            .with_context(|| format!("read {}", path.display()))?
            .next()
            .is_none())
}

/// Make the entries of `dir` durable (Unix; elsewhere a no-op).
fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("sync {}", dir.display()))?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests;
