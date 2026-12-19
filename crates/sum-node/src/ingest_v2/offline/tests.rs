//! Offline preparation and restart-safe publication, against an in-process
//! chain and network that keep state. A transaction executes once per
//! nonce, is charged its fee whether it succeeds or fails, and changes the
//! file's row; an archive holds what was pushed to it, and the chain counts
//! a chunk covered once every assigned archive holds it.
//!
//! A *kill* drops the publish future at a chosen point, as a stopped
//! process would end: no code after that point runs. The next call starts
//! from a new pipeline and an empty network queue, sharing only the chain,
//! the archives and the prepared directory.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use ed25519_dalek::SigningKey;
use sum_net::{
    OutboundOrigin, OutboundRequestKind, PeerId, ShardResponseV2, SumNetEvent, l1_address_base58,
    l1_address_from_base58,
};
use sum_types::rpc_types::{
    AccessEntryV2, AssignmentCoverageV2, BlockHeightInfo, LifecycleV2, NodeRecordInfo,
    TransactionInfoV2, VisibilityV2,
};
use sumchain_wire::Address;

use super::*;
use crate::assignment_attestor::AttestorRpc;
use crate::ingest_v2::IngestParams;
use crate::push_validator::V2RpcClient;
use crate::tx_wait::TxStatusSource;

mod private;
mod recovery;

const CHAIN_ID: u64 = 31337;
const FEE: u128 = 1_000;
const DEPOSIT: u64 = 5_000;
const OWNER_SEED: [u8; 32] = [7; 32];
const OTHER_SEED: [u8; 32] = [9; 32];
const ARCHIVES: u8 = 5;
/// Four chunks, the last one short.
const FILE_LEN: usize = 3 * 1_048_576 + 100;
const CHUNKS: u32 = 4;

fn addr_of(seed: [u8; 32]) -> [u8; 20] {
    let pubkey = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
    *Address::from_public_key(&pubkey).as_bytes()
}

fn data(salt: u8) -> Vec<u8> {
    (0..FILE_LEN)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(salt))
        .collect()
}

fn params() -> IngestParams {
    IngestParams {
        assignment_replication_factor: u32::from(ARCHIVES),
        max_chunk_indices_per_tx: 65_536,
        max_chunk_count_per_file: 1_048_576,
        chain_id: CHAIN_ID,
        fee_per_tx: FEE,
        fee_deposit: DEPOSIT,
        poll_interval: Duration::from_millis(5),
        activation_wait_secs: Duration::from_millis(500),
        finality_timeout: Duration::from_millis(300),
        push_retries: 1,
        push_wait_secs: Duration::from_secs(2),
        manifest_push_wait_secs: Duration::from_secs(2),
        discovery_timeout: Duration::from_millis(200),
        activation_grace_blocks: 50,
        v2_enabled_from_height: Some(0),
    }
}

// ── The in-process chain and network ────────────────────────────────────────

/// Where a publication is killed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trap {
    /// Submission of this kind of transaction, before the node accepts it.
    BeforeAccept(JournaledTx),
    /// The first status read of this kind of transaction, after it executed.
    AfterExecute(JournaledTx),
    /// The chunk push with this index (counted over the whole test), before
    /// the archive stores the chunk.
    ChunkPush(usize),
    /// The manifest push with this index, before the archive stores it.
    ManifestPush(usize),
    /// The coverage read with this index.
    Coverage(usize),
}

#[derive(Debug, Clone)]
struct Executed {
    kind: JournaledTx,
    nonce: u64,
    ok: bool,
}

#[derive(Default)]
struct State {
    height: u64,
    nonces: HashMap<[u8; 20], u64>,
    fees: u128,
    deposits: u64,
    files: HashMap<String, StorageFileInfoV2>,
    statuses: HashMap<String, (JournaledTx, TxStatusV2)>,
    executed: Vec<Executed>,
    /// Every submission, accepted or not.
    sends: Vec<(JournaledTx, String)>,
    holdings: HashMap<[u8; 20], BTreeSet<u32>>,
    manifests: HashSet<[u8; 20]>,
    chunk_pushes: Vec<([u8; 20], u32)>,
    manifest_pushes: Vec<[u8; 20]>,
    /// The bytes of each chunk pushed, by index (the same for every archive).
    chunk_bytes: HashMap<u32, Vec<u8>>,
    /// The manifest bytes each archive holds.
    manifest_bytes: HashMap<[u8; 20], Vec<u8>>,
    /// `get_transaction` answers.
    txs: HashMap<String, TransactionInfoV2>,
    coverage_reads: usize,
    trap: Option<Trap>,
}

impl State {
    fn covered(&self, archives: &[([u8; 20], PeerId)], chunk: u32) -> bool {
        archives
            .iter()
            .all(|(a, _)| self.holdings.get(a).is_some_and(|h| h.contains(&chunk)))
    }

    fn sends_of(&self, kind: JournaledTx) -> Vec<String> {
        self.sends
            .iter()
            .filter(|(k, _)| *k == kind)
            .map(|(_, hex)| hex.clone())
            .collect()
    }
}

struct World {
    state: StdMutex<State>,
    events: StdMutex<VecDeque<SumNetEvent>>,
    event_ready: tokio::sync::Notify,
    tripped: tokio::sync::Notify,
    archives: Vec<([u8; 20], PeerId)>,
}

struct StaticPeers(HashMap<[u8; 20], PeerId>);

impl PeerResolver for StaticPeers {
    fn resolve(&self, addr: &[u8; 20]) -> Option<PeerId> {
        self.0.get(addr).copied()
    }
}

impl World {
    fn new() -> Arc<Self> {
        let archives = (0..ARCHIVES)
            .map(|i| {
                let peer = sum_net::Keypair::generate_ed25519().public().to_peer_id();
                ([0xA0 + i; 20], peer)
            })
            .collect();
        Arc::new(Self {
            state: StdMutex::new(State {
                height: 100,
                ..State::default()
            }),
            events: StdMutex::new(VecDeque::new()),
            event_ready: tokio::sync::Notify::new(),
            tripped: tokio::sync::Notify::new(),
            archives,
        })
    }

    fn pipeline(self: &Arc<Self>, seed: [u8; 32]) -> IngestPipeline<World, World, StaticPeers> {
        IngestPipeline::new(
            self.clone(),
            self.clone(),
            Arc::new(StaticPeers(self.archives.iter().copied().collect())),
            seed,
            addr_of(seed),
            params(),
        )
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn trip(&self, at: Trap) -> bool {
        let mut s = self.state();
        if s.trap == Some(at) {
            s.trap = None;
            true
        } else {
            false
        }
    }

    /// Stop here for good; the test drops the future.
    async fn hang<T>(&self) -> T {
        self.tripped.notify_one();
        std::future::pending().await
    }

    fn archive_of(&self, peer: &PeerId) -> [u8; 20] {
        self.archives
            .iter()
            .find(|(_, p)| p == peer)
            .map(|(a, _)| *a)
            .expect("push to a known archive")
    }

    fn deliver(&self, event: SumNetEvent) {
        self.events.lock().unwrap().push_back(event);
        self.event_ready.notify_one();
    }

    /// Another transaction from `seed`'s account uses its next nonce and
    /// finalizes. Returns its hash, which `get_transaction` knows.
    fn use_nonce(&self, seed: [u8; 32]) -> String {
        let mut s = self.state();
        let addr = addr_of(seed);
        let nonce = s.nonces.get(&addr).copied().unwrap_or(0);
        s.nonces.insert(addr, nonce + 1);
        s.fees += FEE;
        s.height += 1;
        let height = s.height;
        let hash = hex0x(blake3::hash(&[&addr[..], &nonce.to_be_bytes()[..]].concat()).as_bytes());
        s.txs.insert(
            hash.clone(),
            TransactionInfoV2 {
                hash: hash.clone(),
                from: l1_address_base58(&addr),
                nonce,
                chain_id: CHAIN_ID,
                block_height: Some(height),
            },
        );
        // Recorded under a kind only so that the status lookup finds it;
        // no trap names it.
        s.statuses.insert(
            hash.clone(),
            (
                JournaledTx::Register,
                TxStatusV2::Finalized {
                    block_height: height,
                },
            ),
        );
        hash
    }

    fn set_status(&self, tx_hash: &str, kind: JournaledTx, status: TxStatusV2) {
        self.state()
            .statuses
            .insert(tx_hash.to_string(), (kind, status));
    }

    /// Chunks some assigned archive does not hold.
    fn missing(&self) -> BTreeSet<u32> {
        let s = self.state();
        (0..CHUNKS)
            .filter(|c| !s.covered(&self.archives, *c))
            .collect()
    }
}

#[async_trait]
impl V2RpcClient for World {
    async fn storage_get_file_info_v2(&self, root_hex: &str) -> Result<Option<StorageFileInfoV2>> {
        Ok(self.state().files.get(root_hex).cloned())
    }

    async fn storage_get_active_nodes_at_height(
        &self,
        _height: u64,
    ) -> Result<Vec<NodeRecordInfo>> {
        Ok(self
            .archives
            .iter()
            .map(|(a, _)| NodeRecordInfo {
                address: l1_address_base58(a),
                role: "ArchiveNode".into(),
                staked_balance: 1_000_000_000,
                status: "Active".into(),
                registered_at: 1,
            })
            .collect())
    }

    async fn latest_assignment_epoch(&self, _root_hex: &str) -> Result<Option<u64>> {
        Ok(None)
    }
}

#[async_trait]
impl TxStatusSource for World {
    async fn get_transaction_status(&self, tx_hash: &str) -> Result<TxStatusV2> {
        let kind = self.state().statuses.get(tx_hash).map(|(k, _)| *k);
        if let Some(kind) = kind
            && self.trip(Trap::AfterExecute(kind))
        {
            return self.hang().await;
        }
        Ok(self
            .state()
            .statuses
            .get(tx_hash)
            .map_or(TxStatusV2::Unknown, |(_, st)| st.clone()))
    }
}

#[async_trait]
impl AttestorRpc for World {
    async fn send_raw_transaction(&self, hex: &str) -> Result<String> {
        let signed =
            SignedTransaction::from_hex(hex).map_err(|e| anyhow!("invalid transaction: {e}"))?;
        let hash = signed.hash().to_hex();
        let TxInner::V2(tx) = &signed.inner else {
            bail!("not a V2 transaction");
        };
        let TxPayload::StorageMetadataV2(d) = &tx.payload else {
            bail!("unexpected payload");
        };
        let kind = match &d.operation {
            StorageMetadataOperationV2::RegisterFilePendingV2 { .. } => JournaledTx::Register,
            StorageMetadataOperationV2::ActivateFileV2 { .. } => JournaledTx::Activate,
            other => bail!("unexpected operation {other:?}"),
        };
        self.state().sends.push((kind, hex.to_string()));
        if self.trip(Trap::BeforeAccept(kind)) {
            return self.hang().await;
        }

        let mut s = self.state();
        if s.statuses
            .get(&hash)
            .is_some_and(|(_, st)| *st != TxStatusV2::Dropped)
        {
            bail!("transaction {hash} is already known");
        }
        let sender = *tx.from.as_bytes();
        let expected = s.nonces.get(&sender).copied().unwrap_or(0);
        if tx.nonce != expected {
            bail!("invalid nonce: expected {expected}, got {}", tx.nonce);
        }
        // Executed: the nonce is used and the fee charged, whatever the result.
        s.nonces.insert(sender, expected + 1);
        s.fees += tx.fee;
        s.height += 1;
        let height = s.height;
        let owner = l1_address_base58(&sender);
        let result: Result<(), String> = match &d.operation {
            StorageMetadataOperationV2::RegisterFilePendingV2 {
                merkle_root,
                plaintext_size_bytes,
                stored_size_bytes,
                chunk_count,
                fee_deposit,
                visibility,
                initial_access,
            } => {
                let key = hex0x(merkle_root.as_bytes());
                if s.files.contains_key(&key) {
                    Err("RegisterFilePendingV2 validity check failed".into())
                } else {
                    s.deposits += fee_deposit;
                    let row = StorageFileInfoV2 {
                        merkle_root: key.clone(),
                        owner,
                        plaintext_size_bytes: *plaintext_size_bytes,
                        stored_size_bytes: *stored_size_bytes,
                        chunk_count: *chunk_count,
                        fee_pool: *fee_deposit,
                        created_at: height,
                        activated_at_height: None,
                        abandoned_at_height: None,
                        assignment_height: height,
                        visibility: VisibilityV2(*visibility),
                        lifecycle: LifecycleV2::PENDING,
                        access_list: initial_access
                            .iter()
                            .map(|e| AccessEntryV2 {
                                address: l1_address_base58(e.address.as_bytes()),
                                encrypted_key_bundle: e
                                    .encrypted_key_bundle
                                    .as_ref()
                                    .map(|b| hex0x(&b.0)),
                                expires_at: e.expires_at,
                            })
                            .collect(),
                    };
                    s.files.insert(key, row);
                    Ok(())
                }
            }
            StorageMetadataOperationV2::ActivateFileV2 { merkle_root } => {
                let key = hex0x(merkle_root.as_bytes());
                let covered = s
                    .files
                    .get(&key)
                    .is_some_and(|row| (0..row.chunk_count).all(|c| s.covered(&self.archives, c)));
                match s.files.get_mut(&key) {
                    Some(row) if row.owner == owner && row.lifecycle.is_pending() && covered => {
                        row.lifecycle = LifecycleV2::ACTIVE;
                        row.activated_at_height = Some(height);
                        Ok(())
                    }
                    _ => Err("ActivateFileV2 validity check failed".into()),
                }
            }
            _ => unreachable!("kind checked above"),
        };
        s.executed.push(Executed {
            kind,
            nonce: tx.nonce,
            ok: result.is_ok(),
        });
        s.txs.insert(
            hash.clone(),
            TransactionInfoV2 {
                hash: hash.clone(),
                from: l1_address_base58(&sender),
                nonce: tx.nonce,
                chain_id: tx.chain_id,
                block_height: Some(height),
            },
        );
        let status = match result {
            Ok(()) => TxStatusV2::Finalized {
                block_height: height,
            },
            Err(reason) => TxStatusV2::Failed {
                block_height: Some(height),
                reason,
            },
        };
        s.statuses.insert(hash.clone(), (kind, status));
        Ok(hash)
    }
}

#[async_trait]
impl V2IngestRpc for World {
    async fn storage_get_assignment_coverage_v2(
        &self,
        root_hex: &str,
        missing_offset: Option<u32>,
        _missing_limit: Option<u32>,
    ) -> Result<Option<AssignmentCoverageV2>> {
        let n = {
            let mut s = self.state();
            s.coverage_reads += 1;
            s.coverage_reads - 1
        };
        if self.trip(Trap::Coverage(n)) {
            return self.hang().await;
        }
        let s = self.state();
        let Some(row) = s.files.get(root_hex) else {
            return Ok(None);
        };
        let count = row.chunk_count;
        let covered_count = (0..count).filter(|c| s.covered(&self.archives, *c)).count() as u32;
        let from = missing_offset.unwrap_or(0);
        Ok(Some(AssignmentCoverageV2 {
            chunk_count: count,
            covered_count,
            can_activate_now: covered_count == count,
            missing_total: count - covered_count,
            missing_offset: from,
            missing_indices: (from..count)
                .filter(|c| !s.covered(&self.archives, *c))
                .collect(),
            per_archive: vec![],
            assignment_epochs: vec![],
            latest_assignment_epoch: 0,
            reassignment_needed: false,
            per_epoch: vec![],
        }))
    }

    async fn chain_get_block_height(&self) -> Result<BlockHeightInfo> {
        Ok(BlockHeightInfo {
            height: self.state().height,
            finality: "finalized".into(),
        })
    }

    async fn get_nonce(&self, addr_base58: &str) -> Result<u64> {
        let addr = l1_address_from_base58(addr_base58)?;
        Ok(self.state().nonces.get(&addr).copied().unwrap_or(0))
    }

    async fn v1_root_registered(&self, _root_hex: &str) -> Result<bool> {
        Ok(false)
    }

    async fn get_transaction_info(&self, tx_hash: &str) -> Result<Option<TransactionInfoV2>> {
        Ok(self.state().txs.get(tx_hash).cloned())
    }
}

#[async_trait]
impl V2IngestNet for World {
    async fn push_chunk_v2(
        &self,
        peer_id: PeerId,
        data: Vec<u8>,
        merkle_root: [u8; 32],
        chunk_index: u32,
        _merkle_path: Vec<[u8; 32]>,
    ) -> Result<()> {
        let n = self.state().chunk_pushes.len();
        if self.trip(Trap::ChunkPush(n)) {
            return self.hang().await;
        }
        let archive = self.archive_of(&peer_id);
        {
            let mut s = self.state();
            s.chunk_pushes.push((archive, chunk_index));
            s.holdings.entry(archive).or_default().insert(chunk_index);
            s.chunk_bytes.insert(chunk_index, data);
        }
        self.deliver(SumNetEvent::ShardReceivedV2 {
            peer_id,
            response: ShardResponseV2::PushAck {
                merkle_root,
                chunk_index,
                error: None,
            },
            origin: OutboundOrigin::new(
                peer_id,
                OutboundRequestKind::V2Push {
                    merkle_root,
                    chunk_index,
                },
            ),
        });
        Ok(())
    }

    async fn push_manifest_v2(
        &self,
        peer_id: PeerId,
        merkle_root: [u8; 32],
        manifest_bytes: Vec<u8>,
    ) -> Result<()> {
        let n = self.state().manifest_pushes.len();
        if self.trip(Trap::ManifestPush(n)) {
            return self.hang().await;
        }
        let archive = self.archive_of(&peer_id);
        {
            let mut s = self.state();
            s.manifest_pushes.push(archive);
            s.manifests.insert(archive);
            s.manifest_bytes.insert(archive, manifest_bytes);
        }
        self.deliver(SumNetEvent::ShardReceivedV2 {
            peer_id,
            response: ShardResponseV2::ManifestPushAck {
                merkle_root,
                error: None,
            },
            origin: OutboundOrigin::new(
                peer_id,
                OutboundRequestKind::V2ManifestPush { merkle_root },
            ),
        });
        Ok(())
    }

    async fn next_event(&self) -> Option<SumNetEvent> {
        loop {
            let event = self.events.lock().unwrap().pop_front();
            if let Some(event) = event {
                return Some(event);
            }
            self.event_ready.notified().await;
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────────

enum Run {
    Done(Box<IngestOutcome>),
    Killed,
}

/// One publication of `dir` by `seed`'s account, from a new pipeline and an
/// empty network queue, killed at `trap` if it gets there.
async fn publish(world: &Arc<World>, seed: [u8; 32], dir: &Path, trap: Option<Trap>) -> Run {
    world.events.lock().unwrap().clear();
    world.state().trap = trap;
    let pipeline = world.pipeline(seed);
    let run = async {
        tokio::select! {
            biased;
            () = world.tripped.notified() => Run::Killed,
            outcome = pipeline.publish_prepared(dir) => Run::Done(Box::new(outcome)),
        }
    };
    let run = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("publish neither finished nor reached its trap");
    world.state().trap = None;
    run
}

async fn publish_done(world: &Arc<World>, seed: [u8; 32], dir: &Path) -> IngestOutcome {
    match publish(world, seed, dir, None).await {
        Run::Done(outcome) => *outcome,
        Run::Killed => unreachable!("no trap set"),
    }
}

fn prepare(tmp: &tempfile::TempDir, salt: u8) -> PreparedPublic {
    PreparedPublic::create_from_bytes("clip.bin", &data(salt), &tmp.path().join("prepared"))
        .unwrap()
}

fn recorded(prepared: &PreparedPublic, kind: JournaledTx) -> RecordedTx {
    recorded_in(prepared.dir(), kind, 0)
}

/// The record of `kind` and `generation` in the prepared directory `dir`.
fn recorded_in(dir: &Path, kind: JournaledTx, generation: u32) -> RecordedTx {
    let name = match generation {
        0 => format!("{}.json", kind.name()),
        g => format!("{}.{g}.json", kind.name()),
    };
    serde_json::from_slice(&fs::read(dir.join(JOURNAL_DIR).join(name)).unwrap()).unwrap()
}

/// The names of the files in `dir`'s journal, sorted.
fn journal_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir.join(JOURNAL_DIR))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| !n.starts_with(".record-"))
        .collect();
    names.sort();
    names
}

/// The file is Active and replicated, the account paid for exactly one
/// registration and one activation (plus `other_txs` transactions of its
/// own), and the deposit was taken once.
fn assert_published_once(world: &World, root: &[u8; 32], label: &str, other_txs: u64) {
    assert_published_once_paying(world, root, label, other_txs, 0);
}

/// [`assert_published_once`], with `extra_fee` paid on top of the fees of
/// the transactions counted (a same-nonce replacement pays one more base
/// unit than the transaction it replaces).
fn assert_published_once_paying(
    world: &World,
    root: &[u8; 32],
    label: &str,
    other_txs: u64,
    extra_fee: u128,
) {
    let s = world.state();
    let row = s
        .files
        .get(&hex0x(root))
        .unwrap_or_else(|| panic!("{label}: the root is not registered"));
    assert!(
        row.lifecycle.is_active(),
        "{label}: lifecycle {:?}",
        row.lifecycle
    );
    let ok = |kind| s.executed.iter().filter(|e| e.kind == kind && e.ok).count();
    assert_eq!(ok(JournaledTx::Register), 1, "{label}: {:?}", s.executed);
    assert_eq!(ok(JournaledTx::Activate), 1, "{label}: {:?}", s.executed);
    assert_eq!(s.executed.len(), 2, "{label}: executed {:?}", s.executed);
    assert_eq!(
        s.fees,
        (2 + u128::from(other_txs)) * FEE + extra_fee,
        "{label}: fees"
    );
    assert_eq!(s.deposits, DEPOSIT, "{label}: deposits");
    assert_eq!(
        s.nonces.get(&addr_of(OWNER_SEED)).copied(),
        Some(2 + other_txs),
        "{label}: nonce"
    );
    for (archive, _) in &world.archives {
        assert_eq!(
            s.holdings.get(archive).map(BTreeSet::len),
            Some(CHUNKS as usize),
            "{label}: archive holdings"
        );
        assert!(
            s.manifests.contains(archive),
            "{label}: an archive lacks the manifest"
        );
    }
}

/// What had happened when the kill came.
struct AtKill {
    sends: usize,
    chunk_pushes: usize,
    manifest_pushes: usize,
    missing: BTreeSet<u32>,
}

/// Kill a publication of a Public preparation at `trap`, publish again,
/// check the result, and check that a third publication sends and pushes
/// nothing.
async fn kill_and_resume(
    trap: Trap,
) -> (
    Arc<World>,
    PathBuf,
    AtKill,
    IngestOutcome,
    tempfile::TempDir,
) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = prepare(&tmp, 1).dir().to_path_buf();
    let (world, at_kill, outcome) = kill_and_resume_dir(trap, &dir).await;
    (world, dir, at_kill, outcome, tmp)
}

/// [`kill_and_resume`] for the prepared directory `dir`, of either
/// visibility.
async fn kill_and_resume_dir(trap: Trap, dir: &Path) -> (Arc<World>, AtKill, IngestOutcome) {
    let world = World::new();
    let root = Prepared::open(dir).unwrap().merkle_root();
    let label = format!("{trap:?} in {}", dir.display());
    assert!(
        matches!(
            publish(&world, OWNER_SEED, dir, Some(trap)).await,
            Run::Killed
        ),
        "{label}: the publication finished without reaching the trap"
    );
    let missing = world.missing();
    let at_kill = {
        let s = world.state();
        AtKill {
            sends: s.sends.len(),
            chunk_pushes: s.chunk_pushes.len(),
            manifest_pushes: s.manifest_pushes.len(),
            missing,
        }
    };

    let outcome = publish_done(&world, OWNER_SEED, dir).await;
    assert!(
        matches!(
            outcome,
            IngestOutcome::Activated { .. }
                | IngestOutcome::ResumedActivated { .. }
                | IngestOutcome::ActivatedOnChain { .. }
        ),
        "{label}: {outcome:?}"
    );
    assert_published_once(&world, &root, &label, 0);

    let (sends, pushes, manifests) = {
        let s = world.state();
        (s.sends.len(), s.chunk_pushes.len(), s.manifest_pushes.len())
    };
    let again = publish_done(&world, OWNER_SEED, dir).await;
    assert!(
        matches!(again, IngestOutcome::ActivatedOnChain { .. }),
        "{label}: {again:?}"
    );
    let s = world.state();
    assert_eq!(
        (s.sends.len(), s.chunk_pushes.len(), s.manifest_pushes.len()),
        (sends, pushes, manifests),
        "{label}: publishing a published directory sent or pushed something"
    );
    drop(s);
    (world, at_kill, outcome)
}

// ── Preparation ─────────────────────────────────────────────────────────────

fn files_of(dir: &Path) -> Vec<(String, Vec<u8>)> {
    [DESCRIPTOR_FILE, MANIFEST_FILE, "payload/clip.bin"]
        .iter()
        .map(|name| (name.to_string(), fs::read(dir.join(name)).unwrap()))
        .collect()
}

#[test]
fn preparation_is_deterministic() {
    let tmp = tempfile::tempdir().unwrap();
    let src_dir = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("clip.bin");
    fs::write(&src, data(1)).unwrap();

    let a = PreparedPublic::create_from_bytes("clip.bin", &data(1), &tmp.path().join("a")).unwrap();
    let b = PreparedPublic::create_from_bytes("clip.bin", &data(1), &tmp.path().join("b")).unwrap();
    let c = PreparedPublic::create_from_file(&src, &tmp.path().join("c")).unwrap();

    let (_, chunked) = BinaryChunker::chunk_file(&src).unwrap();
    for p in [&a, &b, &c] {
        assert_eq!(p.merkle_root(), chunked.merkle_root);
        assert_eq!(p.manifest().chunk_count, CHUNKS);
        assert_eq!(p.manifest().file_name, "clip.bin");
    }
    assert_eq!(files_of(a.dir()), files_of(b.dir()));
    assert_eq!(files_of(a.dir()), files_of(c.dir()));

    let descriptor = String::from_utf8(fs::read(a.dir().join(DESCRIPTOR_FILE)).unwrap()).unwrap();
    assert!(
        descriptor.contains("\"format\": \"sum-node/prepared-public\""),
        "{descriptor}"
    );
    assert!(
        descriptor.contains(&format!("\"merkle_root\": \"{}\"", hex0x(&a.merkle_root()))),
        "{descriptor}"
    );

    let other =
        PreparedPublic::create_from_bytes("clip.bin", &data(2), &tmp.path().join("d")).unwrap();
    assert_ne!(other.merkle_root(), a.merkle_root());
}

#[test]
fn a_preparation_reopens_and_detects_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    let reopened = PreparedPublic::open(prepared.dir()).unwrap();
    assert_eq!(reopened.merkle_root(), prepared.merkle_root());
    assert_eq!(
        manifest_cbor(reopened.manifest()).unwrap(),
        fs::read(prepared.dir().join(MANIFEST_FILE)).unwrap()
    );

    let changed = |name: &str, edit: &dyn Fn(&mut Vec<u8>)| {
        let tmp = tempfile::tempdir().unwrap();
        let p = prepare(&tmp, 1);
        let path = p.dir().join(name);
        let mut bytes = fs::read(&path).unwrap();
        edit(&mut bytes);
        fs::write(&path, bytes).unwrap();
        format!("{:#}", PreparedPublic::open(p.dir()).unwrap_err())
    };
    let err = changed("payload/clip.bin", &|b| b[1_048_576] ^= 1);
    assert!(err.contains("the payload does not match"), "{err}");
    let err = changed(MANIFEST_FILE, &|b| b.push(0));
    assert!(err.contains("manifest.cbor does not match"), "{err}");
    let err = changed(DESCRIPTOR_FILE, &|b| {
        *b = String::from_utf8(b.clone())
            .unwrap()
            .replace("\"version\": 1", "\"version\": 2")
            .into_bytes()
    });
    assert!(err.contains("version 2"), "{err}");
}

#[test]
fn preparing_again_into_the_same_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("prepared");
    let first = PreparedPublic::create_from_bytes("clip.bin", &data(1), &dir).unwrap();
    let again = PreparedPublic::create_from_bytes("clip.bin", &data(1), &dir).unwrap();
    assert_eq!(again.merkle_root(), first.merkle_root());

    let err = PreparedPublic::create_from_bytes("clip.bin", &data(2), &dir).unwrap_err();
    assert!(
        format!("{err:#}").contains("different preparation"),
        "{err:#}"
    );

    let empty = tmp.path().join("empty");
    fs::create_dir(&empty).unwrap();
    PreparedPublic::create_from_bytes("clip.bin", &data(1), &empty).unwrap();

    let busy = tmp.path().join("busy");
    fs::create_dir(&busy).unwrap();
    fs::write(busy.join("notes.txt"), b"x").unwrap();
    let err = PreparedPublic::create_from_bytes("clip.bin", &data(1), &busy).unwrap_err();
    assert!(
        format!("{err:#}").contains("not a prepared directory"),
        "{err:#}"
    );

    // No staging directory is left behind.
    let mut names: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["busy", "empty", "prepared"]);
}

#[test]
fn preparation_refuses_empty_input_and_unsafe_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("prepared");
    let err = PreparedPublic::create_from_bytes("clip.bin", b"", &dir).unwrap_err();
    assert!(format!("{err:#}").contains("is empty"), "{err:#}");
    for name in ["", "..", "a/b", "../clip.bin"] {
        assert!(
            PreparedPublic::create_from_bytes(name, b"x", &dir).is_err(),
            "{name:?}"
        );
    }
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[test]
fn a_second_record_of_one_kind_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    let journal = PublishJournal::open(prepared.dir(), prepared.merkle_root()).unwrap();
    let rec = RecordedTx {
        kind: "register".into(),
        merkle_root: hex0x(&prepared.merkle_root()),
        nonce: 0,
        tx_hash: "0x01".into(),
        tx_hex: "00".into(),
    };
    journal.record(JournaledTx::Register, 0, &rec).unwrap();
    let other = RecordedTx {
        nonce: 1,
        ..rec.clone()
    };
    let err = journal
        .record(JournaledTx::Register, 0, &other)
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("recorded a RegisterFilePendingV2 first"),
        "{err:#}"
    );
    assert_eq!(journal.recorded(JournaledTx::Register).unwrap(), Some(rec));
    assert_eq!(journal.recorded(JournaledTx::Activate).unwrap(), None);
}

// ── Publication ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn publish_activates_and_publishing_again_sends_nothing() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);

    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    let IngestOutcome::Activated {
        merkle_root,
        register_tx_hash,
        activate_tx_hash,
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(merkle_root, prepared.merkle_root());
    assert_eq!(
        register_tx_hash,
        recorded(&prepared, JournaledTx::Register).tx_hash
    );
    assert_eq!(
        activate_tx_hash,
        recorded(&prepared, JournaledTx::Activate).tx_hash
    );
    assert_published_once(&world, &merkle_root, "first", 0);
    assert_eq!(
        world.state().chunk_pushes.len(),
        (CHUNKS * u32::from(ARCHIVES)) as usize
    );

    let sends = world.state().sends.len();
    let again = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert!(
        matches!(again, IngestOutcome::ActivatedOnChain { .. }),
        "{again:?}"
    );
    assert_eq!(world.state().sends.len(), sends);
}

#[tokio::test]
async fn kill_before_the_registration_reaches_the_node() {
    let (world, _, _, outcome, _tmp) =
        kill_and_resume(Trap::BeforeAccept(JournaledTx::Register)).await;
    assert!(
        matches!(outcome, IngestOutcome::Activated { .. }),
        "{outcome:?}"
    );
    // The recorded bytes were sent again, unchanged: same nonce, same hash.
    let sends = world.state().sends_of(JournaledTx::Register);
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0], sends[1]);
}

#[tokio::test]
async fn kill_after_the_registration_executes() {
    let (world, _, at_kill, outcome, _tmp) =
        kill_and_resume(Trap::AfterExecute(JournaledTx::Register)).await;
    assert!(
        matches!(outcome, IngestOutcome::ResumedActivated { .. }),
        "{outcome:?}"
    );
    assert_eq!(world.state().sends_of(JournaledTx::Register).len(), 1);
    assert_eq!(at_kill.chunk_pushes, 0);
}

#[tokio::test]
async fn kill_at_the_first_chunk_push() {
    let (world, _, at_kill, outcome, _tmp) = kill_and_resume(Trap::ChunkPush(0)).await;
    assert!(
        matches!(outcome, IngestOutcome::ResumedActivated { .. }),
        "{outcome:?}"
    );
    assert_eq!(at_kill.chunk_pushes, 0);
    assert_eq!(
        world.state().chunk_pushes.len(),
        (CHUNKS * u32::from(ARCHIVES)) as usize
    );
}

#[tokio::test]
async fn kill_midway_through_the_chunk_pushes() {
    let (world, _, at_kill, outcome, _tmp) = kill_and_resume(Trap::ChunkPush(7)).await;
    assert!(
        matches!(outcome, IngestOutcome::ResumedActivated { .. }),
        "{outcome:?}"
    );
    assert_eq!(at_kill.chunk_pushes, 7);
    assert_eq!(at_kill.missing, BTreeSet::from([1, 2, 3]));
    // After the restart, only the chunks the chain reported missing were
    // pushed, each once to each assigned archive.
    let s = world.state();
    let resumed = &s.chunk_pushes[at_kill.chunk_pushes..];
    let expected: BTreeSet<([u8; 20], u32)> = world
        .archives
        .iter()
        .flat_map(|(a, _)| at_kill.missing.iter().map(move |c| (*a, *c)))
        .collect();
    assert_eq!(resumed.len(), expected.len());
    assert_eq!(resumed.iter().copied().collect::<BTreeSet<_>>(), expected);
}

#[tokio::test]
async fn kill_during_the_manifest_push() {
    let (world, _, at_kill, outcome, _tmp) = kill_and_resume(Trap::ManifestPush(2)).await;
    assert!(
        matches!(outcome, IngestOutcome::ResumedActivated { .. }),
        "{outcome:?}"
    );
    assert!(at_kill.missing.is_empty());
    let s = world.state();
    assert_eq!(
        s.chunk_pushes.len(),
        at_kill.chunk_pushes,
        "no chunk pushed again"
    );
    assert_eq!(
        s.manifest_pushes.len(),
        at_kill.manifest_pushes + usize::from(ARCHIVES)
    );
}

#[tokio::test]
async fn kill_while_waiting_for_coverage() {
    let (world, _, at_kill, outcome, _tmp) = kill_and_resume(Trap::Coverage(0)).await;
    assert!(
        matches!(outcome, IngestOutcome::ResumedActivated { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        world.state().chunk_pushes.len(),
        at_kill.chunk_pushes,
        "no chunk pushed again"
    );
}

#[tokio::test]
async fn kill_before_the_activation_reaches_the_node() {
    let (world, _, _, outcome, _tmp) =
        kill_and_resume(Trap::BeforeAccept(JournaledTx::Activate)).await;
    assert!(
        matches!(outcome, IngestOutcome::ResumedActivated { .. }),
        "{outcome:?}"
    );
    let sends = world.state().sends_of(JournaledTx::Activate);
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0], sends[1]);
}

#[tokio::test]
async fn kill_after_the_activation_executes() {
    let (world, _, at_kill, outcome, _tmp) =
        kill_and_resume(Trap::AfterExecute(JournaledTx::Activate)).await;
    assert!(
        matches!(outcome, IngestOutcome::ActivatedOnChain { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        world.state().sends.len(),
        at_kill.sends,
        "nothing sent after the restart"
    );
}

#[tokio::test]
async fn a_failed_recorded_registration_is_not_signed_again() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    let trap = Trap::BeforeAccept(JournaledTx::Register);
    assert!(matches!(
        publish(&world, OWNER_SEED, prepared.dir(), Some(trap)).await,
        Run::Killed
    ));
    let rec = recorded(&prepared, JournaledTx::Register);
    world.set_status(
        &rec.tx_hash,
        JournaledTx::Register,
        TxStatusV2::Failed {
            block_height: Some(101),
            reason: "insufficient balance".into(),
        },
    );
    let sends = world.state().sends.len();

    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert_eq!(
        outcome.registration_tx(),
        Some(RegistrationTx::Rejected),
        "{outcome:?}"
    );
    let IngestOutcome::Failed { source, .. } = &outcome else {
        unreachable!()
    };
    assert!(
        format!("{source:#}").contains("none is signed automatically"),
        "{source:#}"
    );
    let s = world.state();
    assert_eq!(s.sends.len(), sends, "nothing was sent");
    assert!(s.files.is_empty());
    assert_eq!(s.fees, 0);
}

#[tokio::test]
async fn a_dropped_recorded_registration_is_signed_again_at_the_same_nonce() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    let trap = Trap::BeforeAccept(JournaledTx::Register);
    assert!(matches!(
        publish(&world, OWNER_SEED, prepared.dir(), Some(trap)).await,
        Run::Killed
    ));
    let dropped = recorded(&prepared, JournaledTx::Register);
    assert_eq!(dropped.nonce, 0);
    world.set_status(&dropped.tx_hash, JournaledTx::Register, TxStatusV2::Dropped);

    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert!(
        matches!(outcome, IngestOutcome::Activated { .. }),
        "{outcome:?}"
    );
    // The one replacement takes the dropped transaction's nonce, with one
    // more base unit of fee so that it is not the same bytes.
    assert_published_once_paying(&world, &prepared.merkle_root(), "dropped", 0, 1);
    // The record stays; an audited set-aside pins the one replacement to
    // the dropped transaction's nonce.
    assert_eq!(
        journal_files(prepared.dir()),
        [
            "activate.json",
            "register.1.json",
            "register.json",
            "register.set-aside-0.json"
        ]
    );
    assert_eq!(recorded(&prepared, JournaledTx::Register), dropped);
    let replacement = recorded_in(prepared.dir(), JournaledTx::Register, 1);
    assert_eq!(replacement.nonce, 0);
    assert_ne!(replacement.tx_hash, dropped.tx_hash);
    let journal = PublishJournal::open(prepared.dir(), prepared.merkle_root()).unwrap();
    let set_aside = journal
        .set_aside_of(JournaledTx::Register, 0)
        .unwrap()
        .unwrap();
    assert_eq!(set_aside.rule, "dropped_same_nonce");
    assert_eq!(set_aside.replacement_nonce, Some(0));
    assert_eq!(set_aside.tx_hash, dropped.tx_hash);
}

#[tokio::test]
async fn a_dropped_recorded_registration_whose_nonce_moved_is_not_signed_again() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    let trap = Trap::BeforeAccept(JournaledTx::Register);
    assert!(matches!(
        publish(&world, OWNER_SEED, prepared.dir(), Some(trap)).await,
        Run::Killed
    ));
    let dropped = recorded(&prepared, JournaledTx::Register);
    let witness = world.use_nonce(OWNER_SEED);
    world.set_status(&dropped.tx_hash, JournaledTx::Register, TxStatusV2::Dropped);
    let sends = world.state().sends.len();

    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert_eq!(
        outcome.registration_tx(),
        Some(RegistrationTx::Unconfirmed),
        "{outcome:?}"
    );
    let IngestOutcome::Failed { source, .. } = &outcome else {
        unreachable!()
    };
    assert!(format!("{source:#}").contains("--witness"), "{source:#}");
    assert_eq!(world.state().sends.len(), sends, "nothing was sent");
    assert_eq!(journal_files(prepared.dir()), ["register.json"]);

    // With the transaction that used the nonce as evidence, the record is
    // set aside, and the next publication signs at the current nonce.
    let report = world
        .pipeline(OWNER_SEED)
        .recover_prepared(
            prepared.dir(),
            JournaledTx::Register,
            Some(witness.as_str()),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            report.verdict,
            RecoveryVerdict::SetAside {
                rule: SetAsideRule::Witness,
                replacement_nonce: None,
                ..
            }
        ),
        "{report:?}"
    );
    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert!(
        matches!(outcome, IngestOutcome::Activated { .. }),
        "{outcome:?}"
    );
    assert_published_once(&world, &prepared.merkle_root(), "dropped, moved", 1);
    assert_eq!(
        recorded_in(prepared.dir(), JournaledTx::Register, 1).nonce,
        1
    );
}

#[tokio::test]
async fn an_unknown_recorded_registration_whose_nonce_was_used_is_not_signed_again() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    let trap = Trap::BeforeAccept(JournaledTx::Register);
    assert!(matches!(
        publish(&world, OWNER_SEED, prepared.dir(), Some(trap)).await,
        Run::Killed
    ));
    world.use_nonce(OWNER_SEED);

    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    assert_eq!(
        outcome.registration_tx(),
        Some(RegistrationTx::Unconfirmed),
        "{outcome:?}"
    );
    let IngestOutcome::Failed { source, .. } = &outcome else {
        unreachable!()
    };
    assert!(
        format!("{source:#}").contains("sending it again was refused"),
        "{source:#}"
    );
    let s = world.state();
    let sends = s.sends_of(JournaledTx::Register);
    assert_eq!(
        sends.len(),
        2,
        "the recorded bytes, sent again; nothing new signed"
    );
    assert_eq!(sends[0], sends[1]);
    assert!(s.executed.is_empty());
    assert!(s.files.is_empty());
}

#[tokio::test]
async fn a_root_registered_by_another_account_is_refused() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    let root_hex = hex0x(&prepared.merkle_root());
    world.state().files.insert(
        root_hex.clone(),
        StorageFileInfoV2 {
            merkle_root: root_hex,
            owner: l1_address_base58(&addr_of(OTHER_SEED)),
            plaintext_size_bytes: FILE_LEN as u64,
            stored_size_bytes: FILE_LEN as u64,
            chunk_count: CHUNKS,
            fee_pool: DEPOSIT,
            created_at: 90,
            activated_at_height: None,
            abandoned_at_height: None,
            assignment_height: 90,
            visibility: VisibilityV2::PUBLIC,
            lifecycle: LifecycleV2::PENDING,
            access_list: vec![],
        },
    );

    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    let IngestOutcome::Failed { source, .. } = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        format!("{source:#}").contains("not by this account"),
        "{source:#}"
    );
    let s = world.state();
    assert!(s.sends.is_empty());
    assert!(s.chunk_pushes.is_empty());
}

#[tokio::test]
async fn a_journal_signed_by_another_account_is_refused() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    let trap = Trap::BeforeAccept(JournaledTx::Register);
    assert!(matches!(
        publish(&world, OWNER_SEED, prepared.dir(), Some(trap)).await,
        Run::Killed
    ));
    let sends = world.state().sends.len();

    let outcome = publish_done(&world, OTHER_SEED, prepared.dir()).await;
    assert_eq!(
        outcome.registration_tx(),
        Some(RegistrationTx::Unconfirmed),
        "{outcome:?}"
    );
    let IngestOutcome::Failed { source, .. } = &outcome else {
        unreachable!()
    };
    assert!(
        format!("{source:#}").contains("not by this account"),
        "{source:#}"
    );
    assert_eq!(world.state().sends.len(), sends);
}

#[tokio::test]
async fn a_payload_changed_after_preparation_is_refused() {
    let world = World::new();
    let tmp = tempfile::tempdir().unwrap();
    let prepared = prepare(&tmp, 1);
    fs::write(prepared.payload_path(), data(2)).unwrap();

    let outcome = publish_done(&world, OWNER_SEED, prepared.dir()).await;
    let IngestOutcome::Failed { source, .. } = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        format!("{source:#}").contains("the payload does not match"),
        "{source:#}"
    );
    assert!(world.state().sends.is_empty());
}
