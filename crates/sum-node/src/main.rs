//! SUM Storage Node binary — decentralized file storage daemon.
//!
//! ```bash
//! # Listen + serve chunks + respond to PoR challenges
//! RUST_LOG=info cargo run --bin sum-node -- listen
//!
//! # Ingest a file, store chunks, announce on mesh
//! RUST_LOG=info cargo run --bin sum-node -- ingest path/to/file.bin
//!
//! # Fetch a chunk by CID from a LAN peer
//! RUST_LOG=info cargo run --bin sum-node -- fetch <cid>
//!
//! # Send a test Gossipsub message
//! RUST_LOG=info cargo run --bin sum-node -- send "Hello from SUM Node"
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};
use tracing_subscriber::EnvFilter;

use sum_net::identity;
use sum_net::{Keypair, SumNet, SumNetEvent, TOPIC_STORAGE, TOPIC_TEST};
use sum_node::manifest_ingress::{ManifestIngress, commit_manifest_ingress, plan_manifest_ingress};
use sum_store::{FetchOutcome, SumStore, decode_announcement};
use sum_types::config::{NetConfig, StoreConfig};

use sum_node::acl::AclChecker;
use sum_node::assignment_attestor::AssignmentAttestor;
use sum_node::download::DownloadOrchestrator;
use sum_node::download_private::run_download_private;
use sum_node::download_route::{DownloadPath, route_download_target};
use sum_node::inbound_v2::V2Dispatcher;
use sum_node::market_sync::MarketSyncWorker;
use sum_node::peer_state::{PeerMapChange, apply_peer_event};
use sum_node::por_worker::PorWorker;
use sum_node::profile::{NodeProfile, log_profile_banner};
use sum_node::push_validator::{PushValidator, V2Params};
use sum_node::rpc_client::L1RpcClient;

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name    = "sum-node",
    version = env!("CARGO_PKG_VERSION"),
    about   = "SUM Storage Node — decentralized file storage"
)]
struct Cli {
    /// Path to Ed25519 private key seed file (32 bytes, hex-encoded).
    /// If not provided, a random keypair is generated (dev mode).
    #[arg(long, env = "SUM_KEY_FILE")]
    key_file: Option<PathBuf>,

    /// Directory holding this node's chunks and manifests.
    ///
    /// Falls back to `$SUM_STORE_DIR`, then `$HOME/.sumnode/store`; with none
    /// of the three set the command exits with an error rather than picking a
    /// path. The working directory is never consulted, so two nodes started by
    /// one user in different directories share a store root unless this is
    /// set. Give every node on a host its own root.
    #[arg(long, env = "SUM_STORE_DIR")]
    store_dir: Option<PathBuf>,

    /// URL of the SUM Chain L1 JSON-RPC endpoint.
    #[arg(long, env = "SUM_RPC_URL", default_value = "http://127.0.0.1:9944")]
    rpc_url: String,

    /// PoR challenge poll interval in seconds.
    #[arg(long, env = "SUM_POR_INTERVAL", default_value = "10")]
    por_poll_secs: u64,

    /// Market sync poll interval in seconds.
    #[arg(long, env = "SUM_MARKET_SYNC_INTERVAL", default_value = "30")]
    market_sync_secs: u64,

    /// Garbage collection grace period in seconds.
    /// Unassigned chunks are kept for this long before deletion.
    #[arg(long, env = "SUM_GC_GRACE", default_value = "3600")]
    gc_grace_secs: u64,

    /// Assignment-epoch watch interval in seconds (listen mode). After a
    /// `ReassignChunksV2`, held chunks are attested again against the new
    /// epoch at the first poll. `0` disables the watcher.
    #[arg(long, env = "SUM_EPOCH_WATCH_INTERVAL", default_value = "60")]
    epoch_watch_secs: u64,

    /// V2 re-fetch interval in seconds (listen mode). After a
    /// `ReassignChunksV2`, pulls the Public chunks the latest epoch newly
    /// assigns to this archive from other archives, verifies them, and
    /// stores them like pushes. Private files are never re-fetched. `0`
    /// (the default) disables re-fetch.
    #[arg(long, env = "SUM_REFETCH_INTERVAL", default_value = "0")]
    refetch_secs: u64,

    /// SUM Chain V2 chain ID. Used by V2 tx builders (`AcceptAssignmentV2`,
    /// etc.) when signing on-chain transactions.
    #[arg(long, env = "SUM_CHAIN_ID", default_value = "1337")]
    chain_id: u64,

    /// Per-tx fee for V2 attestation (`AcceptAssignmentV2`). Phase 0b
    /// uses a static value; W10 may parameterize per-call.
    #[arg(long, env = "SUM_ATTEST_FEE", default_value = "1000000")]
    attest_fee: u128,

    /// Run in client mode (upload/download only, no storage node services).
    /// In client mode: no PorWorker, no MarketSync, no GC, no chunk serving.
    /// The ingest command pushes to R=3 nodes and exits after confirmation.
    /// The listen command is not available in client mode.
    #[arg(long, env = "SUM_CLIENT_MODE")]
    client: bool,

    /// Enable WAN discovery via Kademlia DHT + TCP transport.
    /// When disabled (default), only mDNS (LAN) discovery is used.
    #[arg(long, env = "SUM_ENABLE_WAN")]
    enable_wan: bool,

    /// Bootstrap peer multiaddrs for Kademlia DHT (repeatable or comma-separated).
    /// Example: /ip4/1.2.3.4/tcp/4001/p2p/12D3KooW...
    #[arg(
        long = "bootstrap-peer",
        env = "SUM_BOOTSTRAP_PEERS",
        value_delimiter = ','
    )]
    bootstrap_peers: Vec<String>,

    /// TCP listen port for WAN connections (0 = OS-assigned).
    #[arg(long, env = "SUM_TCP_PORT", default_value = "0")]
    tcp_port: u16,

    /// UDP listen port for the QUIC transport (0 = OS-assigned).
    ///
    /// Pin a stable port if you need this node to be reliably dialable
    /// over QUIC from the WAN — e.g. behind UPnP UDP port-forward, or
    /// to give DCUtR a fixed hole-punch target. With the default `0`
    /// the OS picks a fresh ephemeral UDP port on every restart.
    #[arg(long, env = "SUM_UDP_PORT", default_value = "0")]
    udp_port: u16,

    /// Volunteer this node as a Circuit Relay v2 server.
    /// Only enable on publicly-reachable hosts (VPS, port-forwarded).
    /// Requires --enable-wan; otherwise the relay is unreachable.
    #[arg(long, env = "SUM_RELAY_SERVER")]
    relay_server: bool,

    /// mDNS LAN discovery: `on` (default) or `off`.
    ///
    /// `off` builds no mDNS at all: the node neither announces itself nor
    /// discovers LAN peers by multicast, so peers are found only through
    /// --bootstrap-peer / Kademlia (--enable-wan).
    #[arg(long, env = "SUM_MDNS", default_value = "on", value_enum)]
    mdns: MdnsMode,

    /// Outbound address allow-list (repeatable or comma-separated). Unset
    /// (default): no restriction.
    ///
    /// When set, every dial this node makes — bootstrap, mDNS, Identify,
    /// Kademlia, and automatic dials (AutoNAT, DCUtR hole-punching, relay) over
    /// TCP and QUIC — must match an entry, and a direct inbound connection is
    /// kept only from an allowed address (relayed ones only through an allowed
    /// relay). Entries: an IP or CIDR (`127.0.0.1`, `10.0.0.0/8`, `::1`) or a
    /// multiaddr prefix (`/ip4/127.0.0.1/tcp/4001`,
    /// `/ip4/127.0.0.1/udp/4001/quic-v1`, optionally ending in
    /// `/p2p/<peer-id>`). Refusals are logged and counted. An application-level
    /// routing control, not an OS security boundary.
    #[arg(
        long = "outbound-allow",
        env = "SUM_OUTBOUND_ALLOW",
        value_delimiter = ',',
        value_parser = parse_outbound_allow_entry
    )]
    outbound_allow: Vec<String>,

    /// Runtime profile. `production` fails closed on every uncertain ACL path
    /// (RPC errors, unregistered files, unknown CIDs all deny). `dev` relaxes
    /// those paths for local testing without an L1 chain — never use it for
    /// real deployments.
    #[arg(long, env = "SUM_PROFILE", default_value = "production", value_enum)]
    profile: NodeProfile,

    #[command(subcommand)]
    command: Command,
}

/// `--mdns` / `SUM_MDNS`. `true`/`false`, `1`/`0` and `yes`/`no` are accepted
/// too, because the value usually arrives through the environment.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum MdnsMode {
    #[value(alias = "true", alias = "1", alias = "yes")]
    On,
    #[value(alias = "false", alias = "0", alias = "no")]
    Off,
}

/// Validate one `--outbound-allow` entry at parse time, so a malformed list
/// is a usage error (exit 2) before anything networks. The string is kept as
/// given; `sum-net` parses it again when it builds the swarm. A blank item
/// (from a trailing comma) is kept and ignored there.
fn parse_outbound_allow_entry(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Ok(String::new());
    }
    raw.parse::<sum_net::AllowEntry>()
        .map(|_| raw.trim().to_string())
        .map_err(|e| e.to_string())
}

#[derive(Subcommand)]
enum Command {
    /// Listen indefinitely, serving chunk requests, enforcing ACLs,
    /// and responding to PoR challenges.
    Listen,

    /// Ingest a file: chunk, push to R=3 assigned nodes, announce on mesh.
    Ingest {
        /// Path to the file to ingest.
        path: PathBuf,
        /// Upload timeout in seconds (time to wait for R=3 push confirmations).
        #[arg(long, default_value = "120")]
        upload_timeout_secs: u64,
        /// Manifest-replication timeout in seconds. Ingest only declares
        /// success after every chunk recipient ACKs the manifest push,
        /// so they can resolve `cid -> merkle_root` for ACL purposes.
        /// Manifests are KB-scale; 60 s is generous default headroom.
        #[arg(long, default_value = "60")]
        manifest_push_timeout_secs: u64,
    },

    /// V2 ingest a file via the chain plan v3.2 lifecycle:
    /// `RegisterFilePendingV2` → push chunks → push manifest →
    /// poll coverage → `ActivateFileV2`. On success the file is
    /// `Active` on chain. On post-register failure the file is left
    /// `Pending`; operator can `resume` (W11) to retry or `abandon`
    /// (W11) to release the deposit.
    IngestV2 {
        /// Path to the file to ingest.
        path: PathBuf,
        /// Wall-clock timeout for the S2 push wave.
        #[arg(long, default_value = "120")]
        push_wait_secs: u64,
        /// Wall-clock timeout for the S3 manifest-push wave.
        #[arg(long, default_value = "60")]
        manifest_push_wait_secs: u64,
        /// Wall-clock timeout for S4 coverage polling. NOT
        /// `activation_grace_blocks` — that's a chain-side parameter
        /// for `AbandonFileV2` admissibility, not for ingest progression.
        #[arg(long, default_value = "300")]
        activation_wait_secs: u64,
        /// File visibility on chain. `public` (default) leaves chunks /
        /// manifest unencrypted; `private` (Phase 4a) generates a fresh
        /// `K_file`, encrypts every chunk + the manifest, and wraps
        /// `K_file` for each recipient (the owner is auto-added).
        #[arg(long, default_value = "public", value_parser = ["public", "private"])]
        visibility: String,
        /// Recipient for a Private file: `<base58 L1 addr>` or
        /// `<base58 L1 addr>:<expires_at_height>`. Repeatable. The owner
        /// is auto-added; supplying recipients here makes the file
        /// "owner-shared". Each recipient's X25519 pubkey is fetched
        /// from chain via `account_getEncryptionPublicKey` — recipients
        /// without a registered key cause ingest to abort BEFORE any
        /// chain state is created.
        #[arg(long = "recipient")]
        recipients: Vec<String>,
        /// Koppa base units to lock in the file's fee pool when it is
        /// registered (`RegisterFilePendingV2.fee_deposit`). Default `0`:
        /// no fee pool, so archives earn nothing for the file and the
        /// chain never challenges it (only Active files with a positive
        /// pool are challenged). `abandon` refunds 90% of it.
        #[arg(long, env = "SUM_FEE_DEPOSIT", default_value = "0")]
        fee_deposit: u64,
        /// Exit with a status per outcome instead of 0 for every one:
        /// 0 Active, 3 Pending, 6 refused before chain registration
        /// (nothing registered), 7 root already registered on chain as V1
        /// or V2 (not by this run), 8 registration sent but not confirmed
        /// (prints `merkle_root:`, no `lifecycle:`; look the root up before
        /// retrying), 1 error (including a root lookup that failed), 2
        /// usage. stdout is otherwise as without the flag. Off by default;
        /// no environment variable.
        #[arg(long)]
        exit_status: bool,
    },

    /// Fetch a chunk by CID from a LAN peer.
    Fetch {
        /// CIDv1 string of the chunk to fetch.
        cid: String,
    },

    /// Download a complete file by merkle root from the network.
    Download {
        /// Hex-encoded merkle root of the file to download.
        merkle_root: String,
        /// Path to write the reassembled file.
        #[arg(long)]
        output: PathBuf,
        /// Maximum concurrent chunk fetches.
        #[arg(long, default_value = "10")]
        max_concurrent: usize,
        /// Download timeout in seconds.
        #[arg(long, default_value = "300")]
        download_timeout_secs: u64,
    },

    /// V2 resume: re-run the post-register portion of the V2 lifecycle
    /// against a `Pending` file (chain plan v3.2). Caller MUST pass
    /// both the explicit `merkle_root` (recorded from the prior
    /// `IngestV2` outcome) AND the original file path. Mismatch
    /// surfaces as a typed `RootMismatch` outcome.
    ///
    /// Exit status: 0 only when the file is Active (`lifecycle: Active`:
    /// `ActivateFileV2` finalized, or already Active on chain); 3 still
    /// Pending (`lifecycle: Pending`); 4 Abandoned on chain
    /// (`lifecycle: Abandoned`); 5 root mismatch; 1 any error.
    Resume {
        /// Hex-encoded 32-byte merkle root of the pending file.
        merkle_root: String,
        /// Path to the original file (re-chunked locally to rebuild
        /// Merkle proofs for any missing pushes).
        path: PathBuf,
        /// Wall-clock timeout for the resume's S2 partial push wave.
        #[arg(long, default_value = "120")]
        push_wait_secs: u64,
        /// Wall-clock timeout for the resume's S3 manifest re-push.
        #[arg(long, default_value = "60")]
        manifest_push_wait_secs: u64,
        /// Wall-clock timeout for the resume's S4 coverage poll.
        #[arg(long, default_value = "300")]
        activation_wait_secs: u64,
    },

    /// Prepare a file offline, to publish later with `publish` (no network,
    /// no transaction). Public: a copy of the file is chunked into `--out`;
    /// the same file (contents and name) always gives the same directory
    /// and merkle root. Private: the file is encrypted under a fresh file
    /// key into `--out`, which keeps the ciphertext, the encrypted manifest
    /// and the file key wrapped to the owner and to each `--recipient`; the
    /// file key and the plaintext are never written, and only public keys
    /// are needed. `--out` must not exist or be empty (Public: or hold this
    /// same preparation). Prints `merkle_root:`, `visibility:` and
    /// `prepared:`. Exit status: 0 prepared; 1 any error, with no `--out`
    /// left behind.
    PrepareOffline {
        /// The file to prepare.
        path: PathBuf,
        /// The directory to write; created.
        #[arg(long)]
        out: PathBuf,
        /// `public` (default) or `private`.
        #[arg(long, default_value = "public", value_parser = ["public", "private"])]
        visibility: String,
        /// Private: the owner, `<base58 L1 address>:<X25519 public key, 64
        /// hex>`. Without it, the owner is the `--key-file` account, of
        /// which only the public keys are used.
        #[arg(long)]
        owner: Option<String>,
        /// Private: a recipient, `<base58 L1 address>:<X25519 public key,
        /// 64 hex>` or `<address>:<key>:<expires_at_height>`. Repeatable.
        /// The keys are taken as given (no chain lookup); each must be the
        /// key the recipient registered with `register-encryption-key`.
        #[arg(long = "recipient")]
        recipients: Vec<String>,
    },

    /// Publish a directory written by `prepare-offline` (Public or Private)
    /// with `--key-file`, which must be the owner's key for a Private one:
    /// register, push and activate the file from where the chain stands.
    /// Each transaction is signed now, with the nonce the chain assigns,
    /// and recorded in the directory's journal before it is sent. Run it
    /// again, on the same directory, after any failure or interruption: it
    /// never signs a transaction while an earlier one could still execute,
    /// so no fee is charged twice and nothing is registered twice.
    ///
    /// Exit status: 0 Active (`lifecycle: Active`); 3 still Pending
    /// (`lifecycle: Pending`): run `publish` again; 4 Abandoned on chain; 1
    /// any error (nothing registered by this run, or a recorded transaction
    /// that failed or is unconfirmed: run `publish` again, or
    /// `publish-recover`).
    Publish {
        /// The prepared directory.
        dir: PathBuf,
        /// Wall-clock timeout for the chunk-push wave.
        #[arg(long, default_value = "120")]
        push_wait_secs: u64,
        /// Wall-clock timeout for the manifest-push wave.
        #[arg(long, default_value = "60")]
        manifest_push_wait_secs: u64,
        /// Wall-clock timeout for the coverage poll before activation.
        #[arg(long, default_value = "300")]
        activation_wait_secs: u64,
        /// Koppa base units to lock in the file's fee pool at registration,
        /// as for `ingest-v2`. Default `0`.
        #[arg(long, env = "SUM_FEE_DEPOSIT", default_value = "0")]
        fee_deposit: u64,
    },

    /// Audited recovery of a `publish` journal record that is stuck: a
    /// recorded registration or activation that failed, or that the chain
    /// does not know. Reads the chain and, only on evidence that the
    /// recorded transaction cannot execute later, writes a set-aside record
    /// (append-only; the record itself is kept) that lets the next
    /// `publish` sign exactly one new transaction. A finalized record is
    /// adopted, not replaced. A lookup that does not find the transaction
    /// is never enough: for a transaction the chain does not know, pass
    /// `--witness` with the hash of the finalized transaction of this
    /// account that used its nonce. Sends nothing.
    ///
    /// Prints `kind:`, `generation:`, `recorded_tx:`, `recorded_nonce:`,
    /// `status:`, `verdict:` (`set_aside`, `adopted`, `pin_lifted` or
    /// `refused`) and the rule, the replacement nonce, the record written
    /// or the reason. Exit status: 0 set aside, adopted or pin lifted; 3
    /// refused; 1 any error (nothing written).
    PublishRecover {
        /// The prepared directory.
        dir: PathBuf,
        /// Which record: `register` or `activate`.
        #[arg(long, value_parser = ["register", "activate"])]
        kind: String,
        /// Hash of a finalized, successful transaction of this account at
        /// the recorded nonce or above, other than the recorded one.
        #[arg(long)]
        witness: Option<String>,
    },

    /// Re-push every chunk of a registered V2 file (`Pending` or `Active`)
    /// to every archive the file's latest assignment epoch assigns it to,
    /// and the file's manifest to each of those archives, so archives that
    /// hold chunks without a recorded push proof record one. Run by the
    /// file's owner with `--key-file`; the file must rebuild to the
    /// registered root, chunk count and sizes (a Private file under the
    /// `K_file` recovered from the owner's access entry). Sends no
    /// transaction. Re-reads the assignment epoch at the end: a change
    /// makes the run incomplete, and a failed read an error. Complete is
    /// for the epoch reported only: a later reassignment needs a new run.
    ///
    /// Exit status: 0 every push acknowledged and the epoch unchanged
    /// (`repush: complete for epoch <n>`); 3 a push not acknowledged, or
    /// the epoch changed (`repush: incomplete`); 4 Abandoned on chain; 5
    /// root mismatch; 6 the operator or the rebuilt file does not match the
    /// registration; 1 any error, including an epoch that could not be read
    /// again after the pushes (`repush: error`).
    Repush {
        /// Hex-encoded 32-byte merkle root of the registered file.
        merkle_root: String,
        /// Path to the original file (plaintext; a Private file is
        /// re-encrypted under its recovered `K_file`).
        path: PathBuf,
        /// Wall-clock timeout for the chunk pushes' acknowledgements.
        #[arg(long, default_value = "120")]
        push_wait_secs: u64,
        /// Wall-clock timeout for the manifest pushes' acknowledgements.
        #[arg(long, default_value = "60")]
        manifest_push_wait_secs: u64,
    },

    /// Read-only, on an archive: for each file of an explicit inventory,
    /// check that every chunk the file's latest assignment epoch assigns
    /// to this archive (`--key-file`) can be answered if challenged: the
    /// stored chunk's answer, built as the PoR responder builds it (from
    /// the Public manifest, or from the recorded push proof), verifies
    /// against the root. Reads `--store-dir` without writing or taking its
    /// lease, and the chain without sending anything. The inventory, not
    /// the local index, decides what is checked: with none, the verdict is
    /// `no_inventory`. Each file's epoch is read before it is evaluated and
    /// again at the end; complete holds for the epochs reported only.
    ///
    /// Exit status: 0 every assigned chunk usable and every epoch unchanged
    /// (`repush_audit: complete for epochs {...}`); 3 a chunk not usable,
    /// or an epoch moved during the audit (`incomplete`); 7 no inventory
    /// given (`no_inventory`); 1 a chain read failed (including an epoch's
    /// final read) or an inventory root is not registered (`error`).
    RepushAudit {
        /// A merkle root to audit (hex, `0x` optional). Repeatable.
        #[arg(long = "root")]
        roots: Vec<String>,
        /// A file listing merkle roots to audit, one per line (`#`
        /// comments and blank lines ignored).
        #[arg(long)]
        roots_file: Option<PathBuf>,
    },

    /// V2 abandon: submit `AbandonFileV2` for a `Pending` file we own.
    /// Pre-checks chain state to give a clean "wait until height N"
    /// message before burning a tx fee against chain plan §3.5
    /// strict-`>` grace rule.
    Abandon {
        /// Hex-encoded 32-byte merkle root of the pending file.
        merkle_root: String,
    },

    /// V2 reassign: submit an owner-triggered `ReassignChunksV2` for a file
    /// this key owns, when the chain reports `reassignment_needed` AND an
    /// archive that has left the active set holds a chunk of the file under
    /// the latest epoch.
    ///
    /// The chain's no-key builder (`storage_buildReassignChunksV2`)
    /// assembles the unsigned transaction; this command verifies it against
    /// the request, then signs it with `--key-file` (the same owner key as
    /// `abandon` and ingest) and waits for finality. It refuses a file owned
    /// by another address, a file the chain does not mark
    /// `reassignment_needed`, a file no departed archive holds a chunk of,
    /// coverage reads that do not stay stable (the chain head or the
    /// response changes between reads), and any built transaction that
    /// disagrees with the request. `--dry-run` verifies and stops without
    /// signing.
    Reassign {
        /// Hex-encoded 32-byte merkle root of the file.
        merkle_root: String,
        /// Verify the built transaction and print it; sign and send nothing.
        #[arg(long)]
        dry_run: bool,
    },

    /// Phase 4a — register an X25519 encryption public key on chain so
    /// other accounts can wrap private-file `K_file`s for this account.
    ///
    /// Derives the X25519 keypair deterministically from the Ed25519 seed
    /// in `--key-file` via HKDF (domain `snip-x25519-encryption-key-v1`),
    /// signs `NodeRegistryV2::RegisterEncryptionKey`, submits, and waits
    /// for finality. Re-runs are idempotent (chain overwrites the slot).
    RegisterEncryptionKey,

    /// Register this account as an `ArchiveNode` with the on-chain
    /// `NodeRegistry` (V1 op). Operator-facing entry point used by
    /// WS2b: the dev `e2e-helper register-node` skips finality and
    /// is RPC-only, whereas this command runs the full
    /// production-shape submit-and-wait flow.
    ///
    /// Reads `chain_id` live from RPC (`chain_id`) so the operator
    /// cannot mis-flag the tx against a different network and burn a
    /// fee. Submits `NodeRegistry::Register(ArchiveNode { stake })`,
    /// then waits for `Finalized` and prints both the tx hash and
    /// the block height it landed in.
    RegisterNode {
        /// Stake (in chain native units) committed alongside
        /// registration. Default matches the WS2b runbook fixture
        /// (`1_000_000_000`); override only if your chain genesis
        /// pins a different minimum.
        #[arg(long, default_value = "1000000000")]
        stake: u64,
    },

    /// Phase 4c — share a Private V2 file with a new recipient.
    /// Owner-only: recovers `K_file` locally from the owner's own
    /// access bundle on chain, wraps it for the new recipient's
    /// registered X25519 key, and submits `AddAccessV2`. The chain
    /// never sees `K_file`.
    Share {
        /// Hex-encoded 32-byte merkle root of the file.
        merkle_root: String,
        /// Recipient: `<base58 L1 addr>` or `<addr>:<expires_at_height>`
        /// or `<addr>:none`. The recipient's X25519 pubkey is fetched
        /// from chain via `account_getEncryptionPublicKey`; missing
        /// keys cause `share` to abort BEFORE submitting any tx.
        #[arg(long)]
        recipient: String,
    },

    /// Phase 4c — revoke a recipient's access to a Private V2 file.
    /// Owner-only. Removes the chain-side access entry. Does NOT
    /// rotate `K_file`: the revoked recipient still holds their old
    /// bundle locally but chain ACL denies them on the next pull.
    /// For forward secrecy, revoke + re-ingest under a fresh key.
    Revoke {
        /// Hex-encoded 32-byte merkle root of the file.
        merkle_root: String,
        /// Address to revoke. The expiry segment (if any) is ignored
        /// for revoke.
        #[arg(long)]
        recipient: String,
    },

    /// Phase 4c — update a recipient's expiry on a Private V2 file.
    /// Owner-only. Preserves the existing encrypted_key_bundle
    /// byte-for-byte; only the entry's `expires_at` changes.
    /// REQUIRES an explicit expiry directive: `<addr>:<height>` to
    /// set, `<addr>:none` to clear. A bare `<addr>` is rejected as
    /// no-op so the operator's intent is unambiguous.
    UpdateAccess {
        /// Hex-encoded 32-byte merkle root of the file.
        merkle_root: String,
        /// Recipient + explicit expiry directive (`:<height>` or `:none`).
        #[arg(long)]
        recipient: String,
    },

    /// Discover a peer on the LAN, publish a test message, then exit.
    Send {
        /// UTF-8 message to broadcast on `sum/test/v1`.
        message: String,
    },
}

/// The networking configuration every networking subcommand runs under. One
/// place, so the `SUM_*` environment that OmniNode launches children with
/// applies to `listen`, `ingest-v2`, `resume`, `download`, `fetch` and `send`
/// alike.
fn net_config_from_cli(cli: &Cli) -> NetConfig {
    NetConfig {
        udp_listen_port: cli.udp_port,
        tcp_listen_port: cli.tcp_port,
        enable_wan: cli.enable_wan,
        bootstrap_peers: cli.bootstrap_peers.clone(),
        relay_server: cli.relay_server,
        mdns: cli.mdns == MdnsMode::On,
        outbound_allow: cli.outbound_allow.clone(),
        listen_ip: None,
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    log_profile_banner(cli.profile);

    // Load or generate keypair + extract seed.
    let (keypair, seed) = if let Some(ref key_path) = cli.key_file {
        let hex_str = std::fs::read_to_string(key_path)?.trim().to_string();
        let seed_bytes = hex_to_bytes_32(&hex_str)?;
        let kp = identity::keypair_from_seed(&seed_bytes)?;
        let peer_id = identity::peer_id_from_keypair(&kp);
        let l1_addr = identity::l1_address_from_keypair(&kp);
        info!(
            %peer_id,
            l1_address = %identity::l1_address_hex(&l1_addr),
            l1_base58 = %identity::l1_address_base58(&l1_addr),
            "loaded L1 keypair"
        );
        (kp, Some(seed_bytes))
    } else {
        warn!("no --key-file provided — generating random keypair (dev mode, PoR disabled)");
        (Keypair::generate_ed25519(), None)
    };

    if cli.relay_server && !cli.enable_wan {
        warn!(
            "--relay-server has no effect without --enable-wan; the relay will not be reachable over the DHT"
        );
    }

    if cli.mdns == MdnsMode::Off && !cli.enable_wan {
        warn!(
            "--mdns off without --enable-wan leaves no peer discovery: this node will find no peers"
        );
    }

    // Build network config from CLI args.
    let net_config = net_config_from_cli(&cli);

    match cli.command {
        Command::Listen if cli.client => {
            anyhow::bail!("listen command requires node mode — remove --client flag")
        }
        Command::Listen => run_listen(keypair, seed, &cli, net_config).await,
        Command::Ingest {
            path,
            upload_timeout_secs: _,
            manifest_push_timeout_secs: _,
        } => run_ingest(&path),
        Command::IngestV2 {
            path,
            push_wait_secs,
            manifest_push_wait_secs,
            activation_wait_secs,
            visibility,
            recipients,
            fee_deposit,
            exit_status,
        } => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!(
                    "ingest-v2 requires --key-file (V2 register/activate transactions need a signing key)"
                )
            })?;
            // Reject `--recipient` on Public ingest BEFORE any chain
            // RPC — passing it would silently be ignored otherwise.
            if visibility == "public" && !recipients.is_empty() {
                anyhow::bail!(
                    "--recipient is meaningful only with --visibility private; got {} recipients on a public ingest",
                    recipients.len()
                );
            }
            let code = run_ingest_v2(
                keypair,
                seed,
                cli.rpc_url.clone(),
                cli.chain_id,
                cli.attest_fee,
                cli.profile,
                net_config,
                path,
                push_wait_secs,
                manifest_push_wait_secs,
                activation_wait_secs,
                visibility,
                recipients,
                fee_deposit,
                exit_status,
            )
            .await?;
            if code != sum_node::ingest_v2::ingest_exit::ACTIVE {
                // Only with --exit-status. Any `merkle_root:` / `lifecycle:`
                // lines are already printed; make sure they reach a pipe
                // before the process ends.
                use std::io::Write;
                let _ = std::io::stdout().flush();
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Repush {
            merkle_root,
            path,
            push_wait_secs,
            manifest_push_wait_secs,
        } => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!(
                    "repush requires --key-file (the owner's key; it also recovers a Private \
                     file's K_file)"
                )
            })?;
            let code = run_repush_v2(
                keypair,
                seed,
                cli.rpc_url.clone(),
                cli.chain_id,
                cli.attest_fee,
                cli.profile,
                net_config,
                merkle_root,
                path,
                push_wait_secs,
                manifest_push_wait_secs,
            )
            .await?;
            if code != sum_node::ingest_v2::repush_exit::COMPLETE {
                use std::io::Write;
                let _ = std::io::stdout().flush();
                std::process::exit(code);
            }
            Ok(())
        }
        Command::RepushAudit { roots, roots_file } => {
            if seed.is_none() {
                anyhow::bail!("repush-audit requires --key-file (the archive's key)");
            }
            let code = run_repush_audit(
                &keypair,
                cli.store_dir.clone(),
                cli.rpc_url.clone(),
                cli.profile,
                roots,
                roots_file,
            )
            .await?;
            if code != sum_node::repair_audit::audit_exit::COMPLETE {
                use std::io::Write;
                let _ = std::io::stdout().flush();
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Resume {
            merkle_root,
            path,
            push_wait_secs,
            manifest_push_wait_secs,
            activation_wait_secs,
        } => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!(
                    "resume requires --key-file (V2 ActivateFileV2 needs a signing key)"
                )
            })?;
            let code = run_resume_v2(
                keypair,
                seed,
                cli.rpc_url.clone(),
                cli.chain_id,
                cli.attest_fee,
                cli.profile,
                net_config,
                merkle_root,
                path,
                push_wait_secs,
                manifest_push_wait_secs,
                activation_wait_secs,
            )
            .await?;
            if code != sum_node::ingest_v2::resume_exit::ACTIVE {
                // The `lifecycle:` line is already printed; make sure it
                // reaches a pipe before the process ends.
                use std::io::Write;
                let _ = std::io::stdout().flush();
                std::process::exit(code);
            }
            Ok(())
        }
        Command::PrepareOffline {
            path,
            out,
            visibility,
            owner,
            recipients,
        } => run_prepare_offline(seed, path, out, visibility, owner, recipients),
        Command::Publish {
            dir,
            push_wait_secs,
            manifest_push_wait_secs,
            activation_wait_secs,
            fee_deposit,
        } => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!(
                    "publish requires --key-file (registration and activation are signed at \
                     publication)"
                )
            })?;
            let code = run_publish_prepared(
                keypair,
                seed,
                cli.rpc_url.clone(),
                cli.chain_id,
                cli.attest_fee,
                cli.profile,
                net_config,
                dir,
                push_wait_secs,
                manifest_push_wait_secs,
                activation_wait_secs,
                fee_deposit,
            )
            .await?;
            if code != sum_node::ingest_v2::resume_exit::ACTIVE {
                use std::io::Write;
                let _ = std::io::stdout().flush();
                std::process::exit(code);
            }
            Ok(())
        }
        Command::PublishRecover { dir, kind, witness } => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!("publish-recover requires --key-file (the publishing account)")
            })?;
            let code = run_publish_recover(
                &keypair,
                seed,
                cli.rpc_url.clone(),
                cli.chain_id,
                cli.attest_fee,
                cli.profile,
                dir,
                kind,
                witness,
            )
            .await?;
            if code != sum_node::ingest_v2::offline::recover_exit::DONE {
                use std::io::Write;
                let _ = std::io::stdout().flush();
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Abandon { merkle_root } => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!("abandon requires --key-file (AbandonFileV2 needs a signing key)")
            })?;
            run_abandon_v2(
                keypair,
                seed,
                cli.rpc_url.clone(),
                cli.chain_id,
                cli.attest_fee,
                cli.profile,
                net_config,
                merkle_root,
            )
            .await
        }
        Command::Reassign {
            merkle_root,
            dry_run,
        } => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!(
                    "reassign requires --key-file (ReassignChunksV2 is signed by the file owner)"
                )
            })?;
            run_reassign_v2(
                seed,
                cli.rpc_url.clone(),
                cli.chain_id,
                cli.attest_fee,
                cli.profile,
                merkle_root,
                dry_run,
            )
            .await
        }
        Command::RegisterEncryptionKey => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!(
                    "register-encryption-key requires --key-file (NodeRegistryV2 needs a signing key)"
                )
            })?;
            run_register_encryption_key(
                keypair,
                seed,
                cli.rpc_url.clone(),
                cli.chain_id,
                cli.attest_fee,
            )
            .await
        }
        Command::RegisterNode { stake } => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!(
                    "register-node requires --key-file (NodeRegistry needs a signing key)"
                )
            })?;
            run_register_node(keypair, seed, cli.rpc_url.clone(), cli.attest_fee, stake).await
        }
        Command::Share {
            merkle_root,
            recipient,
        } => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!("share requires --key-file (owner key recovers K_file locally)")
            })?;
            let parsed_root = parse_merkle_root_hex(&merkle_root)?;
            let recipient_spec = sum_node::access::parse_recipient_spec(&recipient)?;
            sum_node::access::run_share(
                keypair,
                seed,
                cli.rpc_url.clone(),
                cli.chain_id,
                cli.attest_fee,
                parsed_root,
                recipient_spec,
            )
            .await
        }
        Command::Revoke {
            merkle_root,
            recipient,
        } => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!("revoke requires --key-file (RemoveAccessV2 needs a signing key)")
            })?;
            let parsed_root = parse_merkle_root_hex(&merkle_root)?;
            let target = sum_node::access::parse_recipient_spec(&recipient)?;
            sum_node::access::run_revoke(
                keypair,
                seed,
                cli.rpc_url.clone(),
                cli.chain_id,
                cli.attest_fee,
                parsed_root,
                target,
            )
            .await
        }
        Command::UpdateAccess {
            merkle_root,
            recipient,
        } => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!(
                    "update-access requires --key-file (UpdateAccessV2 needs a signing key)"
                )
            })?;
            let parsed_root = parse_merkle_root_hex(&merkle_root)?;
            let target = sum_node::access::parse_recipient_spec(&recipient)?;
            sum_node::access::run_update_access(
                keypair,
                seed,
                cli.rpc_url.clone(),
                cli.chain_id,
                cli.attest_fee,
                parsed_root,
                target,
            )
            .await
        }
        Command::Fetch { cid } => run_fetch(keypair, cli.store_dir.clone(), net_config, cid).await,
        Command::Download {
            merkle_root,
            output,
            max_concurrent,
            download_timeout_secs,
        } => {
            run_download(
                keypair,
                cli.store_dir.clone(),
                seed,
                cli.rpc_url.clone(),
                net_config,
                merkle_root,
                output,
                max_concurrent,
                download_timeout_secs,
            )
            .await
        }
        Command::Send { message } => run_send(keypair, net_config, message).await,
    }
}

/// Parse a 64-char hex string into a 32-byte array.
fn hex_to_bytes_32(hex: &str) -> Result<[u8; 32]> {
    if hex.len() != 64 {
        anyhow::bail!(
            "key file must contain exactly 64 hex characters (32 bytes), got {}",
            hex.len()
        );
    }
    let mut bytes = [0u8; 32];
    for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
        let s = std::str::from_utf8(chunk)?;
        bytes[i] = u8::from_str_radix(s, 16)?;
    }
    Ok(bytes)
}

// ── Listen mode ───────────────────────────────────────────────────────────────

async fn run_listen(
    keypair: Keypair,
    seed: Option<[u8; 32]>,
    cli: &Cli,
    net_config: NetConfig,
) -> Result<()> {
    let net = Arc::new(SumNet::new(net_config, keypair.clone()).await?);
    let store = Arc::new(RwLock::new(SumStore::new(StoreConfig::resolve(
        cli.store_dir.clone(),
    )?)?));

    // Shared PeerId -> L1 Address map (populated by PeerIdentified events).
    let peer_addresses: Arc<RwLock<HashMap<sum_net::PeerId, [u8; 20]>>> =
        Arc::new(RwLock::new(HashMap::new()));

    // RPC client.
    let rpc = Arc::new(L1RpcClient::new(cli.rpc_url.clone()));
    info!(rpc_url = %cli.rpc_url, "L1 RPC client initialized");

    // ACL checker. Profile gating decides whether RPC errors / unregistered
    // files / unknown CIDs fail-closed (production) or fail-open (dev).
    let acl = Arc::new(AclChecker::new(
        rpc.clone(),
        peer_addresses.clone(),
        cli.profile,
    ));

    // V2 dispatcher — built when we have a signing seed (chain plan v3.2
    // §3.6 receive-side). Without a seed we can't build the
    // AssignmentAttestor (needs to sign AcceptAssignmentV2), so dev-mode
    // nodes skip V2 inbound entirely. ShardRequestedV2 events will surface
    // but be logged-only.
    let mut v2_dispatcher: Option<Arc<V2Dispatcher<L1RpcClient, L1RpcClient, L1RpcClient>>> = None;
    // Re-fetch's outbound pulls, settled from this loop's events. `None`
    // unless `--refetch-secs` is set.
    let mut refetch_transport: Option<
        Arc<sum_node::refetch_net::ListenRefetchTransport<Arc<SumNet>>>,
    > = None;

    // Spawn PoR worker if we have an L1 keypair.
    // Shutdown signal for background workers.
    let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);

    if let Some(seed) = seed {
        let l1_addr = identity::l1_address_from_keypair(&keypair);
        let l1_base58 = identity::l1_address_base58(&l1_addr);

        // Fetch chain params ONCE at startup and cache in a shared
        // Arc<RuntimeChainParams>. Every long-running worker below
        // receives R from this cached value. Production profile
        // hard-fails on RPC error; dev profile falls back to
        // `RuntimeChainParams::dev_fallback()` with a WARN naming the
        // R value in use.
        let runtime_params = match rpc.chain_get_chain_params().await {
            Ok(cp) => {
                let rt = sum_node::runtime_params::RuntimeChainParams::from_chain(&cp);
                info!(
                    r = rt.assignment_replication_factor,
                    chain_id = rt.chain_id,
                    "listen: cached RuntimeChainParams from chain_getChainParams"
                );
                Arc::new(rt)
            }
            Err(e) => match cli.profile {
                NodeProfile::Production => {
                    anyhow::bail!(
                        "listen: production profile requires chain_getChainParams to \
                         succeed before spawning V2 workers; refusing to silently \
                         fall back to a hardcoded assignment_replication_factor. \
                         RPC error: {e}"
                    );
                }
                NodeProfile::Dev => {
                    let rt = sum_node::runtime_params::RuntimeChainParams::dev_fallback();
                    warn!(
                        %e,
                        r = rt.assignment_replication_factor,
                        "listen: dev profile — chain_getChainParams failed; \
                         falling back to RuntimeChainParams::dev_fallback (R shown). \
                         Never acceptable in production."
                    );
                    Arc::new(rt)
                }
            },
        };

        let por = PorWorker::new(
            rpc.clone(),
            seed,
            l1_base58.clone(),
            Duration::from_secs(cli.por_poll_secs),
        );
        let store_clone = store.clone();
        let por_shutdown = shutdown_tx.subscribe();
        tokio::spawn(async move { por.run(store_clone, por_shutdown).await });
        // Spawn MarketSync worker — receives the cached
        // `assignment_replication_factor` so V1 self-heal and GC
        // retained-set both compute at the live chain R.
        let market_sync = MarketSyncWorker::new(
            rpc.clone(),
            l1_addr,
            l1_base58.clone(),
            Duration::from_secs(cli.market_sync_secs),
            Duration::from_secs(cli.gc_grace_secs),
            runtime_params.assignment_replication_factor,
        );
        let store_clone2 = store.clone();
        let net_clone = net.clone();
        let peer_addrs_clone = peer_addresses.clone();
        let market_shutdown = shutdown_tx.subscribe();
        tokio::spawn(async move {
            market_sync
                .run(store_clone2, net_clone, peer_addrs_clone, market_shutdown)
                .await;
        });

        // V2 dispatcher (chain plan v3.2 §3.6 receive-side). The
        // dispatcher and the V1 handler share the same `Arc<RwLock<SumStore>>`
        // so V1+V2 traffic land in the same on-disk store under the
        // same lock — no split-brain between protocol versions.
        //
        // `chain_id` and `fee_per_tx` remain plumbed from the CLI (see
        // docs/roadmap/roadmap.md "Runtime chain_id derivation"). The
        // `assignment_replication_factor` field of V2Params is now
        // sourced from the cached RuntimeChainParams — no more
        // silent V2Params::DEFAULTS in production.
        let v2_params = V2Params::from_runtime(&runtime_params);
        let validator = Arc::new(PushValidator::new((*rpc).clone(), l1_addr, v2_params));
        let attestor = Arc::new(AssignmentAttestor::new(
            (*rpc).clone(),
            seed,
            l1_addr,
            cli.chain_id,
            cli.attest_fee,
            v2_params,
        ));
        // V2 reuses the same `AclChecker` as V1 — chain governs access,
        // protocol version doesn't.
        let acl_for_v2: Arc<dyn sum_node::inbound_v2::AccessChecker> = acl.clone();
        let dispatcher = Arc::new(V2Dispatcher::new(
            validator,
            attestor.clone(),
            rpc.clone(),
            store.clone(),
            acl_for_v2,
            l1_addr,
        ));
        // The held set is in memory: rebuild it from the store's records
        // so a restart does not forget what this archive holds.
        let rebuilt = dispatcher.seed_held_from_disk().await;
        info!(chunks = rebuilt, "V2 held set rebuilt from disk");

        // Attest again when a file's assignment epoch changes (and once at
        // startup for epochs this node missed). Shares the attestor, so
        // its runs are serialized with ManifestPush-triggered ones.
        let held: Arc<dyn sum_node::epoch_watcher::HeldSource> = dispatcher.clone();
        let watcher = sum_node::epoch_watcher::EpochWatcher::new(
            attestor,
            rpc.clone(),
            held,
            l1_addr,
            v2_params,
        );
        let watch_interval = Duration::from_secs(cli.epoch_watch_secs);
        let watcher_shutdown = shutdown_tx.subscribe();
        tokio::spawn(async move { watcher.run(watch_interval, watcher_shutdown).await });

        // Re-fetch of newly assigned Public chunks (off unless configured).
        // Pulls go out through `net` and are answered from this loop's
        // events; verified chunks enter through the push path and the epoch
        // watcher attests them.
        if cli.refetch_secs > 0 {
            let transport = Arc::new(sum_node::refetch_net::ListenRefetchTransport::new(
                net.clone(),
                peer_addresses.clone(),
                sum_node::refetch_net::DEFAULT_PULL_TIMEOUT,
            ));
            let refetcher = sum_node::refetch_v2::Refetcher::new(
                rpc.clone(),
                transport.clone(),
                dispatcher.clone(),
                l1_addr,
                v2_params.assignment_replication_factor,
                sum_node::refetch_v2::RefetchLimits::default(),
            );
            let refetch_interval = Duration::from_secs(cli.refetch_secs);
            let refetch_shutdown = shutdown_tx.subscribe();
            tokio::spawn(async move { refetcher.run(refetch_interval, refetch_shutdown).await });
            refetch_transport = Some(transport);
        } else {
            info!("V2 re-fetch disabled (--refetch-secs 0)");
        }
        v2_dispatcher = Some(dispatcher);
        info!("V2 dispatcher initialized — accepting V2 ingest");
    } else {
        warn!("PoR/MarketSync workers not started — no L1 keypair available");
        warn!("V2 dispatcher not initialized — V2 ingest disabled (no signing key)");
    }

    // The one inbound shard dispatcher. `v2` is `None` on a node with no
    // signing key; the dispatcher then answers V2 requests with a structured
    // refusal rather than dropping them.
    let shard_dispatch = {
        let v2: Option<Arc<dyn sum_node::shard_dispatch::V2Handler>> = v2_dispatcher
            .clone()
            .map(|d| d as Arc<dyn sum_node::shard_dispatch::V2Handler>);
        let acl_dyn: Arc<dyn sum_node::inbound_v2::AccessChecker> = acl.clone();
        sum_node::shard_dispatch::ShardDispatch::new(store.clone(), acl_dyn, v2)
    };

    info!("SUM Node listening — serving chunks, enforcing ACLs, press Ctrl-C to stop");

    loop {
        tokio::select! {
            Some(event) = net.next_event() => {
                match &event {
                    // Inbound shard traffic — V1 and V2 — goes through the one
                    // shared dispatcher, so a gate added there applies to
                    // everything this node serves.
                    SumNetEvent::ShardRequested { .. } | SumNetEvent::ShardRequestedV2 { .. } => {
                        shard_dispatch.on_event(net.as_ref(), &event).await;
                    }
                    // Answers to re-fetch pulls settle their waiters; any
                    // other V2 answer or request failure is only traced, as
                    // before.
                    SumNetEvent::ShardReceivedV2 { .. } | SumNetEvent::ShardRequestFailed { .. } => {
                        let settled = refetch_transport
                            .as_ref()
                            .is_some_and(|t| t.on_event(&event));
                        if !settled {
                            print_event(&event);
                        }
                    }
                    SumNetEvent::PeerIdentified { .. } | SumNetEvent::PeerDisconnected { .. } => {
                        let mut map = peer_addresses.write().await;
                        match apply_peer_event(&mut map, &event) {
                            PeerMapChange::Inserted => {
                                if let SumNetEvent::PeerIdentified { peer_id, l1_address } = &event {
                                    info!(
                                        peer = %peer_id,
                                        l1 = %identity::l1_address_base58(l1_address),
                                        "peer L1 identity mapped"
                                    );
                                }
                            }
                            PeerMapChange::Removed => {
                                if let SumNetEvent::PeerDisconnected { peer_id } = &event {
                                    debug!(peer = %peer_id, "removed disconnected peer from identity map");
                                }
                                print_event(&event);
                            }
                            PeerMapChange::Unchanged => {
                                print_event(&event);
                            }
                        }
                    }
                    SumNetEvent::MessageReceived { topic, data, from } => {
                        if topic == TOPIC_STORAGE
                            && let Some(ann) = decode_announcement(data)
                        {
                            info!(
                                from = %from,
                                merkle_root = %ann.merkle_root,
                                chunk_index = ann.chunk_index,
                                cid = %ann.chunk_cid,
                                size = ann.size_bytes,
                                "chunk announced"
                            );
                        }
                        print_event(&event);
                    }
                    SumNetEvent::ShardReceived {
                        response, origin, ..
                    } => {
                        // Whether this is a manifest response is decided by
                        // what this node asked for, read out of the outbound
                        // record the networking layer kept — not by inspecting
                        // `response.cid`, which the peer writes. Chunk
                        // responses fall through to the FetchManager below so
                        // the background MarketSync state machine closes its
                        // loop.
                        //
                        // Phase 1 — decide and validate with no lock held.
                        // `plan_manifest_ingress` returns `None` for anything
                        // that is not a manifest pull.
                        if let Some(plan) = plan_manifest_ingress(origin, response) {
                            match plan {
                                ManifestIngress::Rejected { root_hex, error } => warn!(
                                    root = %root_hex,
                                    %error,
                                    "manifest rejected — not indexed"
                                ),
                                // Phase 2 — take the write lock only to commit.
                                // The guard covers map and file writes and
                                // nothing else.
                                ManifestIngress::Commit { root_hex, validated } => {
                                    let mut store_w = store.write().await;
                                    match commit_manifest_ingress(
                                        &mut store_w.manifest_idx,
                                        &validated,
                                    ) {
                                        Ok(outcome) => info!(
                                            root = %root_hex,
                                            file_name = %outcome.manifest().file_name,
                                            chunks = outcome.manifest().chunk_count,
                                            "manifest accepted by listen loop"
                                        ),
                                        Err(e) => warn!(
                                            root = %root_hex,
                                            error = %e,
                                            "manifest commit failed — not indexed"
                                        ),
                                    }
                                }
                            }
                        } else {
                            // Chunk response → route through FetchManager. Use the
                            // split-borrow pattern so we can hold &mut fetcher and
                            // &local from the same store guard simultaneously.
                            let mut store_guard = store.write().await;
                            let store_mut: &mut SumStore = &mut store_guard;
                            let outcome = store_mut.fetcher
                                .on_chunk_received(net.as_ref(), &store_mut.local, response)
                                .await;
                            drop(store_guard);
                            match outcome {
                                FetchOutcome::Complete { cid, size } => {
                                    info!(%cid, size, "background fetch complete");
                                }
                                FetchOutcome::InProgress => {
                                    debug!(cid = %response.cid, "background fetch in progress");
                                }
                                FetchOutcome::Failed { cid, error } => {
                                    warn!(%cid, %error, "background fetch failed");
                                }
                            }
                        }
                    }
                    _ => print_event(&event),
                }
            }
            _ = tokio::signal::ctrl_c() => {
                info!("Ctrl-C — initiating graceful shutdown");
                let _ = shutdown_tx.send(true);
                tokio::time::sleep(Duration::from_secs(5)).await;
                info!("shutting down swarm");
                net.shutdown().await?;
                break;
            }
        }
    }
    Ok(())
}

// ── Ingest mode ──────────────────────────────────────────────────────────────

/// Legacy V1 ingest — retired, and refused **at entry**.
///
/// The V1 flow was: push every chunk to R archives with
/// `SwarmCommand::PushShard`, block draining `ShardReceived` ACKs until each
/// answered, then push the manifest the same way and block again. Both pushes
/// are now refused mesh-wide by the inbound dispatcher, so neither drain can
/// ever complete; leaving the flow in place would spend two full timeouts and
/// then report "manifest replication timed out", which names the symptom and
/// hides the cause.
///
/// So nothing here opens a socket. No `SumNet`, no chunking, no chain RPC — the
/// error is constructed and returned, and it names the command to run instead.
/// `legacy_ingest_is_refused_before_any_io` is the regression test.
///
/// The arguments are still taken so the CLI surface is unchanged: `ingest`
/// remains a recognised subcommand that fails with an explanation, rather than
/// an unknown one that fails with a usage dump.
fn run_ingest(path: &std::path::Path) -> Result<()> {
    warn!(path = %path.display(), "refusing retired V1 ingest");
    Err(sum_node::upload::legacy_ingest_retired())
}

// `simple_serve_loop` lived here. Its only caller was retired `ingest`'s
// node mode — after a V1 ingest, the node stayed up and served what it had
// just written. With `ingest` refused at entry there is nothing to serve
// afterwards, and keeping a second serve loop that nothing calls is exactly
// the drift the shared dispatcher was introduced to end. `run_listen` remains
// the one serve loop, and it goes through `ShardDispatch` like this one did.

// ── V2 Ingest mode (chain plan v3.2) ────────────────────────────────────────
//
// Wires the W10a `IngestPipeline` into a CLI subcommand. CLI-only glue:
// spin up SumNet, build an empty `MapPeerResolver` (the pipeline's own
// discovery stage fills it), populate `IngestParams` from
// `chain_get_chain_params` (profile-aware fallback), construct the
// pipeline, run, print outcome.

/// How long `ingest-v2` and `resume` wait for the archives a push needs to be
/// identified on the network before giving up. Same bound as the previous
/// first-peer wait; what changed is the condition it bounds.
const INGEST_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);

#[allow(clippy::too_many_arguments)]
async fn run_ingest_v2(
    keypair: Keypair,
    seed: [u8; 32],
    rpc_url: String,
    chain_id_arg: u64,
    fee_per_tx: u128,
    profile: NodeProfile,
    net_config: NetConfig,
    path: PathBuf,
    push_wait_secs: u64,
    manifest_push_wait_secs: u64,
    activation_wait_secs: u64,
    visibility: String,
    recipient_specs: Vec<String>,
    fee_deposit: u64,
    exit_status: bool,
) -> Result<i32> {
    let l1_addr = identity::l1_address_from_keypair(&keypair);
    let rpc_early = Arc::new(L1RpcClient::new(rpc_url.clone()));

    // ── Preflight A (#33): fresh V2 ingest with R=0 fails BEFORE S1 ──
    //
    // Fetch chain params once. If `assignment_replication_factor == 0`,
    // no assignment can be built for any chunk; refuse to register the
    // file so no chain state is created and no fees are burned. This
    // must run before any network scaffolding or S1 submission.
    match rpc_early.chain_get_chain_params().await {
        Ok(cp) => {
            if cp.assignment_replication_factor == 0 {
                anyhow::bail!(
                    "ingest-v2: chain_getChainParams.assignment_replication_factor is 0; \
                     refusing to register a file with no assignment targets. \
                     No chain state created; no fees spent."
                );
            }
        }
        Err(e) => {
            if matches!(profile, NodeProfile::Production) {
                anyhow::bail!(
                    "ingest-v2: production profile requires chain_getChainParams to \
                     succeed before S1 registration; refusing silent fallback. \
                     RPC error: {e}"
                );
            }
            warn!(
                %e,
                "ingest-v2: dev profile — chain_getChainParams failed; \
                 proceeding with V2Params::DEFAULTS fallback (preflight A skipped)"
            );
        }
    }

    let net = Arc::new(SumNet::new(net_config, keypair).await?);
    let rpc = rpc_early;

    // Peer discovery is part of the pipeline: before registering, it waits
    // until every archive the file would be assigned to is identified on the
    // network, or refuses at the discovery deadline (`peer_discovery.rs`).
    // The resolver starts empty and is filled from the identify events the
    // pipeline reads.
    let resolver = Arc::new(sum_node::ingest_v2::MapPeerResolver::new());

    // ── Build IngestParams ─────────────────────────────────────────
    //
    // Profile-aware: production must read `chain_getChainParams` and
    // fail loudly on RPC error (otherwise we'd silently bake stale
    // defaults into a real-money path). Dev allows fallback to
    // hardcoded defaults with a `warn!` so local testing without a
    // chain stays unblocked.
    let defaults = sum_node::ingest_v2::IngestParamsDefaults {
        poll_interval: Duration::from_secs(2),
        activation_wait_secs: Duration::from_secs(activation_wait_secs),
        finality_timeout: Duration::from_secs(60),
        push_retries: 2,
        push_wait_secs: Duration::from_secs(push_wait_secs),
        manifest_push_wait_secs: Duration::from_secs(manifest_push_wait_secs),
        discovery_timeout: INGEST_DISCOVERY_TIMEOUT,
        fee_deposit,
    };
    let params = match rpc.chain_get_chain_params().await {
        Ok(cp) => {
            info!(
                chain_id = cp.chain_id,
                R = cp.assignment_replication_factor,
                max_chunk_indices = cp.max_chunk_indices_per_tx,
                grace = cp.activation_grace_blocks,
                "chain_getChainParams: live values populated into IngestParams"
            );
            sum_node::ingest_v2::IngestParams::from_chain_params(&cp, defaults)
        }
        Err(e) => match profile {
            NodeProfile::Production => {
                anyhow::bail!(
                    "production profile requires chain_getChainParams to succeed before ingest; \
                     refusing to fall back to defaults: {e}"
                );
            }
            NodeProfile::Dev => {
                warn!(
                    %e,
                    "chain_getChainParams failed in dev profile; falling back to V2Params::DEFAULTS — \
                     these MUST NOT be used against a real chain"
                );
                sum_node::ingest_v2::IngestParams {
                    assignment_replication_factor: sum_types::storage::DEFAULT_REPLICATION_FACTOR,
                    max_chunk_indices_per_tx: 65_536,
                    max_chunk_count_per_file: 1_048_576,
                    chain_id: chain_id_arg,
                    fee_per_tx,
                    fee_deposit: defaults.fee_deposit,
                    poll_interval: defaults.poll_interval,
                    activation_wait_secs: defaults.activation_wait_secs,
                    finality_timeout: defaults.finality_timeout,
                    push_retries: defaults.push_retries,
                    push_wait_secs: defaults.push_wait_secs,
                    manifest_push_wait_secs: defaults.manifest_push_wait_secs,
                    discovery_timeout: defaults.discovery_timeout,
                    activation_grace_blocks: 50,
                    // Dev fallback assumes V2 is enabled from genesis
                    // (matches the local-mirror profile). Any production
                    // chain will provide this via chain_getChainParams,
                    // and `None` there means V2 disabled — caller's gate
                    // refuses tx submission in that case.
                    v2_enabled_from_height: Some(0),
                }
            }
        },
    };

    // ── Construct pipeline ─────────────────────────────────────────
    let pipeline = sum_node::ingest_v2::IngestPipeline::new(
        rpc.clone(),
        net.clone(),
        resolver,
        seed,
        l1_addr,
        params,
    );

    // ── Run (Public or Private dispatch) ───────────────────────────
    let outcome = match visibility.as_str() {
        "public" => pipeline.run(&path).await,
        "private" => {
            let spec = build_private_ingest_spec(&rpc, &seed, l1_addr, &recipient_specs).await?;
            pipeline.run_private(&path, spec).await
        }
        // Unreachable: clap value_parser already restricts to {public, private}.
        other => anyhow::bail!("unsupported --visibility {other}"),
    };
    match &outcome {
        sum_node::ingest_v2::IngestOutcome::Activated {
            merkle_root,
            register_tx_hash,
            register_height,
            activate_tx_hash,
            activate_height,
            ..
        } => {
            info!(
                root = %hex::encode(merkle_root),
                %register_tx_hash,
                register_height,
                %activate_tx_hash,
                activate_height,
                "V2 ingest ACTIVATED"
            );
            println!("merkle_root: 0x{}", hex::encode(merkle_root));
            println!("lifecycle: Active");
        }
        sum_node::ingest_v2::IngestOutcome::Failed { stage, source, .. } => {
            warn!(?stage, %source, "V2 ingest FAILED before chain registration");
        }
        sum_node::ingest_v2::IngestOutcome::PendingNeedsAction {
            merkle_root,
            failed_stage,
            under_replicated_chunks,
            suggested,
            source,
            ..
        } => {
            warn!(
                root = %hex::encode(merkle_root),
                ?failed_stage,
                ?suggested,
                under_replicated_count = under_replicated_chunks.as_ref().map(|v| v.len()).unwrap_or(0),
                source = ?source.as_ref().map(|e| e.to_string()),
                "V2 ingest PENDING — file is registered on chain; run `resume` or `abandon`"
            );
            // The file IS registered on chain — operators (and the
            // WS2b harness) need the merkle root to drive the
            // `resume` / `abandon` follow-up. Emit it on stdout
            // unconditionally; the warn! above is for humans, this
            // is the machine-parseable contract.
            println!("merkle_root: 0x{}", hex::encode(merkle_root));
            println!("lifecycle: Pending");
        }
        // Resume-only outcomes: cannot actually be produced by `run`,
        // but the match must be exhaustive over the unified enum.
        sum_node::ingest_v2::IngestOutcome::ActivatedOnChain {
            merkle_root,
            register_height,
            activate_height,
            ..
        } => {
            info!(
                root = %hex::encode(merkle_root),
                register_height,
                activate_height,
                "V2 ingest: file already ACTIVE on chain (no-op)"
            );
            println!("merkle_root: 0x{}", hex::encode(merkle_root));
            println!("lifecycle: Active");
        }
        sum_node::ingest_v2::IngestOutcome::ResumedActivated {
            merkle_root,
            register_height,
            activate_tx_hash,
            activate_height,
            ..
        } => {
            info!(
                root = %hex::encode(merkle_root),
                register_height,
                %activate_tx_hash,
                activate_height,
                "V2 resume ACTIVATED (no original register_tx_hash on chain)"
            );
            println!("merkle_root: 0x{}", hex::encode(merkle_root));
            println!("lifecycle: Active");
        }
        sum_node::ingest_v2::IngestOutcome::AbandonedOnChain {
            merkle_root,
            abandoned_at_height,
            ..
        } => {
            warn!(
                root = %hex::encode(merkle_root),
                ?abandoned_at_height,
                "V2 ingest: file is ABANDONED on chain (terminal)"
            );
            println!("merkle_root: 0x{}", hex::encode(merkle_root));
            println!("lifecycle: Abandoned");
        }
        sum_node::ingest_v2::IngestOutcome::RootMismatch {
            expected, actual, ..
        } => {
            warn!(
                expected = %hex::encode(expected),
                actual = %hex::encode(actual),
                "V2 ingest: root mismatch — file path doesn't match recorded merkle_root"
            );
        }
    }
    // Without --exit-status every outcome exits 0: OmniNode's adapter, and
    // any caller that reads only the stdout lines above, rely on it.
    let mut lookup_error = None;
    let code = if exit_status {
        let status = pipeline.ingest_exit_status(&outcome).await;
        // An unconfirmed registration may still finalize, so the caller
        // needs its root (a Private file's root cannot be computed by the
        // caller). Print it, with no `lifecycle:` line: nothing is known to
        // be registered. Only with --exit-status.
        if status.code == sum_node::ingest_v2::ingest_exit::REGISTRATION_UNCONFIRMED
            && let Some(root) = outcome.merkle_root()
        {
            println!("merkle_root: 0x{}", hex::encode(root));
        }
        log_ingest_exit_status(status.code, outcome.merkle_root());
        lookup_error = status.lookup_error;
        status.code
    } else {
        0
    };
    net.shutdown().await?;
    // The lookup that tells 6 from 7 could not be done: an error (exit 1),
    // reported like every other error, without claiming anything about the
    // chain.
    if let Some(e) = lookup_error {
        return Err(e.context(
            "ingest-v2 --exit-status: could not look the merkle root up on chain \
             (storage_getFileInfoV2, storage_getAccessList), so this outcome cannot be \
             reported as refused (6) or already registered (7)",
        ));
    }
    Ok(code)
}

/// With `--exit-status`, one log line for a registration that did not
/// finalize, saying which of the three cases the exit code reports. Log
/// output only. No `lifecycle:` line is printed for these outcomes; with
/// the flag, code 8 also prints `merkle_root:` (above).
fn log_ingest_exit_status(code: i32, root: Option<[u8; 32]>) {
    use sum_node::ingest_v2::ingest_exit;
    let root = root.map_or_else(|| "none".to_string(), |r| format!("0x{}", hex::encode(r)));
    match code {
        ingest_exit::REFUSED => warn!(
            code,
            %root,
            "ingest-v2 --exit-status: refused before chain registration; this run registered nothing"
        ),
        ingest_exit::ALREADY_REGISTERED => warn!(
            code,
            %root,
            "ingest-v2 --exit-status: the root is already registered on chain (V1 or V2), \
             not by this run; read its row (owner, lifecycle) before treating the file as stored"
        ),
        ingest_exit::REGISTRATION_UNCONFIRMED => warn!(
            code,
            %root,
            "ingest-v2 --exit-status: the registration was sent but not confirmed and can still \
             finalize; look the root up on chain before retrying"
        ),
        _ => {}
    }
}

// ── V2 Resume + Abandon (W11) ───────────────────────────────────────────────

fn parse_merkle_root_hex(s: &str) -> Result<[u8; 32]> {
    let stripped = s.strip_prefix("0x").unwrap_or(s);
    let bytes =
        hex::decode(stripped).map_err(|e| anyhow::anyhow!("invalid merkle_root hex: {e}"))?;
    if bytes.len() != 32 {
        anyhow::bail!("merkle_root must be 32 bytes (got {} bytes)", bytes.len());
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Build `IngestParams` with profile-aware fallback. Shared by
/// `run_ingest_v2`, `run_resume_v2`, and `run_abandon_v2`.
async fn build_v2_ingest_params(
    rpc: &Arc<L1RpcClient>,
    profile: NodeProfile,
    chain_id_arg: u64,
    fee_per_tx: u128,
    defaults: sum_node::ingest_v2::IngestParamsDefaults,
) -> Result<sum_node::ingest_v2::IngestParams> {
    match rpc.chain_get_chain_params().await {
        Ok(cp) => {
            info!(
                chain_id = cp.chain_id,
                R = cp.assignment_replication_factor,
                grace = cp.activation_grace_blocks,
                "chain_getChainParams: live values populated into IngestParams"
            );
            Ok(sum_node::ingest_v2::IngestParams::from_chain_params(
                &cp, defaults,
            ))
        }
        Err(e) => match profile {
            NodeProfile::Production => {
                anyhow::bail!(
                    "production profile requires chain_getChainParams to succeed; \
                     refusing to fall back to defaults: {e}"
                );
            }
            NodeProfile::Dev => {
                warn!(%e, "chain_getChainParams failed in dev profile; using V2Params::DEFAULTS");
                Ok(sum_node::ingest_v2::IngestParams {
                    assignment_replication_factor: sum_types::storage::DEFAULT_REPLICATION_FACTOR,
                    max_chunk_indices_per_tx: 65_536,
                    max_chunk_count_per_file: 1_048_576,
                    chain_id: chain_id_arg,
                    fee_per_tx,
                    fee_deposit: defaults.fee_deposit,
                    poll_interval: defaults.poll_interval,
                    activation_wait_secs: defaults.activation_wait_secs,
                    finality_timeout: defaults.finality_timeout,
                    push_retries: defaults.push_retries,
                    push_wait_secs: defaults.push_wait_secs,
                    manifest_push_wait_secs: defaults.manifest_push_wait_secs,
                    discovery_timeout: defaults.discovery_timeout,
                    activation_grace_blocks: 50,
                    v2_enabled_from_height: Some(0),
                })
            }
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_resume_v2(
    keypair: Keypair,
    seed: [u8; 32],
    rpc_url: String,
    chain_id_arg: u64,
    fee_per_tx: u128,
    profile: NodeProfile,
    net_config: NetConfig,
    merkle_root_hex: String,
    path: PathBuf,
    push_wait_secs: u64,
    manifest_push_wait_secs: u64,
    activation_wait_secs: u64,
) -> Result<i32> {
    let merkle_root = parse_merkle_root_hex(&merkle_root_hex)?;
    let l1_addr = identity::l1_address_from_keypair(&keypair);
    let rpc_early = Arc::new(L1RpcClient::new(rpc_url.clone()));

    // ── Resume Case A (#33): R=0 reports the existing Pending file ──
    //
    // Unlike fresh ingest, the file is already Pending on chain. We
    // do NOT claim registration was refused. We report the existing
    // lifecycle and suggest abandon. `sum-node reassign` submits
    // ReassignChunksV2 only when the chain reports reassignment_needed.
    match rpc_early.chain_get_chain_params().await {
        Ok(cp) if cp.assignment_replication_factor == 0 => {
            // Fetch the existing file info to include assignment_height
            // in the diagnostic.
            let root_hex = format!("0x{}", hex::encode(merkle_root));
            let assignment_height = rpc_early
                .storage_get_file_info_v2(&root_hex, None, None)
                .await
                .ok()
                .flatten()
                .map(|info| info.assignment_height);
            anyhow::bail!(
                "resume: cannot proceed — chain_getChainParams.\
                 assignment_replication_factor is 0; no push plan can be produced. \
                 The file remains Pending on chain (assignment_height={:?}). \
                 Abandon may be admissible per activation_grace_blocks; \
                 `sum-node reassign` applies only if the chain reports reassignment_needed.",
                assignment_height,
            );
        }
        Ok(_) => {}
        Err(e) => {
            if matches!(profile, NodeProfile::Production) {
                anyhow::bail!(
                    "resume: production profile requires chain_getChainParams; \
                     refusing silent fallback. RPC error: {e}"
                );
            }
            warn!(%e, "resume: dev profile — chain_getChainParams failed; continuing");
        }
    }

    let net = Arc::new(SumNet::new(net_config, keypair).await?);
    let rpc = rpc_early;

    // Resume discovers peers inside the pipeline too, and only when it has
    // chunks to push: it waits for the archives assigned to those chunks
    // under the file's pinned snapshot (`peer_discovery.rs`).
    let defaults = sum_node::ingest_v2::IngestParamsDefaults {
        poll_interval: Duration::from_secs(2),
        activation_wait_secs: Duration::from_secs(activation_wait_secs),
        finality_timeout: Duration::from_secs(60),
        push_retries: 2,
        push_wait_secs: Duration::from_secs(push_wait_secs),
        manifest_push_wait_secs: Duration::from_secs(manifest_push_wait_secs),
        discovery_timeout: INGEST_DISCOVERY_TIMEOUT,
        // Resume never registers, so it locks no deposit.
        fee_deposit: 0,
    };
    let params = build_v2_ingest_params(&rpc, profile, chain_id_arg, fee_per_tx, defaults).await?;
    let resolver = Arc::new(sum_node::ingest_v2::MapPeerResolver::new());
    let pipeline =
        sum_node::ingest_v2::IngestPipeline::new(rpc, net.clone(), resolver, seed, l1_addr, params);

    let outcome = pipeline.resume(merkle_root, &path).await;
    match &outcome {
        sum_node::ingest_v2::IngestOutcome::Activated {
            activate_tx_hash,
            activate_height,
            ..
        } => {
            // resume never produces this variant (it'd require submitting
            // RegisterFilePendingV2 ourselves, which resume doesn't do)
            // but the match must be exhaustive.
            info!(%activate_tx_hash, activate_height, "RESUME activated file");
            println!("merkle_root: 0x{}", hex::encode(merkle_root));
            println!("lifecycle: Active");
        }
        sum_node::ingest_v2::IngestOutcome::ResumedActivated {
            register_height,
            activate_tx_hash,
            activate_height,
            ..
        } => {
            info!(
                register_height,
                %activate_tx_hash,
                activate_height,
                "RESUME activated PENDING file"
            );
            println!("merkle_root: 0x{}", hex::encode(merkle_root));
            println!("lifecycle: Active");
        }
        sum_node::ingest_v2::IngestOutcome::ActivatedOnChain {
            register_height,
            activate_height,
            ..
        } => {
            info!(
                register_height,
                activate_height, "RESUME: file already ACTIVE on chain"
            );
            println!("merkle_root: 0x{}", hex::encode(merkle_root));
            println!("lifecycle: Active");
        }
        sum_node::ingest_v2::IngestOutcome::AbandonedOnChain {
            abandoned_at_height,
            ..
        } => {
            warn!(
                ?abandoned_at_height,
                "RESUME: file already ABANDONED on chain (terminal)"
            );
            println!("merkle_root: 0x{}", hex::encode(merkle_root));
            println!("lifecycle: Abandoned");
        }
        sum_node::ingest_v2::IngestOutcome::RootMismatch {
            expected, actual, ..
        } => {
            warn!(
                expected = %hex::encode(expected),
                actual = %hex::encode(actual),
                "RESUME: root mismatch — wrong file for the recorded merkle_root"
            );
        }
        sum_node::ingest_v2::IngestOutcome::PendingNeedsAction {
            failed_stage,
            source,
            ..
        } => {
            warn!(?failed_stage, source = ?source.as_ref().map(|e| e.to_string()), "RESUME: still PENDING — re-run resume or abandon");
            println!("merkle_root: 0x{}", hex::encode(merkle_root));
            println!("lifecycle: Pending");
        }
        sum_node::ingest_v2::IngestOutcome::Failed { stage, source, .. } => {
            warn!(?stage, %source, "RESUME: failed");
        }
    }
    net.shutdown().await?;
    Ok(outcome.resume_exit_code())
}

/// `prepare-offline`: write a prepared directory, offline.
fn run_prepare_offline(
    seed: Option<[u8; 32]>,
    path: PathBuf,
    out: PathBuf,
    visibility: String,
    owner: Option<String>,
    recipients: Vec<String>,
) -> Result<()> {
    use sum_node::ingest_v2::offline::{PreparedPrivate, PreparedPublic};
    use sum_node::ingest_v2::{PrivateIngestSpec, PrivateRecipient};

    if visibility == "public" {
        if owner.is_some() || !recipients.is_empty() {
            anyhow::bail!("--owner and --recipient are meaningful only with --visibility private");
        }
        let prepared = PreparedPublic::create_from_file(&path, &out)?;
        println!("merkle_root: 0x{}", hex::encode(prepared.merkle_root()));
        println!("visibility: public");
        println!("prepared: {}", prepared.dir().display());
        return Ok(());
    }
    let (owner_l1_address, owner_x25519_pubkey) = match owner {
        Some(raw) => {
            let (addr, key, expiry) = parse_offline_party(&raw)?;
            if expiry.is_some() {
                anyhow::bail!("--owner {raw:?}: the owner's access has no expiry");
            }
            (addr, key)
        }
        None => {
            let seed = seed.ok_or_else(|| {
                anyhow::anyhow!(
                    "prepare-offline --visibility private needs --owner \
                     <address>:<x25519 key>, or --key-file to derive them"
                )
            })?;
            let keypair = identity::keypair_from_seed(&seed)?;
            let addr = identity::l1_address_from_keypair(&keypair);
            (addr, sum_crypto::x25519_keypair_from_ed25519_seed(&seed).1)
        }
    };
    let mut parsed = Vec::with_capacity(recipients.len());
    for raw in &recipients {
        let (l1_address, x25519_pubkey, expires_at) = parse_offline_party(raw)?;
        parsed.push(PrivateRecipient {
            l1_address,
            x25519_pubkey,
            expires_at,
        });
    }
    let spec = PrivateIngestSpec {
        owner_l1_address,
        owner_x25519_pubkey,
        recipients: parsed,
    };
    let prepared = PreparedPrivate::create_from_file(&path, &spec, &out)?;
    println!("merkle_root: 0x{}", hex::encode(prepared.merkle_root()));
    println!("visibility: private");
    println!("owner: {}", sum_net::l1_address_base58(&prepared.owner()));
    println!("prepared: {}", prepared.dir().display());
    Ok(())
}

/// `<base58 L1 address>:<X25519 public key hex>[:<expires_at_height>]`.
fn parse_offline_party(s: &str) -> Result<([u8; 20], [u8; 32], Option<u64>)> {
    let mut parts = s.split(':');
    let (Some(addr), Some(key)) = (parts.next(), parts.next()) else {
        anyhow::bail!("{s:?}: expected <address>:<x25519 public key hex>[:<expires_at_height>]");
    };
    let expires_at = match parts.next() {
        None => None,
        Some(h) => Some(
            h.parse::<u64>()
                .map_err(|_| anyhow::anyhow!("{s:?}: expires_at must be a u64 block height"))?,
        ),
    };
    if parts.next().is_some() {
        anyhow::bail!("{s:?}: too many ':'-separated fields");
    }
    let addr = sum_net::l1_address_from_base58(addr).map_err(|e| anyhow::anyhow!("{s:?}: {e}"))?;
    let key: [u8; 32] = hex::decode(key.trim_start_matches("0x"))
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| anyhow::anyhow!("{s:?}: the X25519 public key must be 64 hex digits"))?;
    Ok((addr, key, expires_at))
}

/// `publish`: publish a prepared directory (`IngestPipeline::publish_prepared`).
#[allow(clippy::too_many_arguments)]
async fn run_publish_prepared(
    keypair: Keypair,
    seed: [u8; 32],
    rpc_url: String,
    chain_id_arg: u64,
    fee_per_tx: u128,
    profile: NodeProfile,
    net_config: NetConfig,
    dir: PathBuf,
    push_wait_secs: u64,
    manifest_push_wait_secs: u64,
    activation_wait_secs: u64,
    fee_deposit: u64,
) -> Result<i32> {
    use sum_node::ingest_v2::IngestOutcome;

    let l1_addr = identity::l1_address_from_keypair(&keypair);
    let rpc = Arc::new(L1RpcClient::new(rpc_url));
    let defaults = sum_node::ingest_v2::IngestParamsDefaults {
        poll_interval: Duration::from_secs(2),
        activation_wait_secs: Duration::from_secs(activation_wait_secs),
        finality_timeout: Duration::from_secs(60),
        push_retries: 2,
        push_wait_secs: Duration::from_secs(push_wait_secs),
        manifest_push_wait_secs: Duration::from_secs(manifest_push_wait_secs),
        discovery_timeout: INGEST_DISCOVERY_TIMEOUT,
        fee_deposit,
    };
    let params = build_v2_ingest_params(&rpc, profile, chain_id_arg, fee_per_tx, defaults).await?;
    let net = Arc::new(SumNet::new(net_config, keypair).await?);
    let resolver = Arc::new(sum_node::ingest_v2::MapPeerResolver::new());
    let pipeline =
        sum_node::ingest_v2::IngestPipeline::new(rpc, net.clone(), resolver, seed, l1_addr, params);

    let outcome = pipeline.publish_prepared(&dir).await;
    if let Some(root) = outcome.merkle_root() {
        println!("merkle_root: 0x{}", hex::encode(root));
    }
    match &outcome {
        IngestOutcome::Activated {
            register_tx_hash,
            activate_tx_hash,
            activate_height,
            ..
        } => {
            info!(%register_tx_hash, %activate_tx_hash, activate_height, "PUBLISH activated file");
            println!("lifecycle: Active");
        }
        IngestOutcome::ResumedActivated {
            activate_tx_hash,
            activate_height,
            ..
        } => {
            info!(%activate_tx_hash, activate_height, "PUBLISH activated PENDING file");
            println!("lifecycle: Active");
        }
        IngestOutcome::ActivatedOnChain { .. } => {
            info!("PUBLISH: file already ACTIVE on chain; nothing sent");
            println!("lifecycle: Active");
        }
        IngestOutcome::AbandonedOnChain { .. } => {
            warn!("PUBLISH: file ABANDONED on chain (terminal)");
            println!("lifecycle: Abandoned");
        }
        IngestOutcome::PendingNeedsAction {
            failed_stage,
            source,
            ..
        } => {
            warn!(?failed_stage, source = ?source.as_ref().map(|e| format!("{e:#}")), "PUBLISH: still PENDING — run publish again");
            println!("lifecycle: Pending");
        }
        IngestOutcome::RootMismatch {
            expected, actual, ..
        } => {
            warn!(
                expected = %hex::encode(expected),
                actual = %hex::encode(actual),
                "PUBLISH: root mismatch"
            );
        }
        IngestOutcome::Failed { stage, source, .. } => {
            warn!(?stage, registration = ?outcome.registration_tx(), "PUBLISH: failed: {source:#}");
            eprintln!("publish: {source:#}");
        }
    }
    net.shutdown().await?;
    Ok(outcome.resume_exit_code())
}

/// `publish-recover`: audited recovery of a stuck journal record
/// (`IngestPipeline::recover_prepared`). Chain reads only.
#[allow(clippy::too_many_arguments)]
async fn run_publish_recover(
    keypair: &Keypair,
    seed: [u8; 32],
    rpc_url: String,
    chain_id_arg: u64,
    fee_per_tx: u128,
    profile: NodeProfile,
    dir: PathBuf,
    kind: String,
    witness: Option<String>,
) -> Result<i32> {
    use sum_node::ingest_v2::offline::{JournaledTx, RecoveryVerdict, recover_exit};

    let kind = JournaledTx::from_name(&kind)
        .ok_or_else(|| anyhow::anyhow!("--kind {kind:?}: expected register or activate"))?;
    let l1_addr = identity::l1_address_from_keypair(keypair);
    let rpc = Arc::new(L1RpcClient::new(rpc_url));
    let params = build_v2_ingest_params(
        &rpc,
        profile,
        chain_id_arg,
        fee_per_tx,
        sum_node::ingest_v2::IngestParamsDefaults::default(),
    )
    .await?;
    // Chain reads only: no swarm.
    let pipeline = sum_node::ingest_v2::IngestPipeline::new(
        rpc,
        Arc::new(sum_node::ingest_v2::NoopNet),
        Arc::new(sum_node::ingest_v2::MapPeerResolver::new()),
        seed,
        l1_addr,
        params,
    );
    let report = pipeline
        .recover_prepared(&dir, kind, witness.as_deref())
        .await?;
    println!("kind: {}", report.kind.name());
    println!("generation: {}", report.generation);
    println!("recorded_tx: {}", report.tx_hash);
    println!("recorded_nonce: {}", report.nonce);
    println!(
        "status: {}",
        serde_json::to_string(&report.status).unwrap_or_default()
    );
    let code = match &report.verdict {
        RecoveryVerdict::Adopted { block_height } => {
            println!("verdict: adopted");
            println!("block_height: {block_height}");
            recover_exit::DONE
        }
        RecoveryVerdict::SetAside {
            rule,
            replacement_nonce,
            record,
        } => {
            println!("verdict: set_aside");
            println!("rule: {}", rule.name());
            match replacement_nonce {
                Some(n) => println!("replacement_nonce: {n}"),
                None => println!("replacement_nonce: current"),
            }
            println!("record: {}", record.display());
            recover_exit::DONE
        }
        RecoveryVerdict::PinLifted { record } => {
            println!("verdict: pin_lifted");
            println!("replacement_nonce: current");
            println!("record: {}", record.display());
            recover_exit::DONE
        }
        RecoveryVerdict::Refused { reason } => {
            println!("verdict: refused");
            println!("reason: {reason}");
            recover_exit::REFUSED
        }
    };
    Ok(code)
}

/// `repush` (see `IngestPipeline::repush`): push every chunk of a registered
/// file to every archive its latest assignment epoch assigns it to, and the
/// manifest to each of those archives, and report each archive's answers.
/// Reads chain state only; sends no transaction.
///
/// Stdout: `merkle_root:`, `repush_epoch:`, one `repush_archive: <address>
/// chunks_acknowledged=<n> of=<m> manifest=<result>` line per archive, a
/// `repush_epoch_changed: <from> -> <to> not_pushed=<n>` or
/// `repush_epoch_unconfirmed:` line when the epoch moved or could not be
/// re-read, then `repush: complete for epoch <n>`, `repush: incomplete
/// (epoch <n>)` or `repush: error (epoch <n> could not be re-read ...)`.
/// Each push not acknowledged is logged.
#[allow(clippy::too_many_arguments)]
async fn run_repush_v2(
    keypair: Keypair,
    seed: [u8; 32],
    rpc_url: String,
    chain_id_arg: u64,
    fee_per_tx: u128,
    profile: NodeProfile,
    net_config: NetConfig,
    merkle_root_hex: String,
    path: PathBuf,
    push_wait_secs: u64,
    manifest_push_wait_secs: u64,
) -> Result<i32> {
    use sum_node::ingest_v2::{EpochCheck, RepushOutcome, RepushResult};
    let merkle_root = parse_merkle_root_hex(&merkle_root_hex)?;
    let l1_addr = identity::l1_address_from_keypair(&keypair);
    let rpc = Arc::new(L1RpcClient::new(rpc_url));
    let defaults = sum_node::ingest_v2::IngestParamsDefaults {
        poll_interval: Duration::from_secs(2),
        activation_wait_secs: Duration::from_secs(0),
        finality_timeout: Duration::from_secs(60),
        push_retries: 2,
        push_wait_secs: Duration::from_secs(push_wait_secs),
        manifest_push_wait_secs: Duration::from_secs(manifest_push_wait_secs),
        discovery_timeout: INGEST_DISCOVERY_TIMEOUT,
        fee_deposit: 0,
    };
    let params = build_v2_ingest_params(&rpc, profile, chain_id_arg, fee_per_tx, defaults).await?;
    let net = Arc::new(SumNet::new(net_config, keypair).await?);
    let resolver = Arc::new(sum_node::ingest_v2::MapPeerResolver::new());
    let pipeline =
        sum_node::ingest_v2::IngestPipeline::new(rpc, net.clone(), resolver, seed, l1_addr, params);

    let outcome = pipeline.repush(merkle_root, &path).await;
    match &outcome {
        RepushOutcome::Done(report) => {
            println!("merkle_root: 0x{}", hex::encode(merkle_root));
            println!("repush_epoch: {}", report.epoch);
            let per_archive = report.per_archive();
            for (archive, manifest) in &report.manifests {
                let (acked, total) = per_archive.get(archive).copied().unwrap_or((0, 0));
                let manifest = match manifest {
                    RepushResult::Acknowledged => "acknowledged".to_string(),
                    RepushResult::Refused(e) => format!("refused ({e})"),
                    RepushResult::NoAnswer => "no_answer".to_string(),
                    RepushResult::Unreachable => "unreachable".to_string(),
                };
                println!(
                    "repush_archive: {} chunks_acknowledged={acked} of={total} manifest={manifest}",
                    sum_net::l1_address_base58(archive)
                );
            }
            for t in &report.targets {
                if t.result != RepushResult::Acknowledged {
                    warn!(
                        chunk_index = t.chunk_index,
                        archive = %sum_net::l1_address_base58(&t.archive),
                        result = ?t.result,
                        "REPUSH: push not acknowledged"
                    );
                }
            }
            match &report.epoch_check {
                EpochCheck::Unchanged => {}
                EpochCheck::Changed {
                    from,
                    to,
                    not_pushed,
                } => {
                    println!(
                        "repush_epoch_changed: {from} -> {to} not_pushed={}",
                        not_pushed.len()
                    );
                    for (chunk_index, archive) in not_pushed {
                        warn!(
                            chunk_index,
                            archive = %sum_net::l1_address_base58(archive),
                            "REPUSH: the new assignment epoch needs this push; run repush again"
                        );
                    }
                }
                EpochCheck::Unknown(e) => {
                    println!("repush_epoch_unconfirmed: {e}");
                }
            }
            let epoch = report.epoch;
            if report.complete() {
                println!("repush: complete for epoch {epoch}");
            } else if matches!(report.epoch_check, EpochCheck::Unknown(_)) {
                println!("repush: error (epoch {epoch} could not be re-read after the pushes)");
            } else {
                println!("repush: incomplete (epoch {epoch})");
            }
        }
        RepushOutcome::AbandonedOnChain { .. } => {
            warn!("REPUSH: file is ABANDONED on chain; nothing pushed");
        }
        RepushOutcome::RootMismatch { expected, actual } => {
            warn!(
                expected = %hex::encode(expected),
                actual = %hex::encode(actual),
                "REPUSH: root mismatch — wrong file for the merkle_root; nothing pushed"
            );
        }
        RepushOutcome::IdentityMismatch { reason } => {
            warn!(%reason, "REPUSH: does not match the registration; nothing pushed");
        }
        RepushOutcome::Failed(e) => {
            warn!(error = %format!("{e:#}"), "REPUSH: failed");
        }
    }
    net.shutdown().await?;
    Ok(outcome.exit_code())
}

/// `repush-audit` (see `sum_node::repair_audit`): read-only. Opens the store
/// without its lease and without writing, reads the chain, and checks each
/// inventory file's chunks assigned to this archive.
///
/// Stdout: `repush_audit_archive:`, `repush_audit_inventory: <n>`, one
/// `repush_audit_file:` line per file (with the epoch it was checked against
/// and that epoch's re-read), one `repush_audit_not_usable:` line per chunk
/// that is not, then `repush_audit: complete for epochs {<e>, ...}`,
/// `incomplete`, `error` or `no_inventory`.
async fn run_repush_audit(
    keypair: &Keypair,
    store_dir: Option<PathBuf>,
    rpc_url: String,
    profile: NodeProfile,
    roots: Vec<String>,
    roots_file: Option<PathBuf>,
) -> Result<i32> {
    use sum_node::por_worker::AnswerSource;
    use sum_node::repair_audit::{AuditVerdict, ChunkVerdict, EpochRecheck, FileAudit};

    let archive = identity::l1_address_from_keypair(keypair);
    let mut inventory = Vec::new();
    for root in &roots {
        inventory.push(
            sum_node::repair_audit::parse_root(root)
                .map_err(|e| anyhow::anyhow!("--root {root}: {e}"))?,
        );
    }
    if let Some(path) = &roots_file {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("--roots-file {}: {e}", path.display()))?;
        inventory.extend(
            sum_node::repair_audit::parse_inventory(&text)
                .map_err(|e| anyhow::anyhow!("--roots-file {}: {e}", path.display()))?,
        );
    }
    println!(
        "repush_audit_archive: {}",
        sum_net::l1_address_base58(&archive)
    );
    println!("repush_audit_inventory: {}", inventory.len());
    if inventory.is_empty() {
        println!(
            "repush_audit: no_inventory (give --root or --roots-file; an empty or partial local \
             index does not show that no repair is needed)"
        );
        return Ok(sum_node::repair_audit::audit_exit::NO_INVENTORY);
    }

    let store_dir = StoreConfig::resolve(store_dir)?.store_dir;
    if !store_dir.is_dir() {
        anyhow::bail!(
            "repush-audit: store directory {} does not exist",
            store_dir.display()
        );
    }
    let manifest_idx = sum_store::manifest_index::ManifestIndex::load_read_only(&store_dir)?;
    let local = sum_store::store::ChunkStore::new(store_dir.clone())?;

    let rpc = L1RpcClient::new(rpc_url);
    let r = match rpc.chain_get_chain_params().await {
        Ok(cp) => {
            sum_node::runtime_params::RuntimeChainParams::from_chain(&cp)
                .assignment_replication_factor
        }
        Err(e) if profile == NodeProfile::Production => {
            anyhow::bail!("repush-audit: chain_getChainParams failed: {e:#}");
        }
        Err(e) => {
            warn!(%e, "chain_getChainParams failed in dev profile; using the default R");
            sum_types::storage::DEFAULT_REPLICATION_FACTOR
        }
    };
    if r == 0 {
        anyhow::bail!("repush-audit: assignment_replication_factor is 0; nothing is assigned");
    }

    let report =
        sum_node::repair_audit::audit(&rpc, r, archive, &manifest_idx, &local, &inventory).await;
    for file in &report.files {
        match file {
            FileAudit::Audited {
                merkle_root,
                epoch,
                chunks,
                recheck,
            } => {
                let count = |source: AnswerSource| {
                    chunks
                        .iter()
                        .filter(|c| c.verdict == ChunkVerdict::Usable(source))
                        .count()
                };
                let not_usable = chunks
                    .iter()
                    .filter(|c| matches!(c.verdict, ChunkVerdict::NotUsable(_)))
                    .count();
                let recheck = match recheck {
                    EpochRecheck::Unchanged => "unchanged".to_string(),
                    EpochRecheck::Moved { to } => format!("moved_to={to}"),
                    EpochRecheck::Failed(e) => format!("failed ({e})"),
                };
                println!(
                    "repush_audit_file: 0x{} epoch={epoch} epoch_recheck={recheck} assigned={} \
                     usable_public_manifest={} usable_pushed_proof={} not_usable={not_usable}",
                    hex::encode(merkle_root),
                    chunks.len(),
                    count(AnswerSource::PublicManifest),
                    count(AnswerSource::PushedProof),
                );
                for c in chunks {
                    if let ChunkVerdict::NotUsable(reason) = &c.verdict {
                        println!(
                            "repush_audit_not_usable: 0x{} chunk={} reason={reason}",
                            hex::encode(merkle_root),
                            c.chunk_index
                        );
                    }
                }
            }
            FileAudit::Abandoned { merkle_root } => {
                println!(
                    "repush_audit_file: 0x{} abandoned",
                    hex::encode(merkle_root)
                );
            }
            FileAudit::NotRegistered { merkle_root } => {
                println!(
                    "repush_audit_file: 0x{} not_registered",
                    hex::encode(merkle_root)
                );
            }
            FileAudit::Error { merkle_root, error } => {
                println!(
                    "repush_audit_file: 0x{} error={error}",
                    hex::encode(merkle_root)
                );
            }
        }
    }
    let epochs = report
        .covered_epochs()
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    match report.verdict() {
        AuditVerdict::Complete => println!("repush_audit: complete for epochs {{{epochs}}}"),
        AuditVerdict::Incomplete => println!("repush_audit: incomplete"),
        AuditVerdict::Error => println!("repush_audit: error"),
        AuditVerdict::NoInventory => println!("repush_audit: no_inventory"),
    }
    Ok(report.exit_code())
}

/// Owner-triggered `ReassignChunksV2` (see `sum_node::reassign_v2`).
/// Chain-only: no network stack. Exits non-zero on every outcome except a
/// finalized reassignment or a verified dry run.
async fn run_reassign_v2(
    seed: [u8; 32],
    rpc_url: String,
    chain_id_arg: u64,
    fee_per_tx: u128,
    profile: NodeProfile,
    merkle_root_hex: String,
    dry_run: bool,
) -> Result<()> {
    use sum_node::reassign_v2::{ReassignOutcome, ReassignRequest, reassign_chunks_v2};

    let merkle_root = parse_merkle_root_hex(&merkle_root_hex)?;
    let rpc = Arc::new(L1RpcClient::new(rpc_url));
    let defaults = sum_node::ingest_v2::IngestParamsDefaults::default();
    let params = build_v2_ingest_params(&rpc, profile, chain_id_arg, fee_per_tx, defaults).await?;
    let req = ReassignRequest {
        merkle_root,
        chain_id: params.chain_id,
        fee: params.fee_per_tx,
        dry_run,
        poll_interval: params.poll_interval,
        finality_timeout: params.finality_timeout,
    };
    let root = format!("0x{}", hex::encode(merkle_root));
    match reassign_chunks_v2(rpc.as_ref(), &seed, &req).await {
        ReassignOutcome::Reassigned {
            tx_hash,
            finalized_at_height,
            departed,
        } => {
            info!(%root, %tx_hash, finalized_at_height, departed = %departed.archive, "REASSIGN finalized");
            println!(
                "reassigned: {root} tx={tx_hash} finalized_at_height={finalized_at_height} \
                 departed_assignee={} ({:?})",
                departed.archive, departed.evidence
            );
            Ok(())
        }
        ReassignOutcome::DryRun {
            nonce,
            fee,
            signing_hash,
            departed,
            head,
        } => {
            println!(
                "dry run: ReassignChunksV2 for {root} verified (nonce={nonce} fee={fee} \
                 signing_hash={signing_hash}); departed_assignee={} ({:?}); coverage read \
                 twice between two reads of chain head height {} hash {}; nothing signed \
                 or sent",
                departed.archive, departed.evidence, head.height, head.hash
            );
            Ok(())
        }
        ReassignOutcome::NoDepartedAssignee {
            latest_assignment_epoch,
            departed,
            head,
        } => anyhow::bail!(
            "reassign: no departed assignee; not submitting. The chain reports \
             reassignment_needed for {root}, but no archive that left the latest \
             snapshot (epoch {latest_assignment_epoch}; departed: {}) holds a chunk of \
             this file (chain head height {} hash {})",
            departed.join(", "),
            head.height,
            head.hash
        ),
        ReassignOutcome::UnstableRead { attempts, reason } => anyhow::bail!(
            "reassign: the coverage reads for {root} did not stay stable in {attempts} \
             attempts ({reason}); nothing submitted, re-run the command"
        ),
        ReassignOutcome::UnusableCoverage { reason } => anyhow::bail!(
            "reassign: the coverage response for {root} cannot support the decision \
             ({reason}); nothing submitted"
        ),
        ReassignOutcome::NotRegistered => {
            anyhow::bail!("reassign: {root} has no V2 file or coverage row on chain")
        }
        ReassignOutcome::NotOwner { owner } => {
            anyhow::bail!("reassign: {root} is owned by {owner}, not this key; refusing to sign")
        }
        ReassignOutcome::NotNeeded {
            latest_assignment_epoch,
        } => anyhow::bail!(
            "reassign: the chain does not report reassignment_needed for {root} \
             (latest_assignment_epoch={latest_assignment_epoch:?}); nothing submitted"
        ),
        ReassignOutcome::BuildMismatch { reason } => anyhow::bail!(
            "reassign: storage_buildReassignChunksV2 output does not match the request \
             ({reason}); nothing signed"
        ),
        ReassignOutcome::Refused {
            tx_hash,
            block_height,
            reason,
        } => anyhow::bail!(
            "reassign: chain refused {tx_hash} (block_height={block_height:?}): {reason}"
        ),
        ReassignOutcome::Failed { source } => Err(source.context("reassign failed")),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_abandon_v2(
    keypair: Keypair,
    seed: [u8; 32],
    rpc_url: String,
    chain_id_arg: u64,
    fee_per_tx: u128,
    profile: NodeProfile,
    _net_config: NetConfig, // NetConfig accepted for CLI uniformity but unused — abandon is chain-only.
    merkle_root_hex: String,
) -> Result<()> {
    let merkle_root = parse_merkle_root_hex(&merkle_root_hex)?;
    let l1_addr = identity::l1_address_from_keypair(&keypair);
    // Abandon is a chain-only operation. Stand up a `NoopNet` instead
    // of a real `SumNet` so the operator can recover their fee deposit
    // even if the local libp2p stack can't bind (UDP port in use, mDNS
    // unavailable, etc). The pipeline's `abandon` path never calls
    // `push_chunk_v2` / `push_manifest_v2` / `next_event`; if a future
    // refactor accidentally does, `NoopNet` bails loudly.
    let net = Arc::new(sum_node::ingest_v2::NoopNet);
    let rpc = Arc::new(L1RpcClient::new(rpc_url));

    let defaults = sum_node::ingest_v2::IngestParamsDefaults::default();
    let params = build_v2_ingest_params(&rpc, profile, chain_id_arg, fee_per_tx, defaults).await?;
    // Empty resolver — abandon doesn't push, so peers don't matter.
    let resolver = Arc::new(sum_node::ingest_v2::MapPeerResolver::new());
    // keypair would have been used to build a SumNet; threaded into
    // `_keypair` so we don't drop it unused.
    let _ = keypair;
    let pipeline =
        sum_node::ingest_v2::IngestPipeline::new(rpc, net, resolver, seed, l1_addr, params);

    match pipeline.abandon(merkle_root).await {
        sum_node::ingest_v2::AbandonOutcome::Abandoned {
            tx_hash,
            finalized_at_height,
        } => {
            info!(%tx_hash, finalized_at_height, "ABANDON finalized");
        }
        sum_node::ingest_v2::AbandonOutcome::NotAdmissible {
            reason,
            current_height,
            earliest_admissible_height,
        } => {
            warn!(
                current_height,
                earliest_admissible_height,
                %reason,
                "ABANDON not admissible — pre-check rejected"
            );
        }
        sum_node::ingest_v2::AbandonOutcome::Failed { source } => {
            warn!(%source, "ABANDON failed");
        }
    }
    Ok(())
}

// ── Private ingest helpers (Phase 4a) ─────────────────────────────────────────

/// Parse one `--recipient` value: `<addr_b58>` or
/// `<addr_b58>:<expires_at_height>`. Anything else (multiple `:`, empty
/// halves, non-base58, non-numeric expires) is rejected — silently
/// dropping a malformed recipient could surprise the operator who
/// expects shared access.
fn parse_recipient_spec(s: &str) -> Result<([u8; 20], Option<u64>)> {
    let (addr_str, expires) = match s.split_once(':') {
        Some((a, e)) => {
            let h: u64 = e.parse().map_err(|_| {
                anyhow::anyhow!("recipient {s:?}: expires_at must be a u64 block height")
            })?;
            (a, Some(h))
        }
        None => (s, None),
    };
    if addr_str.is_empty() {
        anyhow::bail!("recipient {s:?}: empty L1 address");
    }
    let addr = sum_net::l1_address_from_base58(addr_str)
        .map_err(|e| anyhow::anyhow!("recipient {s:?}: {e}"))?;
    Ok((addr, expires))
}

/// Build a [`PrivateIngestSpec`](sum_node::ingest_v2::PrivateIngestSpec)
/// from a list of CLI recipient specs. Looks up each recipient's
/// X25519 pubkey via `account_getEncryptionPublicKey` and aborts the
/// ingest if any recipient lacks a registered key — silently dropping
/// such recipients would leave the operator with a less-shared file
/// than they asked for.
async fn build_private_ingest_spec(
    rpc: &sum_node::rpc_client::L1RpcClient,
    seed: &[u8; 32],
    owner_l1_address: [u8; 20],
    specs: &[String],
) -> Result<sum_node::ingest_v2::PrivateIngestSpec> {
    use sum_node::ingest_v2::{PrivateIngestSpec, PrivateRecipient};

    let (_x25519_secret, owner_x25519_pubkey) = sum_crypto::x25519_keypair_from_ed25519_seed(seed);

    // Defense in depth: warn (but don't abort) if the owner's derived
    // pubkey is not registered on chain. A Private file with an
    // owner-only access list is still useful — the owner's bundle is
    // built from the *derived* pubkey here, not from chain — but if
    // the chain doesn't know about it, no other account can ever wrap
    // K_file FOR the owner from a future share. Worth surfacing.
    let owner_b58 = sum_net::l1_address_base58(&owner_l1_address);
    match rpc.account_get_encryption_public_key(&owner_b58).await {
        Ok(Some(chain_pk)) if chain_pk == owner_x25519_pubkey => {}
        Ok(Some(chain_pk)) => {
            warn!(
                addr = %owner_b58,
                derived = %hex::encode(owner_x25519_pubkey),
                on_chain = %hex::encode(chain_pk),
                "owner's derived X25519 pubkey differs from the on-chain registered key — your bundle will be sealed against the derived key, not the chain key"
            );
        }
        Ok(None) => {
            warn!(
                addr = %owner_b58,
                "owner has no encryption pubkey on chain — run `sum-node register-encryption-key` first if you want others to be able to share future Private files with you"
            );
        }
        Err(e) => warn!(addr = %owner_b58, %e, "could not pre-check owner's chain encryption key"),
    }

    let mut recipients: Vec<PrivateRecipient> = Vec::with_capacity(specs.len());
    for raw in specs {
        let (addr, expires_at) = parse_recipient_spec(raw)?;
        let addr_b58 = sum_net::l1_address_base58(&addr);
        let pk = rpc
            .account_get_encryption_public_key(&addr_b58)
            .await
            .with_context(|| format!("recipient {raw:?}: account_getEncryptionPublicKey failed"))?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "recipient {raw:?} ({addr_b58}) has no encryption pubkey registered on chain — \
                     ask them to run `sum-node register-encryption-key` first, or remove from --recipient"
                )
            })?;
        recipients.push(PrivateRecipient {
            l1_address: addr,
            x25519_pubkey: pk,
            expires_at,
        });
    }

    Ok(PrivateIngestSpec {
        owner_l1_address,
        owner_x25519_pubkey,
        recipients,
    })
}

// ── Register-encryption-key (Phase 4a) ───────────────────────────────────────

/// Submit `NodeRegistryV2::RegisterEncryptionKey` for this account's
/// derived X25519 pubkey, then wait for finality.
///
/// Idempotent on chain: re-running with the same seed re-derives the
/// same X25519 pubkey, so a second submission is a (fee-burning) no-op
/// at the storage layer. We still warn rather than skip if the chain
/// already has a key registered; the operator may be rotating keys (a
/// future feature), and silently dropping the tx would be surprising.
async fn run_register_encryption_key(
    keypair: Keypair,
    seed: [u8; 32],
    rpc_url: String,
    chain_id: u64,
    fee: u128,
) -> Result<()> {
    use sum_node::tx_builder::build_register_encryption_key_tx;
    use sum_node::tx_wait::{TxWaitError, wait_for_finalized};

    let l1_addr = identity::l1_address_from_keypair(&keypair);
    let l1_b58 = identity::l1_address_base58(&l1_addr);
    let rpc = L1RpcClient::new(rpc_url);

    // V2-enabled gate: RegisterEncryptionKey is a NodeRegistryV2 op
    // and would be rejected (fee burned) before the chain has
    // activated V2. Read live params and the finalized head; refuse
    // up front when V2 is disabled (`v2_enabled_from_height = null`)
    // or scheduled for a future height.
    let cp = rpc.chain_get_chain_params().await?;
    let head = rpc.chain_get_block_height().await?;
    match cp.v2_enabled_from_height {
        None => anyhow::bail!(
            "V2 disabled on this chain (chain_getChainParams.v2_enabled_from_height = null) — \
             refusing to submit RegisterEncryptionKey; the chain would reject it"
        ),
        Some(enabled_at) if head.height < enabled_at => anyhow::bail!(
            "V2 not enabled yet: finalized height {} < v2_enabled_from_height {} \
             ({} blocks remaining); refusing to submit RegisterEncryptionKey — \
             the chain would burn the fee",
            head.height,
            enabled_at,
            enabled_at - head.height,
        ),
        Some(_) => {}
    }

    // Derive the X25519 pubkey deterministically from the Ed25519 seed.
    let (_x25519_secret, x25519_pubkey) = sum_crypto::x25519_keypair_from_ed25519_seed(&seed);

    // Read-before-write: log whether we're registering fresh or
    // overwriting. Don't fail on a mismatched-pubkey overwrite — the
    // user might be rotating a leaked secret. Do fail on RPC errors
    // other than "no key registered".
    match rpc.account_get_encryption_public_key(&l1_b58).await {
        Ok(None) => info!(addr = %l1_b58, "no encryption key on chain — registering fresh"),
        Ok(Some(existing)) if existing == x25519_pubkey => {
            info!(
                addr = %l1_b58,
                pubkey = %hex::encode(x25519_pubkey),
                "encryption key already registered with the derived pubkey — re-submitting will be a no-op overwrite (fees will still be burned)"
            );
        }
        Ok(Some(existing)) => {
            warn!(
                addr = %l1_b58,
                existing_pubkey = %hex::encode(existing),
                derived_pubkey = %hex::encode(x25519_pubkey),
                "encryption key on chain differs from the derived key — overwriting (key rotation)"
            );
        }
        Err(e) => {
            warn!(addr = %l1_b58, err = %e, "could not pre-check encryption key on chain — proceeding anyway")
        }
    }

    let nonce = rpc.get_nonce(&l1_b58).await?;
    let tx_hex = build_register_encryption_key_tx(&seed, chain_id, nonce, fee, x25519_pubkey)?;
    let tx_hash = rpc.send_raw_transaction(&tx_hex).await?;

    info!(
        %tx_hash,
        addr = %l1_b58,
        pubkey = %hex::encode(x25519_pubkey),
        "RegisterEncryptionKey submitted, waiting for finality"
    );

    let height = wait_for_finalized(
        &rpc,
        &tx_hash,
        sum_node::tx_wait::DEFAULT_POLL_INTERVAL,
        Duration::from_secs(120),
    )
    .await
    .map_err(|e| match e {
        TxWaitError::Failed {
            reason,
            block_height,
        } => {
            anyhow::anyhow!("RegisterEncryptionKey failed at height {block_height:?}: {reason}")
        }
        TxWaitError::Dropped => anyhow::anyhow!(
            "RegisterEncryptionKey dropped from mempool — re-run with a fresh nonce"
        ),
        TxWaitError::Timeout { last_status } => {
            anyhow::anyhow!("RegisterEncryptionKey timed out (last status: {last_status:?})")
        }
        TxWaitError::Rpc(e) => e,
    })?;

    info!(
        %tx_hash,
        height,
        addr = %l1_b58,
        pubkey = %hex::encode(x25519_pubkey),
        "RegisterEncryptionKey finalized — this account can now receive private files"
    );
    Ok(())
}

// ── Register-node (NodeRegistry V1) ──────────────────────────────────────────

/// Submit `NodeRegistry::Register(ArchiveNode)` for this account, then
/// wait for finality. Production-shape counterpart to
/// `e2e-helper register-node` (which is RPC-fire-and-forget).
///
/// `chain_id` comes from the live RPC (`chain_id`) — operators using
/// this command should not have to keep `--chain-id` in sync with the
/// network they're aimed at. The CLI's top-level `--chain-id` flag is
/// for V2 paths that already had it threaded; we ignore it here so a
/// stale flag value cannot cause a silently-rejected registration.
async fn run_register_node(
    keypair: Keypair,
    seed: [u8; 32],
    rpc_url: String,
    fee: u128,
    stake: u64,
) -> Result<()> {
    use sum_node::tx_builder::build_register_archive_node_tx;
    use sum_node::tx_wait::{TxWaitError, wait_for_finalized};

    let l1_addr = identity::l1_address_from_keypair(&keypair);
    let l1_b58 = identity::l1_address_base58(&l1_addr);
    let rpc = L1RpcClient::new(rpc_url);

    let chain_id = rpc.get_chain_id().await?;
    let nonce = rpc.get_nonce(&l1_b58).await?;
    let tx_hex = build_register_archive_node_tx(&seed, chain_id, nonce, fee, stake)?;
    let tx_hash = rpc.send_raw_transaction(&tx_hex).await?;

    info!(
        %tx_hash,
        addr = %l1_b58,
        chain_id,
        stake,
        "RegisterNode submitted, waiting for finality"
    );

    let height = wait_for_finalized(
        &rpc,
        &tx_hash,
        sum_node::tx_wait::DEFAULT_POLL_INTERVAL,
        Duration::from_secs(120),
    )
    .await
    .map_err(|e| match e {
        TxWaitError::Failed {
            reason,
            block_height,
        } => anyhow::anyhow!("RegisterNode failed at height {block_height:?}: {reason}"),
        TxWaitError::Dropped => {
            anyhow::anyhow!("RegisterNode dropped from mempool — re-run with a fresh nonce")
        }
        TxWaitError::Timeout { last_status } => {
            anyhow::anyhow!("RegisterNode timed out (last status: {last_status:?})")
        }
        TxWaitError::Rpc(e) => e,
    })?;

    info!(
        %tx_hash,
        height,
        addr = %l1_b58,
        "RegisterNode finalized"
    );
    // Stable stdout contract for WS2b scenario 2 + operator scripts:
    // first the tx hash, then the finalized height. Each on its own
    // line, `key: value` so consumers can grep without positional
    // assumptions.
    println!("tx_hash: {tx_hash}");
    println!("finalized_height: {height}");
    Ok(())
}

// ── Fetch mode ───────────────────────────────────────────────────────────────

async fn run_fetch(
    keypair: Keypair,
    store_dir: Option<PathBuf>,
    net_config: NetConfig,
    cid: String,
) -> Result<()> {
    let net = SumNet::new(net_config, keypair).await?;
    let mut store = SumStore::new(StoreConfig::resolve(store_dir)?)?;

    if store.has_chunk(&cid) {
        info!(%cid, "chunk already exists locally");
        return Ok(());
    }

    info!(%cid, "waiting for a peer that has the chunk...");
    let timeout = Duration::from_secs(60);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut target_peer = None;

    loop {
        tokio::select! {
            Some(event) = net.next_event() => {
                match &event {
                    SumNetEvent::MessageReceived { topic, data, from } if topic == TOPIC_STORAGE => {
                        if let Some(ann) = decode_announcement(data)
                            && ann.chunk_cid == cid
                        {
                            info!(from = %from, "found peer with chunk");
                            target_peer = Some(*from);
                            break;
                        }
                    }
                    SumNetEvent::PeerDiscovered { peer_id, .. } => {
                        if target_peer.is_none() {
                            info!(%peer_id, "discovered peer — will request chunk");
                            target_peer = Some(*peer_id);
                            break;
                        }
                    }
                    _ => print_event(&event),
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                anyhow::bail!("timed out waiting for a peer with chunk {cid}");
            }
        }
    }

    // Wait briefly for connections to establish before sending the request.
    // mDNS discovery can find a peer before the QUIC connection is ready.
    tokio::time::sleep(Duration::from_secs(2)).await;

    let peer = target_peer.unwrap();
    info!(%peer, "sending chunk request");
    store
        .fetcher
        .start_fetch(&net, peer, cid.clone())
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let fetch_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut retries = 0;
    loop {
        tokio::select! {
            Some(event) = net.next_event() => {
                match event {
                    SumNetEvent::ShardReceived { response, .. } => {
                        match store.fetcher.on_chunk_received(&net, &store.local, &response).await {
                            FetchOutcome::InProgress => {}
                            FetchOutcome::Complete { cid, size } => {
                                info!(%cid, size, "chunk fetched successfully");
                                net.shutdown().await?;
                                return Ok(());
                            }
                            FetchOutcome::Failed { cid, error } => {
                                anyhow::bail!("chunk fetch failed for {cid}: {error}");
                            }
                        }
                    }
                    // Single-CID fetch: only a failure of the request for
                    // *this* CID counts against the retry budget. Any other
                    // outbound request failing — to this peer or another — must
                    // not consume a retry or trigger a re-fetch.
                    SumNetEvent::ShardRequestFailed {
                        peer_id,
                        error,
                        origin,
                    } if origin.requested_cid() == Some(cid.as_str()) => {
                        retries += 1;
                        warn!(%error, retries, "chunk request failed — will retry");
                        if retries > 5 {
                            anyhow::bail!("chunk request failed after {retries} retries: {error}");
                        }
                        // Wait and retry with the same peer (connection may now be ready).
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        info!(%peer_id, "retrying fetch");
                        let _ = store.fetcher.start_fetch(&net, peer_id, cid.clone()).await;
                    }
                    SumNetEvent::PeerConnected { peer_id } => {
                        if !store.fetcher.is_active(&cid) {
                            info!(%peer_id, "retrying fetch with connected peer");
                            let _ = store.fetcher.start_fetch(&net, peer_id, cid.clone()).await;
                        }
                        print_event(&SumNetEvent::PeerConnected { peer_id });
                    }
                    _ => print_event(&event),
                }
            }
            _ = tokio::time::sleep_until(fetch_deadline) => {
                anyhow::bail!("timed out fetching chunk {cid}");
            }
            _ = tokio::signal::ctrl_c() => {
                info!("Ctrl-C — aborting fetch");
                net.shutdown().await?;
                return Ok(());
            }
        }
    }
}

// ── Download mode ────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn run_download(
    keypair: Keypair,
    store_dir: Option<PathBuf>,
    seed: Option<[u8; 32]>,
    rpc_url: String,
    net_config: NetConfig,
    merkle_root: String,
    output: PathBuf,
    max_concurrent: usize,
    timeout_secs: u64,
) -> Result<()> {
    info!(%merkle_root, output = %output.display(), "starting download");

    // ── Step 1: pre-flight chain probes BEFORE any libp2p work ─────
    //
    // We need the V2 file row to know whether this is a Private file,
    // and we want to fail fast on the obvious operator mistakes
    // (missing --key-file for a Private file) without burning a UDP
    // bind, mDNS announce, or QUIC handshake. Doing the RPC probe
    // first costs one HTTP round-trip but lets us bail before any
    // network state mutates.
    let parsed_root = parse_merkle_root_hex(&merkle_root)?;
    let root_hex = format!("0x{}", hex::encode(parsed_root));
    let rpc = Arc::new(L1RpcClient::new(rpc_url));
    let v2_info = rpc
        .storage_get_file_info_v2(&root_hex, None, None)
        .await
        .ok()
        .flatten();

    // Private + missing seed → bail before SumNet::new.
    if let Some(info) = v2_info.as_ref()
        && info.visibility.is_private()
        && seed.is_none()
    {
        anyhow::bail!(
            "download of Private file {merkle_root} requires --key-file \
                 (no X25519 secret to unwrap K_file)"
        );
    }

    // ── Step 2: route based on chain V2 row (fail closed on unknown
    //          visibility bytes; see download_route.rs). Routing
    //          decision must depend only on the V2 chain row presence
    //          and visibility — not on local chunk store, peer state,
    //          or any side channel.
    let path = route_download_target(v2_info.as_ref())?;

    // ── Step 3: now safe to start networking ───────────────────────
    let net = Arc::new(SumNet::new(net_config, keypair.clone()).await?);

    if matches!(path, DownloadPath::V2Private) {
        let info = v2_info.expect("V2Private implies Some(info)");
        let seed = seed.expect("checked above before SumNet::new");
        return run_download_private(
            keypair,
            seed,
            rpc,
            net,
            info,
            parsed_root,
            output,
            max_concurrent,
            Duration::from_secs(timeout_secs),
        )
        .await;
    }
    // V2 rows must use the V2 request protocol. With V2 advertised first,
    // sending V1 payloads on a V2 stream fails at the codec layer. V1 is
    // retained only for legacy rows with no storage_getFileInfoV2 result.
    let store = Arc::new(RwLock::new(SumStore::new(StoreConfig::resolve(
        store_dir,
    )?)?));
    let peer_addresses: Arc<RwLock<HashMap<sum_net::PeerId, [u8; 20]>>> =
        Arc::new(RwLock::new(HashMap::new()));
    // Fetch chain params ONCE at operation entry (#33) so V1 download's
    // holder-map computation uses the live R. Production profile
    // hard-fails; dev profile falls back with WARN.
    // Fetch chain params ONCE at operation entry (#33). Download is
    // fail-closed on chain-param RPC error regardless of profile —
    // silent fallback to a hardcoded R would compute the wrong
    // per-chunk holder map and route requests to the wrong archives.
    let runtime_r = match rpc.chain_get_chain_params().await {
        Ok(cp) => {
            sum_node::runtime_params::RuntimeChainParams::from_chain(&cp)
                .assignment_replication_factor
        }
        Err(e) => anyhow::bail!(
            "download: chain_getChainParams failed; refusing to build V1 holder \
             map with a hardcoded replication factor. RPC error: {e}"
        ),
    };
    let orchestrator = DownloadOrchestrator::new(
        merkle_root,
        output.clone(),
        rpc,
        max_concurrent,
        Duration::from_secs(timeout_secs),
        runtime_r,
    );

    let result = match path {
        DownloadPath::V2Public => {
            let info = v2_info.expect("V2Public implies Some(info)");
            orchestrator
                .run_v2_public(net.clone(), store, peer_addresses, info)
                .await?
        }
        DownloadPath::V1Legacy => orchestrator.run(net.clone(), store, peer_addresses).await?,
        DownloadPath::V2Private => unreachable!("V2Private handled above"),
    };

    info!(
        chunks_fetched = result.chunks_fetched,
        chunks_skipped = result.chunks_skipped,
        total_bytes = result.total_bytes,
        merkle_verified = result.merkle_verified,
        peers_contacted = result.peers_contacted.len(),
        duration_ms = result.duration().as_millis() as u64,
        output = %output.display(),
        "download complete"
    );

    net.shutdown().await?;
    Ok(())
}

// ── Send mode ─────────────────────────────────────────────────────────────────

async fn run_send(keypair: Keypair, net_config: NetConfig, message: String) -> Result<()> {
    let node = SumNet::new(net_config, keypair).await?;

    const TIMEOUT: Duration = Duration::from_secs(30);
    info!("waiting for a peer on the LAN (timeout: {TIMEOUT:?})");

    let result = tokio::time::timeout(TIMEOUT, discover_and_send(&node, &message)).await;

    match result {
        Ok(inner) => inner,
        Err(_elapsed) => {
            warn!("timed out — are both nodes on the same LAN?");
            Err(anyhow::anyhow!("no peer discovered within timeout"))
        }
    }
}

async fn discover_and_send(node: &SumNet, message: &str) -> Result<()> {
    while let Some(event) = node.next_event().await {
        print_event(&event);

        if let SumNetEvent::PeerDiscovered { peer_id, .. } = &event {
            info!(%peer_id, "peer found — publishing");
            tokio::time::sleep(Duration::from_millis(500)).await;
            node.publish(TOPIC_TEST, message.as_bytes().to_vec())
                .await?;
            info!("sent on '{TOPIC_TEST}' — exiting");
            tokio::time::sleep(Duration::from_millis(300)).await;
            node.shutdown().await?;
            return Ok(());
        }
    }
    Err(anyhow::anyhow!(
        "event stream closed before a peer was discovered"
    ))
}

// ── Event printer ─────────────────────────────────────────────────────────────

fn print_event(event: &SumNetEvent) {
    match event {
        SumNetEvent::Listening { addr } => info!("LISTENING    {addr}"),
        SumNetEvent::PeerDiscovered { peer_id, addrs } => {
            info!("DISCOVERED   {peer_id}  addrs={addrs:?}")
        }
        SumNetEvent::PeerExpired { peer_id } => info!("EXPIRED      {peer_id}"),
        SumNetEvent::PeerConnected { peer_id } => info!("CONNECTED    {peer_id}"),
        SumNetEvent::PeerDisconnected { peer_id } => info!("DISCONNECTED {peer_id}"),
        SumNetEvent::MessageReceived { from, topic, data } => {
            let _text = String::from_utf8_lossy(data);
            info!(
                "MESSAGE      topic={topic}  from={from}  len={}",
                data.len()
            );
        }
        SumNetEvent::ShardRequested {
            peer_id,
            request,
            channel_id,
        } => info!(
            "CHUNK_REQ    peer={peer_id}  cid={}  ch={channel_id}",
            request.cid
        ),
        SumNetEvent::ShardReceived {
            peer_id,
            response,
            origin,
        } => info!(
            "CHUNK_RECV   peer={peer_id}  asked={}  cid={}  offset={}  bytes={}",
            origin.kind().label(),
            response.cid,
            response.offset,
            response.data.len()
        ),
        SumNetEvent::ShardRequestedV2 {
            peer_id,
            request,
            channel_id,
        } => {
            let kind = match request {
                sum_net::ShardRequestV2::Pull { .. } => "Pull",
                sum_net::ShardRequestV2::Push { .. } => "Push",
                sum_net::ShardRequestV2::ManifestPush { .. } => "ManifestPush",
                sum_net::ShardRequestV2::ManifestPull { .. } => "ManifestPull",
            };
            info!("V2_REQ       peer={peer_id}  kind={kind}  ch={channel_id}");
        }
        SumNetEvent::ShardReceivedV2 {
            peer_id,
            response,
            origin,
        } => {
            let kind = match response {
                sum_net::ShardResponseV2::Data { .. } => "Data",
                sum_net::ShardResponseV2::PushAck { .. } => "PushAck",
                sum_net::ShardResponseV2::ManifestPushAck { .. } => "ManifestPushAck",
                sum_net::ShardResponseV2::ManifestData { .. } => "ManifestData",
            };
            info!(
                "V2_RECV      peer={peer_id}  asked={}  kind={kind}",
                origin.kind().label()
            );
        }
        SumNetEvent::ShardRequestFailed {
            peer_id,
            error,
            origin,
        } => {
            info!(
                "CHUNK_FAIL   peer={peer_id}  asked={}  error={error}",
                origin.kind().label()
            )
        }
        SumNetEvent::PeerIdentified {
            peer_id,
            l1_address,
        } => info!(
            "IDENTIFIED   peer={peer_id}  l1={}",
            identity::l1_address_base58(l1_address)
        ),
        SumNetEvent::NatStatusChanged {
            is_public,
            public_addr,
        } => {
            let kind = if *is_public { "PUBLIC" } else { "PRIVATE" };
            match public_addr {
                Some(addr) => info!("NAT_STATUS   {kind}  addr={addr}"),
                None => info!("NAT_STATUS   {kind}"),
            }
        }
        SumNetEvent::RelayReservation {
            relay_peer_id,
            relay_addr,
        } => info!("RELAY_RSV    relay={relay_peer_id}  addr={relay_addr}"),
        SumNetEvent::HolePunchSucceeded { peer_id } => info!("HOLEPUNCH_OK peer={peer_id}"),
        SumNetEvent::HolePunchFailed { peer_id, error } => {
            info!("HOLEPUNCH_NG peer={peer_id}  error={error}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every test that reads or writes the networking environment takes this:
    /// the environment is process-wide and `Cli::try_parse_from` reads it.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const NET_ENV: [&str; 2] = ["SUM_MDNS", "SUM_OUTBOUND_ALLOW"];

    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl EnvGuard {
        fn set(pairs: &[(&'static str, Option<&str>)]) -> Self {
            let mut prior = Vec::new();
            for (k, v) in pairs {
                prior.push((*k, std::env::var_os(k)));
                match v {
                    Some(v) => unsafe { std::env::set_var(k, v) },
                    None => unsafe { std::env::remove_var(k) },
                }
            }
            EnvGuard(prior)
        }

        fn cleared() -> Self {
            Self::set(&NET_ENV.map(|k| (k, None)))
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.0 {
                match v {
                    Some(v) => unsafe { std::env::set_var(k, v) },
                    None => unsafe { std::env::remove_var(k) },
                }
            }
        }
    }

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("sum-node").chain(args.iter().copied()))
    }

    /// The networking subcommands, with the positional arguments each needs.
    fn networking_invocations() -> Vec<Vec<&'static str>> {
        let root = "00".repeat(32);
        let root: &'static str = Box::leak(root.into_boxed_str());
        vec![
            vec!["listen"],
            vec!["ingest-v2", "file.bin"],
            vec!["resume", root, "file.bin"],
            vec!["download", root, "--output", "out.bin"],
            vec!["fetch", "bafkexample"],
            vec!["send", "hello"],
        ]
    }

    /// With neither flag nor variable the config is exactly the pre-#79 one.
    #[test]
    fn defaults_are_unchanged_mdns_on_and_no_policy() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::cleared();
        for args in networking_invocations() {
            let cli = parse(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert_eq!(cli.mdns, MdnsMode::On);
            let cfg = net_config_from_cli(&cli);
            assert!(cfg.mdns, "{args:?}");
            assert!(cfg.outbound_allow.is_empty(), "{args:?}");
            assert_eq!(cfg.listen_ip, None);
            let policy = sum_net::NetPolicy::from_config(&cfg).unwrap();
            assert!(!policy.is_restricted());
            assert!(policy.mdns_enabled());
        }
    }

    #[test]
    fn flags_set_mdns_and_the_allow_list() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::cleared();
        let cli = parse(&[
            "--mdns",
            "off",
            "--outbound-allow",
            "/ip4/127.0.0.1/tcp/4001,10.0.0.0/8",
            "--outbound-allow",
            "/ip4/127.0.0.1/udp/4001/quic-v1",
            "listen",
        ])
        .unwrap();
        let cfg = net_config_from_cli(&cli);
        assert!(!cfg.mdns);
        assert_eq!(
            cfg.outbound_allow,
            [
                "/ip4/127.0.0.1/tcp/4001",
                "10.0.0.0/8",
                "/ip4/127.0.0.1/udp/4001/quic-v1"
            ]
        );
        let policy = sum_net::NetPolicy::from_config(&cfg).unwrap();
        assert!(policy.is_restricted());
        assert_eq!(policy.allow_list().unwrap().entries().len(), 3);
    }

    /// OmniNode launches `sum-node` children through the environment, so the
    /// variables must reach every networking subcommand.
    #[test]
    fn env_vars_reach_every_networking_subcommand() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::set(&[
            ("SUM_MDNS", Some("off")),
            (
                "SUM_OUTBOUND_ALLOW",
                Some("/ip4/127.0.0.1/tcp/4101,/ip4/127.0.0.1/tcp/4102"),
            ),
        ]);
        for args in networking_invocations() {
            let cli = parse(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
            let cfg = net_config_from_cli(&cli);
            assert!(!cfg.mdns, "{args:?}");
            assert_eq!(
                cfg.outbound_allow,
                ["/ip4/127.0.0.1/tcp/4101", "/ip4/127.0.0.1/tcp/4102"],
                "{args:?}"
            );
        }
    }

    #[test]
    fn mdns_accepts_boolean_spellings_from_the_environment() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for (value, want) in [
            ("off", MdnsMode::Off),
            ("false", MdnsMode::Off),
            ("0", MdnsMode::Off),
            ("no", MdnsMode::Off),
            ("on", MdnsMode::On),
            ("true", MdnsMode::On),
            ("1", MdnsMode::On),
        ] {
            let _env = EnvGuard::set(&[("SUM_MDNS", Some(value)), ("SUM_OUTBOUND_ALLOW", None)]);
            assert_eq!(parse(&["listen"]).unwrap().mdns, want, "SUM_MDNS={value}");
        }
        let _env = EnvGuard::set(&[("SUM_MDNS", Some("sometimes"))]);
        assert_eq!(
            parse(&["listen"]).err().map(|e| e.exit_code()),
            Some(2),
            "an unknown SUM_MDNS value is a usage error"
        );
    }

    /// A malformed entry is a usage error (exit 2) from the flag and from the
    /// variable alike, before any networking starts.
    #[test]
    fn a_malformed_entry_is_a_usage_error() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::cleared();
        let err = parse(&["--outbound-allow", "/ip4/127.0.0.1/tcp/0", "listen"])
            .err()
            .expect("port 0 must be refused");
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("--outbound-allow"), "{err}");

        let _env = EnvGuard::set(&[("SUM_OUTBOUND_ALLOW", Some("not-an-address"))]);
        let err = parse(&["listen"]).err().expect("garbage must be refused");
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn blank_items_are_ignored_and_an_empty_variable_is_no_policy() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::set(&[
            ("SUM_MDNS", None),
            ("SUM_OUTBOUND_ALLOW", Some("/ip4/127.0.0.1/tcp/4001,")),
        ]);
        let cfg = net_config_from_cli(&parse(&["listen"]).unwrap());
        let policy = sum_net::NetPolicy::from_config(&cfg).unwrap();
        assert_eq!(policy.allow_list().unwrap().entries().len(), 1);

        let _env = EnvGuard::set(&[("SUM_OUTBOUND_ALLOW", Some(""))]);
        let cfg = net_config_from_cli(&parse(&["listen"]).unwrap());
        assert!(
            !sum_net::NetPolicy::from_config(&cfg)
                .unwrap()
                .is_restricted()
        );
    }
}
