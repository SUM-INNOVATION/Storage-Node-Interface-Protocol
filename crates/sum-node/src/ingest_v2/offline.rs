//! Offline preparation and restart-safe publication (SNIP #57, item 2).
//!
//! Publishing is split into two steps, which can run on different machines
//! and at different times:
//!
//! 1. **Prepare.** No network and no secret key.
//!    * Public files ([`PreparedPublic::create_from_file`],
//!      [`PreparedPublic::create_from_bytes`], or `client::prepare_offline`):
//!      the input is chunked and written to a new directory: the payload,
//!      its manifest and a descriptor. The same input (contents and file
//!      name) always gives byte-identical files and the same merkle root,
//!      so a preparation can be checked by preparing again.
//!    * Private files ([`PreparedPrivate::create_from_file`],
//!      [`PreparedPrivate::create_from_bytes`], or
//!      `client::prepare_offline_private`): the input is encrypted under a
//!      fresh file key (`K_file`) during preparation. The directory keeps
//!      the ciphertext, the encrypted manifest and `K_file` wrapped to the
//!      owner and to each recipient (the same 80-byte bundles the
//!      registration carries); `K_file` itself is discarded (zeroized) and
//!      never written. Only public keys are needed. No plaintext is
//!      written.
//! 2. **Publish** ([`IngestPipeline::publish_prepared`]). Online, with the
//!    owner key. The directory is checked again, then the file is
//!    registered, pushed and activated, starting from what the chain
//!    already holds. Every transaction is signed at this point, with the
//!    nonce the chain assigns then.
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
//! | `Dropped` | If the account's nonce is still the recorded one, the record is set aside (an audited record is written) and one new transaction is signed **at that same nonce**, so at most one of the two can ever execute. Otherwise publish stops. |
//! | `Failed` | Publish stops: a new transaction would pay another fee, so it is not signed automatically. |
//!
//! A `Failed` record, or an `Unknown` one whose nonce another transaction
//! used, is continued only by the audited recovery
//! ([`IngestPipeline::recover_prepared`], `sum-node publish-recover`): it
//! sets the record aside only on chain evidence that the transaction
//! cannot execute later, then allows exactly one new signature.
//!
//! The journal is append-only. A record is created with a link that never
//! replaces an existing file, so two publications of one directory at once
//! cannot both record, and send, a registration. A record that is set
//! aside stays where it is; the set-aside record next to it names the
//! evidence, and the replacement is written under the next generation
//! (`<kind>.json`, then `<kind>.1.json`, and so on).
//!
//! The guide is `docs/client/offline.md`.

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
    IngestOutcome, IngestPipeline, IngestStage, PeerResolver, PreparedPrivateUpload, PrivateUpload,
    RegistrationTx, ResumeSource, SuggestedAction, V2IngestNet, V2IngestRpc,
    eligible_archive_addresses, sent_registration_error,
};
use crate::client::check_file_name;
use crate::tx_wait::{TxWaitError, wait_for_finalized};

mod private;
mod recovery;

pub use private::{PREPARED_PRIVATE_FORMAT, PreparedPrivate};
pub use recovery::{RecoveryReport, RecoveryVerdict, SetAsideRule};

/// Exit status of `sum-node publish-recover`
/// ([`IngestPipeline::recover_prepared`]).
pub mod recover_exit {
    /// The record was set aside (one new transaction may be signed), was
    /// adopted (it succeeded), or its replacement's pinned nonce was lifted.
    pub const DONE: i32 = 0;
    /// An error: nothing was written (no record, a record of another
    /// account, a failed chain read).
    pub const ERROR: i32 = 1;
    /// Refused: the chain does not show that the recorded transaction
    /// cannot execute later. Nothing was written.
    pub const REFUSED: i32 = 3;
}

/// The `format` field of a prepared Public directory's `prepared.json`.
pub const PREPARED_FORMAT: &str = "sum-node/prepared-public";
/// The `version` field of `prepared.json` this build writes and reads, for
/// both formats.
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
        let file_name = utf8_file_name(src)?;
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
        let parent = parent_of(dir);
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
        move_into_place(staging, dir)?;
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
                "prepared directory {}: visibility {:?}; a {PREPARED_FORMAT:?} directory is \
                 \"public\"",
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

/// A prepared directory of either visibility, told apart by the `format`
/// of its `prepared.json`.
#[derive(Debug)]
pub enum Prepared {
    /// A Public preparation.
    Public(PreparedPublic),
    /// A Private preparation.
    Private(Box<PreparedPrivate>),
}

impl Prepared {
    /// Open and check the prepared directory `dir`
    /// ([`PreparedPublic::open`] or [`PreparedPrivate::open`], by format).
    pub fn open(dir: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        struct FormatOnly {
            format: String,
        }
        let path = dir.join(DESCRIPTOR_FILE);
        let bytes = fs::read(&path)
            .with_context(|| format!("prepared directory: read {}", path.display()))?;
        let FormatOnly { format } = serde_json::from_slice(&bytes)
            .with_context(|| format!("prepared directory: parse {}", path.display()))?;
        match format.as_str() {
            PREPARED_FORMAT => PreparedPublic::open(dir).map(Self::Public),
            PREPARED_PRIVATE_FORMAT => {
                PreparedPrivate::open(dir).map(|p| Self::Private(Box::new(p)))
            }
            other => bail!(
                "prepared directory {}: format {other:?}, expected {PREPARED_FORMAT:?} or \
                 {PREPARED_PRIVATE_FORMAT:?}",
                dir.display()
            ),
        }
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        match self {
            Self::Public(p) => p.dir(),
            Self::Private(p) => p.dir(),
        }
    }

    /// The file's merkle root (for a Private file, of its ciphertext).
    pub fn merkle_root(&self) -> [u8; 32] {
        match self {
            Self::Public(p) => p.merkle_root(),
            Self::Private(p) => p.merkle_root(),
        }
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

/// Decode `0x`-prefixed hex of exactly `N` bytes.
fn parse_hex0x<const N: usize>(s: &str, what: &str) -> Result<[u8; N]> {
    let digits = s
        .strip_prefix("0x")
        .ok_or_else(|| anyhow!("{what}: {s:?} does not start with 0x"))?;
    let bytes = hex::decode(digits).with_context(|| format!("{what}: {s:?} is not hex"))?;
    bytes
        .try_into()
        .map_err(|b: Vec<u8>| anyhow!("{what}: {} bytes, expected {N}", b.len()))
}

// ── Journal ─────────────────────────────────────────────────────────────────

/// A kind of transaction publication records in the journal before
/// broadcasting it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournaledTx {
    /// `RegisterFilePendingV2`, recorded as `journal/register*.json`.
    Register,
    /// `ActivateFileV2`, recorded as `journal/activate*.json`.
    Activate,
}

impl JournaledTx {
    /// `"register"` or `"activate"`: the journal file stem, and the value
    /// `sum-node publish-recover --kind` takes.
    pub fn name(self) -> &'static str {
        match self {
            JournaledTx::Register => "register",
            JournaledTx::Activate => "activate",
        }
    }

    /// The kind named `name` ([`Self::name`]).
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "register" => Some(JournaledTx::Register),
            "activate" => Some(JournaledTx::Activate),
            _ => None,
        }
    }

    fn op(self) -> &'static str {
        match self {
            JournaledTx::Register => "RegisterFilePendingV2",
            JournaledTx::Activate => "ActivateFileV2",
        }
    }
}

/// One record: `journal/<kind>.json` (generation 0) or
/// `journal/<kind>.<generation>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedTx {
    kind: String,
    merkle_root: String,
    nonce: u64,
    tx_hash: String,
    tx_hex: String,
}

/// An audited set-aside of the record of one generation:
/// `journal/<kind>.set-aside-<generation>.json`. Written once, never
/// replaced; it authorizes exactly one record of the next generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetAsideRecord {
    kind: String,
    merkle_root: String,
    /// The generation whose record is set aside.
    generation: u32,
    /// The record set aside.
    tx_hash: String,
    nonce: u64,
    /// The account and chain the decision was made for.
    account: String,
    chain_id: u64,
    /// Why the record may be set aside ([`SetAsideRule::name`]).
    rule: String,
    /// The nonce the replacement must be signed with, so that it and the
    /// record set aside can never both execute; `None`: the account's
    /// current nonce (the evidence shows the recorded nonce is used).
    replacement_nonce: Option<u64>,
    evidence: SetAsideEvidence,
    /// When the decision was made (Unix seconds, this machine's clock).
    decided_at_unix_secs: u64,
}

/// What the chain showed when a record was set aside.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetAsideEvidence {
    /// `chain_getTransactionStatus` of the record set aside.
    status: serde_json::Value,
    /// `chain_getBlockHeight("finalized")`.
    finalized_height: u64,
    /// `get_nonce` of the account.
    account_nonce: u64,
    /// The transaction that shows the recorded nonce is used, if one was
    /// needed.
    witness: Option<WitnessEvidence>,
}

/// A finalized, successful transaction of the same account at the
/// recorded nonce or above.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WitnessEvidence {
    tx_hash: String,
    nonce: u64,
    block_height: u64,
}

/// An audited lift of a set-aside's pinned nonce:
/// `journal/<kind>.lift-<generation>.json`. Written once, never replaced,
/// when no replacement was recorded yet and a witness shows the pinned
/// nonce is used for good, so the record set aside can never execute and
/// the replacement may take the account's current nonce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LiftRecord {
    kind: String,
    merkle_root: String,
    /// The generation of the set-aside whose pin is lifted.
    generation: u32,
    /// The record set aside, and the nonce its replacement was pinned to.
    tx_hash: String,
    pinned_nonce: u64,
    account: String,
    chain_id: u64,
    /// `chain_getTransactionStatus` of the record set aside.
    status: serde_json::Value,
    witness: WitnessEvidence,
    decided_at_unix_secs: u64,
}

/// The journal of a prepared directory (`journal/`). Append-only: files
/// are created, never replaced or removed.
pub(crate) struct PublishJournal {
    dir: PathBuf,
    merkle_root: [u8; 32],
}

impl PublishJournal {
    /// The journal of the prepared directory `prepared_dir`, whose file has
    /// root `merkle_root`. Creates `journal/` if it is missing.
    pub(crate) fn open(prepared_dir: &Path, merkle_root: [u8; 32]) -> Result<Self> {
        let dir = prepared_dir.join(JOURNAL_DIR);
        if !dir.is_dir() {
            create_private_dir(&dir)?;
            sync_dir(prepared_dir)?;
        }
        Ok(Self { dir, merkle_root })
    }

    pub(crate) fn merkle_root(&self) -> [u8; 32] {
        self.merkle_root
    }

    fn record_path(&self, kind: JournaledTx, generation: u32) -> PathBuf {
        match generation {
            0 => self.dir.join(format!("{}.json", kind.name())),
            g => self.dir.join(format!("{}.{g}.json", kind.name())),
        }
    }

    fn set_aside_path(&self, kind: JournaledTx, generation: u32) -> PathBuf {
        self.dir
            .join(format!("{}.set-aside-{generation}.json", kind.name()))
    }

    fn lift_path(&self, kind: JournaledTx, generation: u32) -> PathBuf {
        self.dir
            .join(format!("{}.lift-{generation}.json", kind.name()))
    }

    /// The lift of the pin of `kind`'s set-aside of `generation`, if one
    /// was written.
    pub(crate) fn lift_of(&self, kind: JournaledTx, generation: u32) -> Result<Option<LiftRecord>> {
        let path = self.lift_path(kind, generation);
        let Some(bytes) = read_if_exists(&path)? else {
            return Ok(None);
        };
        let rec: LiftRecord = serde_json::from_slice(&bytes)
            .with_context(|| format!("journal: parse {}", path.display()))?;
        if rec.kind != kind.name()
            || rec.merkle_root != hex0x(&self.merkle_root)
            || rec.generation != generation
        {
            bail!(
                "journal: {} does not lift the pin of the {} set-aside of generation \
                 {generation} of {}",
                path.display(),
                kind.name(),
                hex0x(&self.merkle_root)
            );
        }
        Ok(Some(rec))
    }

    /// Write `rec`, durably and without replacing anything. The set-aside
    /// it lifts must be the latest of its kind, pinned to `rec`'s nonce,
    /// with no replacement recorded yet.
    pub(crate) fn write_lift(&self, kind: JournaledTx, rec: &LiftRecord) -> Result<PathBuf> {
        let generation = self.generation(kind)?;
        let set_aside = match generation.checked_sub(1) {
            Some(previous) if previous == rec.generation => self.set_aside_of(kind, previous)?,
            _ => None,
        };
        let pinned = set_aside.as_ref().and_then(|s| s.replacement_nonce);
        if pinned != Some(rec.pinned_nonce)
            || set_aside.as_ref().map(|s| &s.tx_hash) != Some(&rec.tx_hash)
            || self.read_record(kind, generation)?.is_some()
        {
            bail!(
                "journal: the {} set-aside of generation {} is not the latest, is not pinned to \
                 nonce {}, or already has a replacement; nothing was written",
                kind.name(),
                rec.generation,
                rec.pinned_nonce
            );
        }
        let path = self.lift_path(kind, rec.generation);
        let mut bytes = serde_json::to_vec_pretty(rec)?;
        bytes.push(b'\n');
        match self.write_new(&path, &bytes)? {
            true => Ok(path),
            false => bail!(
                "journal: {} exists: the pin was lifted already",
                path.display()
            ),
        }
    }

    /// The nonce a new record of `kind` and `generation` must be signed
    /// with, and the hash it must not repeat: from the set-aside of the
    /// previous generation, unless its pin was lifted.
    fn replacement_terms(
        &self,
        kind: JournaledTx,
        generation: u32,
    ) -> Result<(Option<u64>, Option<String>)> {
        let Some(previous) = generation.checked_sub(1) else {
            return Ok((None, None));
        };
        let Some(set_aside) = self.set_aside_of(kind, previous)? else {
            return Ok((None, None));
        };
        let pinned = match self.lift_of(kind, previous)? {
            Some(_) => None,
            None => set_aside.replacement_nonce,
        };
        Ok((pinned, Some(set_aside.tx_hash)))
    }

    /// The generation the next record of `kind` is written as, and the
    /// current record is read from: how many records of `kind` were set
    /// aside, counted from generation 0.
    pub(crate) fn generation(&self, kind: JournaledTx) -> Result<u32> {
        let mut generation = 0;
        while self
            .set_aside_path(kind, generation)
            .try_exists()
            .with_context(|| format!("journal: read {}", self.dir.display()))?
        {
            generation += 1;
        }
        Ok(generation)
    }

    /// The record of `kind` and `generation`, if one was written.
    fn read_record(&self, kind: JournaledTx, generation: u32) -> Result<Option<RecordedTx>> {
        let path = self.record_path(kind, generation);
        let Some(bytes) = read_if_exists(&path)? else {
            return Ok(None);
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

    /// The record of `kind` of the current generation, if one was written.
    #[cfg(test)]
    fn recorded(&self, kind: JournaledTx) -> Result<Option<RecordedTx>> {
        self.read_record(kind, self.generation(kind)?)
    }

    /// The set-aside record of `kind` and `generation`, if one was written.
    pub(crate) fn set_aside_of(
        &self,
        kind: JournaledTx,
        generation: u32,
    ) -> Result<Option<SetAsideRecord>> {
        let path = self.set_aside_path(kind, generation);
        let Some(bytes) = read_if_exists(&path)? else {
            return Ok(None);
        };
        let rec: SetAsideRecord = serde_json::from_slice(&bytes)
            .with_context(|| format!("journal: parse {}", path.display()))?;
        if rec.kind != kind.name()
            || rec.merkle_root != hex0x(&self.merkle_root)
            || rec.generation != generation
        {
            bail!(
                "journal: {} does not set aside the {} of generation {generation} of {}",
                path.display(),
                kind.name(),
                hex0x(&self.merkle_root)
            );
        }
        Ok(Some(rec))
    }

    /// Write `rec` as the record of `kind` and `generation`, durably.
    /// Fails, writing nothing, if that record exists: the file appears in
    /// one step (a hard link to a complete, synced temporary file) and is
    /// never replaced.
    fn record(&self, kind: JournaledTx, generation: u32, rec: &RecordedTx) -> Result<()> {
        let path = self.record_path(kind, generation);
        let mut bytes = serde_json::to_vec_pretty(rec)?;
        bytes.push(b'\n');
        match self.write_new(&path, &bytes)? {
            true => Ok(()),
            false => bail!(
                "journal: {} exists: another publication of this directory recorded a {} \
                 first. Nothing was sent by this one.",
                path.display(),
                kind.op()
            ),
        }
    }

    /// Write `rec` as the set-aside record of its generation, durably and
    /// without replacing anything. The record it sets aside must be the
    /// current one of its kind, and must hold the same transaction.
    pub(crate) fn write_set_aside(
        &self,
        kind: JournaledTx,
        rec: &SetAsideRecord,
    ) -> Result<PathBuf> {
        let generation = self.generation(kind)?;
        let current = self.read_record(kind, generation)?;
        if rec.generation != generation
            || current.as_ref().map(|c| (&c.tx_hash, c.nonce)) != Some((&rec.tx_hash, rec.nonce))
        {
            bail!(
                "journal: the {} record of generation {} ({}) is not the current one; nothing \
                 was set aside",
                kind.name(),
                rec.generation,
                rec.tx_hash
            );
        }
        let path = self.set_aside_path(kind, generation);
        let mut bytes = serde_json::to_vec_pretty(rec)?;
        bytes.push(b'\n');
        match self.write_new(&path, &bytes)? {
            true => Ok(path),
            false => bail!(
                "journal: {} exists: the record was set aside by another call",
                path.display()
            ),
        }
    }

    /// Create `path` with `bytes` in one step: a hard link to a complete,
    /// synced temporary file, then a sync of the directory. `false`, with
    /// nothing changed, if `path` exists.
    fn write_new(&self, path: &Path, bytes: &[u8]) -> Result<bool> {
        let tmp = tempfile::Builder::new()
            .prefix(".record-")
            .tempfile_in(&self.dir)
            .with_context(|| {
                format!("journal: create a temporary file in {}", self.dir.display())
            })?;
        tmp.as_file().write_all(bytes)?;
        tmp.as_file().sync_all()?;
        match fs::hard_link(tmp.path(), path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(e).with_context(|| format!("journal: write {}", path.display())),
        }
        drop(tmp);
        sync_dir(&self.dir)?;
        Ok(true)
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
    /// Publish the prepared directory `dir`, Public or Private (see the
    /// [module docs](crate::ingest_v2::offline)): check it, read the chain,
    /// and register, push and activate the file from where the chain
    /// stands. Call it again, on the same directory, after any failure or
    /// interruption; it never signs a transaction that could duplicate one
    /// already sent.
    ///
    /// * The root is not on chain: [`Self::run`] on the payload (Public),
    ///   or the Private stages on the stored ciphertext, with every
    ///   transaction recorded in the journal before it is broadcast.
    ///   [`IngestOutcome::Activated`] on success.
    /// * The root is Pending, registered by this account, with the
    ///   preparation's visibility: [`Self::resume`], with the activation
    ///   recorded first. Only the chunks the chain reports missing are
    ///   pushed. If the chain reports every chunk covered, the manifest is
    ///   pushed again first, because resume skips that step and an earlier
    ///   call may have stopped before it.
    ///   [`IngestOutcome::ResumedActivated`] on success.
    /// * The root is Active: [`IngestOutcome::ActivatedOnChain`], with
    ///   nothing sent.
    /// * The root is registered by another account, or with the other
    ///   visibility: [`IngestOutcome::Failed`], with nothing sent.
    ///
    /// A Private directory is published only by its owner: this account's
    /// key must open the owner's key bundle, and the descriptor must carry
    /// the seal made under that key, before anything is read or sent. The
    /// file key is unwrapped in memory to check the preparation and is
    /// zeroized; it is never written.
    pub async fn publish_prepared(&self, dir: &Path) -> IngestOutcome {
        match Prepared::open(dir) {
            Ok(Prepared::Public(p)) => self.publish_public(p).await,
            Ok(Prepared::Private(p)) => self.publish_private(*p).await,
            Err(e) => publish_failed(None, e.context("publish: nothing was sent")),
        }
    }

    async fn publish_public(&self, prepared: PreparedPublic) -> IngestOutcome {
        let root = prepared.merkle_root();
        let journal = match PublishJournal::open(prepared.dir(), root) {
            Ok(j) => j,
            Err(e) => {
                return publish_failed(
                    Some(prepared.manifest().clone()),
                    e.context("publish: nothing was sent"),
                );
            }
        };
        let root_hex = hex0x(&root);
        let payload = prepared.payload_path();
        let info = match self.rpc.storage_get_file_info_v2(&root_hex).await {
            Ok(info) => info,
            Err(e) => {
                return publish_failed(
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
        if let Err(e) = self.check_row(&info, &root_hex, false) {
            return publish_failed(Some(prepared.manifest().clone()), e);
        }
        if info.lifecycle.is_pending()
            && let Err(outcome) = self
                .push_manifest_if_covered(prepared.manifest(), None, &info)
                .await
        {
            return *outcome;
        }
        self.resume_with(root, ResumeSource::File(&payload), Some(&journal))
            .await
    }

    async fn publish_private(&self, prepared: PreparedPrivate) -> IngestOutcome {
        let root = prepared.merkle_root();
        let root_hex = hex0x(&root);
        // Owner, seal and manifest first: a directory this account cannot
        // open, or one changed after preparation, sends nothing.
        let unsealed = match prepared.unseal(&self.signing_key_seed, self.my_addr) {
            Ok(u) => u,
            Err(e) => return publish_failed(None, e.context("publish: nothing was sent")),
        };
        let journal = match PublishJournal::open(prepared.dir(), root) {
            Ok(j) => j,
            Err(e) => {
                return publish_failed(
                    Some(unsealed.manifest),
                    e.context("publish: nothing was sent"),
                );
            }
        };
        let info = match self.rpc.storage_get_file_info_v2(&root_hex).await {
            Ok(info) => info,
            Err(e) => {
                return publish_failed(
                    Some(unsealed.manifest),
                    e.context(format!(
                        "publish: storage_getFileInfoV2({root_hex}) failed; nothing was sent"
                    )),
                );
            }
        };
        let Some(info) = info else {
            if let Err(e) = self.private_preflight().await {
                return publish_failed(Some(unsealed.manifest), e);
            }
            return self
                .run_private_upload(
                    PrivateUpload {
                        manifest: unsealed.manifest,
                        ciphertext: &unsealed.ciphertext,
                        encrypted_manifest_bytes: unsealed.encrypted_manifest_bytes,
                        initial_access: unsealed.initial_access,
                        stored_size_bytes: unsealed.stored_size_bytes,
                    },
                    Some(&journal),
                )
                .await;
        };
        if let Err(e) = self.check_row(&info, &root_hex, true) {
            return publish_failed(Some(unsealed.manifest), e);
        }
        if info.lifecycle.is_pending()
            && let Err(outcome) = self
                .push_manifest_if_covered(
                    &unsealed.manifest,
                    Some(&unsealed.encrypted_manifest_bytes),
                    &info,
                )
                .await
        {
            return *outcome;
        }
        let upload = PreparedPrivateUpload {
            manifest: unsealed.manifest,
            ciphertext: unsealed.ciphertext,
            encrypted_manifest_bytes: unsealed.encrypted_manifest_bytes,
        };
        self.resume_with(root, ResumeSource::PreparedPrivate(upload), Some(&journal))
            .await
    }

    /// The checks [`Self::run_private`] makes before encrypting, made
    /// before a prepared Private file is registered: R is not 0, and V2 is
    /// enabled at the finalized height.
    async fn private_preflight(&self) -> Result<()> {
        if self.params.assignment_replication_factor == 0 {
            bail!(
                "publish: assignment_replication_factor is 0; refusing to register a file with \
                 no assignment targets. Nothing was sent."
            );
        }
        self.check_v2_enabled().await.map(drop)
    }

    /// A chain row for the root is usable only if this account registered
    /// it, with the preparation's visibility.
    fn check_row(&self, info: &StorageFileInfoV2, root_hex: &str, private: bool) -> Result<()> {
        if info.owner != self.my_addr_base58 {
            bail!(
                "publish: {root_hex} is registered on chain by {}, not by this account ({}). \
                 Nothing was sent.",
                info.owner,
                self.my_addr_base58
            );
        }
        let (row, prepared) = match private {
            false => ("Private", "Public"),
            true => ("Public", "Private"),
        };
        if info.visibility.is_private() != private {
            bail!(
                "publish: {root_hex} is registered on chain as {row}, but this is a {prepared} \
                 preparation. Nothing was sent."
            );
        }
        Ok(())
    }

    /// For a Pending file the chain reports fully covered, push the
    /// manifest (`override_bytes`, or `manifest` as CBOR) to every assigned
    /// archive before [`Self::resume`], which goes straight to activation
    /// in that case. Archives accept a manifest they already hold. Any
    /// other coverage answer is left to resume, which reports it.
    async fn push_manifest_if_covered(
        &self,
        manifest: &DataManifest,
        override_bytes: Option<&[u8]>,
        info: &StorageFileInfoV2,
    ) -> Result<(), Box<IngestOutcome>> {
        let root = manifest.merkle_root;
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
        self.s3_push_manifest(manifest, &assigned, override_bytes.map(<[u8]>::to_vec))
            .await
            .map_err(needs_action)
    }

    /// Sign (with the current nonce, or the nonce a set-aside pins), record
    /// and broadcast the transaction `build` makes, or settle the one
    /// already recorded for `kind`, and wait until it finalizes. See the
    /// table in the [module docs](crate::ingest_v2::offline).
    pub(super) async fn submit_journaled<F>(
        &self,
        journal: &PublishJournal,
        kind: JournaledTx,
        build: F,
    ) -> Result<(String, u64), SubmitError>
    where
        F: Fn(u64, u128) -> Result<String> + Send + Sync,
    {
        let op = kind.op();
        let mut generation = journal.generation(kind).map_err(SubmitError::unconfirmed)?;
        let recorded = journal
            .read_record(kind, generation)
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
                         A new {op} would pay another fee, so none is signed automatically. \
                         `sum-node publish-recover --kind {}` sets the record aside once the \
                         chain shows it cannot execute later.",
                        rec.tx_hash,
                        rec.nonce,
                        kind.name()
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
                    self.set_aside_dropped(journal, kind, generation, &rec)
                        .await?;
                    generation += 1;
                }
            }
        }

        // A record that was set aside may pin its replacement's nonce.
        let (pinned, replaced) = journal
            .replacement_terms(kind, generation)
            .map_err(SubmitError::not_sent)?;
        let nonce = self
            .rpc
            .get_nonce(&self.my_addr_base58)
            .await
            .map_err(SubmitError::not_sent)?;
        if let Some(pinned) = pinned
            && nonce != pinned
        {
            return Err(SubmitError::not_sent(anyhow!(
                "{op}: the previous {op} was set aside on condition that its replacement uses \
                 the same nonce {pinned}, so that at most one of them can execute, but the \
                 account's nonce is now {nonce}. Nothing was sent. `sum-node publish-recover \
                 --kind {} --witness <tx>` lifts that condition given the finalized \
                 transaction of this account that used nonce {pinned}.",
                kind.name()
            )));
        }
        let signed = |fee: u128| -> Result<(String, String), SubmitError> {
            let tx_hex = build(nonce, fee).map_err(SubmitError::not_sent)?;
            let tx_hash = SignedTransaction::from_hex(&tx_hex)
                .map_err(|e| {
                    SubmitError::not_sent(anyhow!("{op}: built transaction does not decode: {e}"))
                })?
                .hash()
                .to_hex();
            Ok((tx_hex, tx_hash))
        };
        let (mut tx_hex, mut tx_hash) = signed(self.params.fee_per_tx)?;
        // A replacement at the same nonce and fee would be the same bytes as
        // the transaction set aside, whose receipt, kept by hash, would
        // then stand for both. One more base unit of fee makes it a
        // different transaction; they still share one nonce.
        if replaced.as_deref() == Some(tx_hash.as_str()) {
            (tx_hex, tx_hash) = signed(self.params.fee_per_tx + 1)?;
        }
        let rec = RecordedTx {
            kind: kind.name().to_string(),
            merkle_root: hex0x(&journal.merkle_root()),
            nonce,
            tx_hash,
            tx_hex,
        };
        journal
            .record(kind, generation, &rec)
            .map_err(SubmitError::not_sent)?;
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

    /// A `Dropped` record is set aside only while the account's nonce is
    /// still the recorded one, and its replacement is pinned to that nonce:
    /// the dropped bytes can be sent again by anyone, so the two must
    /// compete for one nonce. An audited set-aside record is written.
    async fn set_aside_dropped(
        &self,
        journal: &PublishJournal,
        kind: JournaledTx,
        generation: u32,
        rec: &RecordedTx,
    ) -> Result<(), SubmitError> {
        let op = kind.op();
        let nonce = self
            .rpc
            .get_nonce(&self.my_addr_base58)
            .await
            .map_err(SubmitError::unconfirmed)?;
        if nonce != rec.nonce {
            return Err(SubmitError::unconfirmed(anyhow!(
                "{op} {} (nonce {}, recorded in the journal) was dropped, and the account's \
                 nonce is now {nonce}. Nothing is signed automatically. `sum-node \
                 publish-recover --kind {} --witness <tx>` sets the record aside given a \
                 finalized transaction of this account at nonce {} or above.",
                rec.tx_hash,
                rec.nonce,
                kind.name(),
                rec.nonce
            )));
        }
        let finalized_height = self
            .rpc
            .chain_get_block_height()
            .await
            .map_err(SubmitError::unconfirmed)?
            .height;
        let set_aside = self.set_aside_record(
            kind,
            generation,
            rec,
            SetAsideRule::DroppedSameNonce,
            Some(rec.nonce),
            SetAsideEvidence {
                status: status_json(&TxStatusV2::Dropped),
                finalized_height,
                account_nonce: nonce,
                witness: None,
            },
        );
        let path = journal
            .write_set_aside(kind, &set_aside)
            .map_err(SubmitError::unconfirmed)?;
        warn!(
            tx_hash = %rec.tx_hash,
            nonce = rec.nonce,
            set_aside = %path.display(),
            "{op}: recorded transaction was dropped; signing one new one at the same nonce"
        );
        Ok(())
    }

    fn set_aside_record(
        &self,
        kind: JournaledTx,
        generation: u32,
        rec: &RecordedTx,
        rule: SetAsideRule,
        replacement_nonce: Option<u64>,
        evidence: SetAsideEvidence,
    ) -> SetAsideRecord {
        SetAsideRecord {
            kind: kind.name().to_string(),
            merkle_root: rec.merkle_root.clone(),
            generation,
            tx_hash: rec.tx_hash.clone(),
            nonce: rec.nonce,
            account: self.my_addr_base58.clone(),
            chain_id: self.params.chain_id,
            rule: rule.name().to_string(),
            replacement_nonce,
            evidence,
            decided_at_unix_secs: recovery::unix_secs(),
        }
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
                 signed automatically. `sum-node publish-recover --kind {}` sets the record \
                 aside once the chain shows it cannot execute later.",
                kind.name()
            ))),
            Err(TxWaitError::Dropped) => Err(SubmitError::rejected(anyhow!(
                "{op} {tx_hash} dropped; publishing again signs one new {op} at the same nonce \
                 if the account has not used it"
            ))),
            Err(TxWaitError::Timeout { last_status }) => {
                let resend = resend_error
                    .map(|e| format!("; sending it again was refused: {e:#}"))
                    .unwrap_or_default();
                Err(SubmitError::unconfirmed(anyhow!(
                    "{op} {tx_hash} timeout, last status: {last_status:?}{resend}. It is \
                     recorded in the journal and is not signed again while it can still \
                     execute; publish again to keep waiting. If another transaction of this \
                     account used its nonce, `sum-node publish-recover --kind {} --witness \
                     <tx>` sets it aside.",
                    kind.name()
                )))
            }
            Err(TxWaitError::Rpc(e)) => Err(SubmitError::unconfirmed(e)),
        }
    }
}

/// [`IngestOutcome::Failed`] at registration: nothing was registered by
/// this call.
fn publish_failed(manifest: Option<DataManifest>, source: anyhow::Error) -> IngestOutcome {
    IngestOutcome::Failed {
        stage: IngestStage::Register,
        manifest,
        source,
    }
}

/// A transaction status as JSON, for a set-aside record.
fn status_json(status: &TxStatusV2) -> serde_json::Value {
    serde_json::to_value(status).unwrap_or(serde_json::Value::Null)
}

// ── Files ───────────────────────────────────────────────────────────────────

/// The UTF-8 file name of `src`, checked to be one safe path component.
fn utf8_file_name(src: &Path) -> Result<&str> {
    let file_name = src
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| anyhow!("prepare: {} has no UTF-8 file name", src.display()))?;
    check_file_name(file_name).context("prepare")?;
    Ok(file_name)
}

/// The directory a prepared directory is staged in: its parent.
fn parent_of(dir: &Path) -> &Path {
    match dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Rename the complete, synced staging directory to `dir` (which must not
/// exist or be empty: on Unix, `rename` replaces an empty directory), then
/// sync the parent.
fn move_into_place(staging: tempfile::TempDir, dir: &Path) -> Result<()> {
    fs::rename(staging.path(), dir).with_context(|| {
        format!(
            "prepare: move {} into place at {}",
            staging.path().display(),
            dir.display()
        )
    })?;
    // The staging name no longer exists; keep `TempDir` from removing it.
    let _ = staging.keep();
    sync_dir(parent_of(dir))
}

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

/// Create `path`, which must not exist, for writing; mode 0600 on Unix.
fn create_new_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Create `path` (which must not exist; mode 0600 on Unix), fill it with
/// `write`, and sync it.
fn write_new_file(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let mut file = create_new_private_file(path)?;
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

/// The contents of `path`, or `None` if it does not exist.
fn read_if_exists(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("journal: read {}", path.display())),
    }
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
