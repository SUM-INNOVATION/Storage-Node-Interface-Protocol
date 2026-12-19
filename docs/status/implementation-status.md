# Implementation status

Current feature matrix. Every row lists whether the item is shipped
or planned, gives the SNIP-side entry point, and points at the
authoritative documentation. When the row's status depends on a
chain-side feature gate, the gate is named and the row records
where the current-day gate value can be verified.

If a row here disagrees with an archived plan document, this row
wins.

## Protocol

| Feature | Status | Location | Notes |
|---|---|---|---|
| V2 file lifecycle (`RegisterFilePendingV2` → push → `ActivateFileV2`) | Shipped | [`../protocol/v2-state-machine.md`](../protocol/v2-state-machine.md); [`crates/sum-node/src/ingest_v2.rs`](../../crates/sum-node/src/ingest_v2.rs) | Canonical mainnet write path. |
| V2 resume + abandon | Shipped | [`crates/sum-node/src/ingest_v2.rs`](../../crates/sum-node/src/ingest_v2.rs) `resume`, `abandon` | `abandon` covered by unit tests; no dedicated `tests/e2e_mirror.rs` scenario yet. |
| Public V2 upload + download | Shipped | [`../client/upload-and-download.md`](../client/upload-and-download.md) | |
| Private V2 upload + download (X25519 hybrid, chain-side per-recipient wrapped bundles) | Shipped | [`../security/privacy-audit.md`](../security/privacy-audit.md); [`crates/sum-node/src/download_private.rs`](../../crates/sum-node/src/download_private.rs); [`crates/sum-node/src/ingest_v2.rs`](../../crates/sum-node/src/ingest_v2.rs) | Supersedes the ChaCha20 + OOB-key proposal in [`../archive/SECURITY-ANALYSIS.md`](../archive/SECURITY-ANALYSIS.md). |
| Library interface for ingest and download (SNIP #57 item 1) | Unreleased | [`../client/library.md`](../client/library.md); [`crates/sum-node/src/client.rs`](../../crates/sum-node/src/client.rs) | A path or bytes in; the manifest and merkle root out. Same pipeline, routing and transactions as the CLI. Prepare offline / publish later (item 2) is implemented for Public and Private files, with every transaction signed at publication and an audited recovery for stuck journal records ([`../client/offline.md`](../client/offline.md)); signing at preparation time is not. Batching (item 3) is not implemented; for item 3, packing small files on the client side is documented in [`../client/batching.md`](../client/batching.md). |
| V2 access control: `share`, `revoke`, `update-access` | Shipped | [`crates/sum-node/src/access.rs`](../../crates/sum-node/src/access.rs) | |
| Encryption key registration | Shipped | [`crates/sum-node/src/main.rs`](../../crates/sum-node/src/main.rs) `run_register_encryption_key` | |
| V2 assignment-aware challenge targeting | Shipped in `sum-chain`; gated by `assignment_targeting` | [`../protocol/proof-of-retrievability.md`](../protocol/proof-of-retrievability.md); upstream `sum-chain` issue #97 | Gate value on any given deployment must be read at runtime via `chain_getChainParams`. SNIP does not restate the value as a constant. |
| Post-#62 `AssignmentCoverageV2` epoch fields (`assignment_epochs`, `latest_assignment_epoch`, `reassignment_needed`, `per_epoch`) | Shipped | [`crates/sum-types/src/rpc_types.rs`](../../crates/sum-types/src/rpc_types.rs) `AssignmentCoverageV2`; `AssignmentEpochCoverageV2`; `AssignmentCoverageV2::resolved_latest_epoch` | All four fields deserialize with `#[serde(default)]` for forward compatibility with legacy chain responses. Aggregate `can_activate_now` semantics are unchanged post-#62 (see upstream `storage_metadata.rs:2181-2200`). `sum-node reassign` submits an owner-triggered `ReassignChunksV2` when `reassignment_needed` is true ([`crates/sum-node/src/reassign_v2.rs`](../../crates/sum-node/src/reassign_v2.rs)); archives validate pushes and attest against the latest epoch; owner-side push routing and download routing still use epoch 0. Limitation: `#[serde(default)]` cannot distinguish "field missing" from "field explicitly zero/empty" — malformed partial metadata is silently treated as legacy. |
| Latest-epoch push validation and attestation; epoch watcher; held set rebuilt after restart (archive side, sum-chain #129 P1, P2 in part, P4) | Shipped | [`crates/sum-node/src/push_validator.rs`](../../crates/sum-node/src/push_validator.rs); [`crates/sum-node/src/inbound_v2.rs`](../../crates/sum-node/src/inbound_v2.rs) `latest_assignment_epoch`, `held_from_disk`; [`crates/sum-node/src/epoch_watcher.rs`](../../crates/sum-node/src/epoch_watcher.rs); [`../operator/monitoring.md`](../operator/monitoring.md#assignment-epochs-and-re-attestation) | Attests only chunks on disk (re-fetch, below, can bring them). Owner-side push routing and download routing still use epoch 0. Private chunks pushed by earlier versions are attested again only after a re-push. No claim about how soon coverage returns after a reassignment (P5, unratified). |
| Runtime `R = 0` preflight (fresh ingest + resume) | Shipped | [`crates/sum-node/src/ingest_v2.rs`](../../crates/sum-node/src/ingest_v2.rs) `IngestPipeline::run` / `run_private` / `resume`; [`crates/sum-node/src/main.rs`](../../crates/sum-node/src/main.rs) `run_ingest_v2` / `run_resume_v2` | When `chain_getChainParams.assignment_replication_factor == 0`, no assignment can be built for any chunk. Fresh ingest short-circuits BEFORE `RegisterFilePendingV2` — no chain state created, no fees spent. Resume short-circuits BEFORE any S2/S3 push or S5 activation — the on-chain Pending file is unchanged. |
| V2 re-fetch of newly assigned Public chunks (sum-chain #129 P3, Public files only) | Shipped, off by default (`--refetch-secs`) | [`crates/sum-node/src/refetch_v2.rs`](../../crates/sum-node/src/refetch_v2.rs); [`crates/sum-node/src/refetch_net.rs`](../../crates/sum-node/src/refetch_net.rs); [`../operator/monitoring.md`](../operator/monitoring.md#re-fetch-of-newly-assigned-public-chunks) | Pulls only chunks the latest epoch newly assigns here, from connected and identified archives; verifies them against the manifest and push validation; never deletes. Private files are never re-fetched (pending an authorization policy). No latency claim (P5, unratified). Not exercised by the local-mirror E2E: the synthetic devnet keeps reassignment dormant. |
| Post-S1 pinned empty snapshot recovery | Shipped | [`crates/sum-node/src/ingest_v2.rs`](../../crates/sum-node/src/ingest_v2.rs) `IngestPipeline::run` / `run_private` / `resume` | When `storage_getActiveNodesAtHeight(assignment_height)` returns 0 eligible archives after `filter_active_archives`, the pipeline returns `PendingNeedsAction { suggested: Abandon }` with root and manifest preserved. The pinned assignment height is historical and immutable — subsequent `resume` calls will observe the same empty snapshot. `sum-node reassign` can submit `ReassignChunksV2` if the chain reports `reassignment_needed`, but the owner-side push does not yet route to a later epoch's archives and a pinned empty snapshot leaves no archive to re-fetch from, so abandon remains the complete recovery. |
| Bounded coverage scheduling | **Planned / design-only** | Upstream `sum-chain` issue #81; `sum-chain:docs/specs/snip-assignment-aware-por-scheduling.md` | Separate mechanism from targeting. When it lands, archive-side responder behavior does not change. |
| V1 file lifecycle (legacy `ingest`) | Shipped | [`crates/sum-node/src/main.rs`](../../crates/sum-node/src/main.rs) `run_ingest` | Backwards-compatibility only. New files should register via V2. |
| PoR responder (`PorWorker`) | Shipped | [`crates/sum-node/src/por_worker.rs`](../../crates/sum-node/src/por_worker.rs); [`../protocol/proof-of-retrievability.md`](../protocol/proof-of-retrievability.md) | Protocol-version-agnostic. |
| Storage proof that requires the chunk bytes (byte possession, SNIP #59) | **Planned** (needs a `sum-chain` consensus change; not scheduled) | [`../roadmap/roadmap.md`](../roadmap/roadmap.md#byte-possession-storage-proofs); [`../protocol/proof-of-retrievability.md`](../protocol/proof-of-retrievability.md#what-a-valid-proof-shows) | Today's proof demonstrates knowledge of a chunk's hash and Merkle path, not possession of its bytes. The current protocol keeps it, with that limitation documented. |

## Networking

| Feature | Status | Location | Notes |
|---|---|---|---|
| mDNS (LAN discovery) | Shipped | [`crates/sum-net/src/discovery.rs`](../../crates/sum-net/src/discovery.rs) | Default. `--mdns off` disables it (SNIP #79). |
| Controlled networks: `--mdns`, `--outbound-allow` (SNIP #79) | Unreleased | [`crates/sum-net/src/policy.rs`](../../crates/sum-net/src/policy.rs); [`crates/sum-net/src/gate.rs`](../../crates/sum-net/src/gate.rs); [`../architecture/networking.md`](../architecture/networking.md#controlled-networks) | Off by default. Outbound allow-list enforced at the transport on every dial path (TCP and QUIC), refused addresses kept out of Kademlia and peer stores, direct inbound connections from refused addresses dropped; refusals logged and counted. Application-level routing control, not an OS security boundary. |
| Kademlia DHT + TCP fallback (WAN discovery) | Shipped | [`crates/sum-net/src/swarm.rs`](../../crates/sum-net/src/swarm.rs) | Gated by `--enable-wan`. |
| Circuit Relay v2 server + client, DCUtR | Shipped | [`crates/sum-net/src/nat.rs`](../../crates/sum-net/src/nat.rs) | Server mode gated by `--relay-server` (requires `--enable-wan`). |
| AutoNAT | Not implemented | — | Deferred with DCUtR-lite; may return if operator demand surfaces. |

## Storage + retention

| Feature | Status | Location | Notes |
|---|---|---|---|
| Deterministic chunk assignment (runtime `R`) | Shipped | [`crates/sum-store/src/assignment.rs`](../../crates/sum-store/src/assignment.rs); [`crates/sum-store/src/assignment_v2.rs`](../../crates/sum-store/src/assignment_v2.rs) | `R` is fetched at runtime from `chain_getChainParams.assignment_replication_factor` (`RuntimeChainParams`) and plumbed into every eligibility consumer — upload, MarketSync fetch, GC retained-set, PushValidator, AssignmentAttestor. Effective replication is `min(R, N)` (matches upstream `sum-chain/crates/primitives/src/storage_metadata.rs:299-302`). The dev-fallback constant `DEFAULT_REPLICATION_FACTOR` (formerly `REPLICATION_FACTOR`) is used ONLY in the `NodeProfile::Dev` fallback when the chain-params RPC fails; production hard-fails to avoid a silent divergence. See [`../reference/chain-compat.md`](../reference/chain-compat.md) for the eligibility contract and consumer audit table. |
| Garbage collection (mark-and-sweep with grace period) | Shipped | [`crates/sum-store/src/gc.rs`](../../crates/sum-store/src/gc.rs) | Pauses if L1 unreachable for > 5 min. |
| Health check | Shipped | [`crates/sum-store/src/lib.rs`](../../crates/sum-store/src/lib.rs) `health_check` | |
| Reed-Solomon erasure coding | **Planned** | [`../roadmap/roadmap.md`](../roadmap/roadmap.md) | Was Phase 4 Objective 3; no code today (no `ErasureCoder`, `ShardDescriptor`, or `reed-solomon-erasure` dependency). |

## Security + privacy

| Feature | Status | Location | Notes |
|---|---|---|---|
| Chain-side ACL enforcement | Shipped | [`../security/privacy-audit.md`](../security/privacy-audit.md) rows 8-10 | |
| Forward secrecy on revoke (key rotation) | **Planned** | [`../security/privacy-audit.md`](../security/privacy-audit.md) row 14; [`../roadmap/roadmap.md`](../roadmap/roadmap.md) | `revoke` removes the chain access entry but does not rotate `K_file`. |
| Fail-closed production profile | Shipped | [`crates/sum-node/src/profile.rs`](../../crates/sum-node/src/profile.rs) | |
| Log-privacy guardrail | Shipped | [`scripts/audit-logs.sh`](../../scripts/audit-logs.sh) | Runs on every `make release-check`. |

## Configuration + operator surface

| Feature | Status | Location | Notes |
|---|---|---|---|
| CLI `--chain-id` — live RPC derivation for `register-node` | Shipped | [`crates/sum-node/src/main.rs`](../../crates/sum-node/src/main.rs) `run_register_node` | `chain_id` read from `chain_getChainParams`; ignores `--chain-id` value. |
| CLI `--chain-id` — live RPC derivation for `IngestV2` and `Resume` (production profile) | Shipped | [`crates/sum-node/src/main.rs`](../../crates/sum-node/src/main.rs) `build_v2_ingest_params` | Production profile hard-fails when `chain_getChainParams` fails; dev profile falls back to `--chain-id`. |
| CLI `--chain-id` — live RPC derivation for `register-encryption-key`, `share`, `revoke`, `update-access`, `abandon`, and the listener-side `AssignmentAttestor` | **Planned** | See "Recommended follow-up" in the Phase 2 audit report | Today these code paths consume the CLI value directly. The workspace default is `1337`, which matches the shared devnet / local-mirror (mainnet `chain_id = 1`). Documentation instructs operators to pass `--chain-id 1` for mainnet writes; wire this into runtime like `register-node` already does. |

## Packaging + release

| Feature | Status | Location | Notes |
|---|---|---|---|
| Linux x86_64 prebuilt tarball + install script | Shipped | [`../getting-started/install.md`](../getting-started/install.md) | v0.4.x. |
| Linux aarch64 prebuilt (static musl) + install script selection (SNIP #58) | Unreleased | [`../compatibility/platform-support.md`](../compatibility/platform-support.md); [`../../.github/workflows/release.yml`](../../.github/workflows/release.yml); [`../../scripts/install.sh`](../../scripts/install.sh) | Packaged by the next tagged release from the `aarch64-musl.yml` lane. A run on the target aarch64 hardware is pending. |
| macOS arm64 prebuilt | **Planned** | [`../compatibility/platform-support.md`](../compatibility/platform-support.md) | v0.4.1+. |
| Signed release artifacts (code signing, notarization, PGP-signed SHA256SUMS, Sigstore) | **Planned** | [`../compatibility/platform-support.md`](../compatibility/platform-support.md) "Not planned for v0.4.x" | v0.5.x workstream. |
| Homebrew / winget / scoop / deb / rpm | **Planned** | [`../compatibility/platform-support.md`](../compatibility/platform-support.md) | v0.5.x+ workstream. |

## Testing

| Feature | Status | Notes |
|---|---|---|
| Workspace unit + integration tests | Shipped | Runs under `cargo test --workspace`. |
| WS2b local-mirror E2E (`crates/sum-node/tests/e2e_mirror.rs`) | Shipped | Requires chain compose preset. |
| `abandon` mirror-E2E scenario | **Planned** | `abandon` is unit-tested but has no dedicated `tests/e2e_mirror.rs` scenario. |
| WAN discovery integration test | **Planned** | Requires multi-network setup. |
| Live-validator PoR loop integration test | **Planned** | Requires validators + funded operators. |

## How to update this file

Add a row when you ship a feature. Add a row when you file a
planned-item issue. Do not remove rows silently — status changes
from "Planned" to "Shipped" should stay recorded, and CHANGELOG
carries the historical timing.
