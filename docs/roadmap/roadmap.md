# SNIP roadmap

Forward-looking items. Everything here is planned or design-only.
Once an item ships, it moves out of this file and into
[`../status/implementation-status.md`](../status/implementation-status.md)
as a "Shipped" row.

If an item here has an upstream issue, the issue is the authority.
When it has no issue yet, this file names the acceptance criteria
so a future contributor knows what "done" looks like.

## Near-term (candidates for v0.4.1 → v0.4.x)

### Runtime: read `chain_id` from RPC for every V2 tx-signing path

**Motivation**: today several tx-signing paths — `register-encryption-key`,
`share`, `revoke`, `update-access`, `abandon`, the ingest-v2 dev-
fallback branch, and the listener-side `AssignmentAttestor` — read
`chain_id` from the CLI `--chain-id` value. The workspace default
and the shared devnet / local-mirror are both `1337`; mainnet is
`1`. Documentation
instructs mainnet operators to pass `--chain-id 1` on every write
example, but nothing prevents an omission.

**Reference implementation**: `run_register_node` at
[`crates/sum-node/src/main.rs`](../../crates/sum-node/src/main.rs)
already reads `chain_id` live from RPC via `rpc.get_chain_id()`.

**Acceptance criteria**:
- `AssignmentAttestor::new` no longer accepts a `chain_id` parameter;
  it reads `chain_id` from `chain_getChainParams` at construction.
- `run_register_encryption_key`, `run_share`, `run_revoke`,
  `run_update_access`, `run_abandon_v2`, and the dev-fallback
  branch of `build_v2_ingest_params` all read `chain_id` from RPC.
- The comment at `crates/sum-node/src/main.rs:683-686` naming this
  as a W10 placeholder is removed.
- Chain-facing wire fixtures under
  [`crates/sum-node/src/tx_builder.rs`](../../crates/sum-node/src/tx_builder.rs)
  continue to pin the same bytes (any diff is a chain-compat break
  and would land in a separate commit).
- Documentation drops the "add `--chain-id 1` explicitly" callouts;
  the CLI flag is retained but becomes an override, not a required
  input on mainnet.

**Cross-references**: this item is filed only in this roadmap,
per the Phase 2 audit's non-mutation constraint on external issues.
When a maintainer creates the tracking issue, link it here.

### Linux aarch64 prebuilt tarball

Wired, not yet released
([#58](https://github.com/SUM-INNOVATION/Storage-Node-Interface-Protocol/issues/58)):
`release.yml` packages `snip-<tag>-linux-aarch64.tar.gz` from the
native `aarch64-musl.yml` lane (no cross toolchain) and
`scripts/install.sh` selects it. Remaining: the first tagged release
that carries it, and an install and run on the target aarch64
hardware. Promoting aarch64 archive mode still needs one operator's
long-run validation; see
[`../compatibility/platform-support.md`](../compatibility/platform-support.md)
"Promotion criteria."

### macOS arm64 prebuilt tarball

Requires one operator's long-run archive validation on Apple
Silicon. macOS Gatekeeper handling (developer signing / notarization)
is a separate item below.

### `abandon` local-mirror E2E scenario

`abandon` has strong unit coverage under
[`crates/sum-node/src/ingest_v2.rs`](../../crates/sum-node/src/ingest_v2.rs)
(`abandon_wrong_lifecycle_returns_not_admissible`,
`abandon_at_grace_boundary`, `abandon_just_past_grace_finalizes`,
etc.) but no dedicated scenario in
[`crates/sum-node/tests/e2e_mirror.rs`](../../crates/sum-node/tests/e2e_mirror.rs).
Add one that lands the file in `Pending`, waits past
`activation_grace_blocks`, and confirms the abandon lifecycle
against the running mirror.

### Chain-side `ReassignChunksV2` support (post-#62 epoch recovery)

Upstream `sum-chain` issue #62 introduces per-epoch reassignment
metadata (`assignment_epochs`, `latest_assignment_epoch`,
`reassignment_needed`, `per_epoch`). SNIP now reads these fields
for observability only via `AssignmentCoverageV2` and
`AssignmentEpochCoverageV2` at
[`crates/sum-types/src/rpc_types.rs`](../../crates/sum-types/src/rpc_types.rs).
`sum-node reassign` submits an owner-triggered `ReassignChunksV2`
when the chain reports `reassignment_needed` and an archive that has left
the active set holds a chunk of the file under the latest epoch. It uses
the chain's no-key builder and the owner's existing key; see
[`../client/upload-and-download.md`](../client/upload-and-download.md#reassignment).
Archives validate pushes and attest against the latest epoch, rebuild
their held set from disk after a restart, and attest again when a held
file's epoch changes. The owner-side push (`ingest`/`resume`) and download
routing still use the original snapshot. Newly assigned archives
re-fetch Public chunks from other archives only when re-fetch is enabled
(`--refetch-secs`, off by default), and a pinned empty snapshot leaves
nothing to re-fetch from, so abandon remains the only complete recovery
from a pinned empty assignment snapshot.

**Acceptance criteria** (remaining):
- ~~New CLI subcommand that submits `ReassignChunksV2`~~ (done:
  `sum-node reassign`; the operation carries no epoch field, and the
  executor stamps the new epoch).
- ~~Archive-side push validation and attestation against the latest
  assignment epoch; re-attestation when it changes; held set rebuilt
  after a restart~~ (done).
- ~~Re-fetch of newly assigned Public chunks by the new assignee~~ (done,
  off by default: `--refetch-secs`). Private re-fetch awaits an
  authorization policy.
- Owner-side push routing and download routing against the latest
  assignment epoch.
- End-to-end mirror scenario that lands a file with epoch-0
  empty-snapshot, calls the new path, and confirms the file
  activates against a fresh epoch snapshot.
- Documentation update to the "Post-S1 pinned empty snapshot
  recovery" row in
  [`../status/implementation-status.md`](../status/implementation-status.md)
  so the recovery path is no longer marked "external-only".

## Medium-term (candidates for v0.4.2+ / v0.5.x)

### Forward secrecy on revoke — `K_file` rotation

`revoke` today removes the chain access entry but does not rotate
`K_file`. A revoked recipient who cached the ciphertext and their
old bundle can still decrypt past content. Row 14 of
[`../security/privacy-audit.md`](../security/privacy-audit.md)
documents this. Rotation would either re-ingest the file under a
fresh `K_file` (owner-driven), or add a chain-side rotation
primitive that superseded the wrapped bundle. Both are protocol
design decisions.

### Bounded coverage scheduling on the chain

Tracked upstream as `sum-chain` issue #81; specification at
`sum-chain:docs/specs/snip-assignment-aware-por-scheduling.md`.
When it lands, SNIP's responder does not change; the observable
challenge distribution over time does. See
[`../protocol/proof-of-retrievability.md`](../protocol/proof-of-retrievability.md)
for the distinction between targeting and scheduling.

### Reed-Solomon erasure coding

Replace 3× chunk replication with `k=4` data + `m=2` parity coding.
Storage overhead drops from ~3× to ~1.5×. Requires chain-side
challenge granularity change from chunks to shards; the plan lives
in [`../archive/PHASE4-EXECUTION-PLAN.md`](../archive/PHASE4-EXECUTION-PLAN.md)
"Objective 3." Not started; no `ErasureCoder`, `ShardDescriptor`,
or `reed-solomon-erasure` dependency in the tree today.

### Lightweight-swarm client mode

`--client` today exits after upload and skips the serve loop, but
still spins up a full libp2p swarm with gossipsub subscriptions
and a listening socket. A true outbound-only mode would skip the
listen socket and gossipsub subscriptions entirely — see
[`../archive/CLIENT-MODE-GAP.md`](../archive/CLIENT-MODE-GAP.md)
"Phase 3."

### AutoNAT / DCUtR-lite

Deferred with the initial WAN work. May return if operator demand
around NAT-heavy peer topologies surfaces.

## Longer-term (v0.5.x+)

### Signed release artifacts

Code signing for macOS (Developer ID + notarization), signed
`SHA256SUMS` (minisign or PGP), Sigstore attestations. Deferred
per [`../compatibility/platform-support.md`](../compatibility/platform-support.md)
"Not planned for v0.4.x."

### Packaging beyond raw tarballs

Homebrew, winget, scoop, deb / rpm. Requires the signing
workstream to land first.

### Native Windows archive support

Explicitly deferred; see the same "Not planned for v0.4.x" section
of the compatibility doc. WSL2 remains the documented Windows
client path.

## V2 storage protocol (chain changes; not scheduled)

### Byte-possession storage proofs

Tracked in
[#59](https://github.com/SUM-INNOVATION/Storage-Node-Interface-Protocol/issues/59).
Today's storage proof demonstrates knowledge of a chunk's hash and
Merkle path, not possession of its bytes; the current protocol keeps
it, with the limitation documented in
[`../protocol/proof-of-retrievability.md`](../protocol/proof-of-retrievability.md#what-a-valid-proof-shows).
This item replaces it with a proof that requires the chunk bytes. It
needs a `sum-chain` consensus change (a new proof operation behind an
activation height) and a matching SNIP responder. No mechanism has
been chosen and no date is set.

**Acceptance criteria.** Each criterion names the evidence that shows
it is met.

1. **The proof requires the bytes.** The verified statement depends on
   content of the challenged chunk selected by challenge randomness,
   and binds it to the chunk's registered commitment, so it cannot be
   computed from the file's hashes and Merkle paths alone. Evidence:
   chain-side tests in which an answer built from every chunk hash and
   path of the file, without the bytes, is rejected, for a Public file,
   a Private file and a one-chunk file.
2. **Freshness.** Each challenge's randomness is not known before the
   block that emits the challenge, and an answer is valid only for the
   challenge it names, within that challenge's response window. The
   chosen randomness source and how far a block producer can influence
   it are documented. Evidence: a test that resubmits an earlier valid
   answer for the same chunk against a later challenge and is rejected,
   and a test that an answer after the window is rejected.
3. **Bound for partial holding.** A stated upper bound on the chance
   that an archive holding only a fraction of a chunk passes one
   challenge (for example `ρ^k` for `k` sampled pieces), with its
   parameters committed in the chain's consensus configuration.
   Evidence: a seeded statistical test at held fractions of 0.5 and 0.9
   over at least 1,000 challenges each, whose pass rate is consistent
   with the bound.
4. **Verifier cost.** Measured on validator-class hardware: one proof
   transaction fits the chain's transaction size limit with margin;
   the answers to the largest number of challenges the chain can emit
   in one interval fit in one block under `max_block_bytes`; worst-case
   verification time per proof and per block is published. Evidence:
   a benchmark report with the figures and the hardware.
5. **Prover cost.** SNIP builds an answer for a Public and a Private
   chunk, cold and warm, at a 99th-percentile latency under 10% of the
   response window on the reference archive hardware. Evidence: a
   benchmark report.
6. **Refusal and success, end to end.** On a local-mirror devnet with
   the new activation height set at genesis: archives that hold the
   bytes answer and are paid, for Public and Private files; an archive
   that holds only the file's hashes and paths, without the bytes,
   fails its challenge and is slashed; a file with a zero deposit is
   never challenged. Evidence: a CI or recorded mirror run with these
   outcomes asserted.
7. **Conformance and negative vectors.** Proof construction and
   verification vectors generated with an independent implementation
   of the hash, checked by both the `sum-chain` verifier and the SNIP
   prover, covering every chunk-length edge case (one byte, sizes
   around each piece boundary, a full 1 MiB chunk, the last partial
   chunk, a Private ciphertext chunk). Negative vectors: forged,
   missing, extra or reordered pieces, wrong lengths and out-of-range
   indices, all rejected.
8. **Private files without keys.** An archive proves over the
   ciphertext it stores, without the file key. The documentation
   states what each answer publishes on chain (for example, how many
   bytes of Public plaintext or Private ciphertext), and that exposure
   is accepted or bounded before activation.
9. **Compatibility and migration.** The new proof is a new operation
   appended to the operation enums, so existing variant indices and
   `SubmitStorageProof` stay decodable. Challenges emitted before the
   activation height keep the current rule until they expire; those
   emitted at or after it accept only the new proof. Either no
   existing file needs re-registration, or the migration for existing
   files is specified. The new `sumchain-wire` release is pinned by
   SNIP and recorded in
   [`../reference/chain-compat.md`](../reference/chain-compat.md).
   Archives able to answer the new proof are released and running on
   the assigned archives, and existing Private chunks re-pushed
   (`sum-node repush`, checked with `repush-audit`), before the
   activation height.
10. **Activation and governance.** The activation height is an
    `Option<u64>` that defaults to none (dormant), appended to the
    chain's activation list, and readable from the chain's activation
    status. It is set through the chain's process for consensus
    changes, with all validators upgraded in one window, and only after
    criteria 1 to 9 are met and an independent cryptographic review of
    the verifier is complete.
11. **Documentation.**
    [`../protocol/proof-of-retrievability.md`](../protocol/proof-of-retrievability.md)
    states what the new proof shows and does not, and the client and
    operator guides are updated.

**Not in scope.** Proving that `R` distinct copies exist, and
preventing an archive from fetching the bytes from another holder
within the response window. Both remain limitations after this item.

## How to add to this file

- If the item has an upstream issue, link it in the first
  paragraph.
- If it has none, name the acceptance criteria in a
  sub-list so a future implementer knows what "done" looks like.
- Once shipped: move the row to
  [`../status/implementation-status.md`](../status/implementation-status.md)
  as a "Shipped" line and remove it from here. CHANGELOG carries
  the timing.
