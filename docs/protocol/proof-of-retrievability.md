# Proof of Retrievability (PoR)

The SUM Chain periodically challenges a storage archive to produce a
Merkle proof for a specific chunk of a specific file; failure to
submit a valid proof within a bounded window slashes the archive's
stake. A valid proof demonstrates knowledge of the chunk's hash and
Merkle path, not possession of the chunk's bytes: see
[What a valid proof shows](#what-a-valid-proof-shows) for what that
means for durability. This document is the authoritative source of
truth for how challenge targeting, challenge scheduling, and the
SNIP-side responder work today.

> **A note on terminology.** Some upstream `sum-chain` issues use the
> phrase *"Proof-of-Retention"* in their titles. SNIP itself uses
> *"Proof of Retrievability"* (abbreviated **PoR**) throughout — the
> chain-side function is `SubmitStorageProof`, and the property the
> mechanism aims at is that the archive can retrieve the requested
> chunk on demand, not simply that it stored the chunk once. The
> current proof does not establish that property on its own (see
> [What a valid proof shows](#what-a-valid-proof-shows)). Upstream
> titles are preserved verbatim when cited; SNIP prose consistently
> uses "Proof of Retrievability" / "PoR".

## Two mechanisms, one system

PoR has two orthogonal parts. Confusing them has produced concrete
documentation drift in the past; keep them separate.

| Mechanism | What it decides | Status |
|---|---|---|
| **Challenge targeting** | For a given challenge, *which archive* is asked to prove *which chunk* of *which file* | Implemented in `sum-chain` (see `sum-chain` issue #97). Gated by a `chain_getChainParams` feature flag — verify at runtime. |
| **Bounded coverage scheduling** | Over time, *how often* each chunk of each funded file is challenged, so every chunk gets audited within a bounded window | Design-only. Tracked upstream as `sum-chain` issue #81; specification in `sum-chain:docs/specs/snip-assignment-aware-por-scheduling.md`. |

Targeting answers "*given* a challenge, who is it for?" Scheduling
answers "*when* does the next challenge fire, and against what?"
These are separate axes of the design. A change to one does not
imply a change to the other.

## V2 assignment-aware challenge targeting (`sum-chain` issue #97)

**Status**: implemented in `sum-chain`; gated by a
`chain_getChainParams` feature flag (**`assignment_targeting`**)
whose current value on any given deployment must be read at runtime
via `chain_getChainParams`. Do not assume the gate is on or off in
prose; document behavior for both cases.

**Chain-side entry points** (external repository; cited by symbol
rather than line number so minor code movement does not break the
reference):

- `generate_challenge` — challenge generator run by `execute_block`
  every `CHALLENGE_INTERVAL_BLOCKS` — `sum-chain:crates/state/src/storage_metadata.rs`.
- `funded_active_v2_candidates()` — helper that returns the V2
  funded-and-active candidate set consulted by `generate_challenge`
  when the gate is on — `sum-chain:crates/state/src/storage_metadata.rs`.
- Assignment-targeting test coverage —
  `sum-chain:crates/state/tests/por_assignment_targeting.rs`.

**Cross-repository evidence.** The line ranges and behavior of these
functions are taken from the SNIP-side issue #31 report, which cites
the `sum-chain` source at the pinned commit recorded in
[`../reference/chain-compat.md`](../reference/chain-compat.md)
"Pinned chain version." SNIP does not independently verify against
`sum-chain` source at the time this document was written; the pinned
chain commit is the load-bearing reference.

### When `assignment_targeting` is enabled

- The challenge generator restricts eligibility to V2 files with a
  positive `fee_deposit` and a non-empty active-accepting archive
  set (`funded_active_v2_candidates()`).
- The seed selects a file and a chunk index.
- The `target_node` is drawn from **that chunk's assigned-active
  archive set** — not from the full pool of active archives.
- Archives never assigned to the chunk are not challenged for it.

### When `assignment_targeting` is disabled

- The generator falls back to the pre-#97 selection, which draws only
  from funded **V1** files: no V2 file is challenged on this path,
  whatever its fee deposit (`generate_challenge_with_targets` in
  `sum-chain:crates/state/src/storage_metadata.rs`). The target is
  drawn uniformly from all active archives, regardless of assignment.
- Consequence for archives: an active archive may be challenged for a
  chunk of a V1 file it was never assigned to hold. To answer the challenge in
  time, the archive would need to fetch the chunk from a peer (via
  the discovery mechanisms described in
  [`../architecture/networking.md`](../architecture/networking.md))
  and submit a valid Merkle proof within `CHALLENGE_TTL_BLOCKS`.

### V1 legacy path

Files registered on the V1 path (`sum-node --client ingest`,
without the `V2` suffix) are challenged only through the pre-#97
selection, that is, while the V2 challenge paths are off; at or above
the assignment-targeting gate the generator draws only from V2 files.
This path exists for backwards
compatibility with V1 files that predate chain-plan v3.2 and is not
the mainnet write path today.

## Bounded coverage scheduling (`sum-chain` issue #81) — planned

**Status**: design-only. Specified in
`sum-chain:docs/specs/snip-assignment-aware-por-scheduling.md`.

Targeting decides *who* is challenged when a challenge fires.
Scheduling would additionally guarantee that *every chunk of every
funded file* is challenged within a bounded window — closing the gap
where a large file with many chunks could go uncontested for long
stretches purely by seed luck. The scheduler is a policy that would
run above the challenge generator; it is a separate mechanism from
`assignment_targeting`.

SNIP does not implement or emulate a bounded coverage scheduler on
the archive side. When `sum-chain` #81 lands, archives will observe
a different distribution of challenges over time — the on-wire
`SubmitStorageProof` shape and the SNIP-side responder do not
change.

## Responder side (SNIP)

SNIP archives learn about challenges targeting them via the
[`PorWorker`](../../crates/sum-node/src/por_worker.rs) background
task, which polls `storage_getActiveChallenges` on the configured
poll interval. When a challenge fires:

1. `PorWorker` receives the pending challenge from RPC (challenge
   ID, `merkle_root`, `chunk_index`, `expires_at_height`).
2. It looks up the chunk locally, obtains its BLAKE3 Merkle proof
   (from the file's manifest, or from the proof recorded when the
   chunk was pushed; see below), and constructs a
   `SubmitStorageProof` transaction via
   [`tx_builder`](../../crates/sum-node/src/tx_builder.rs).
3. The transaction is signed with the archive's Ed25519 seed and
   submitted through the RPC layer.
4. The chain-side `execute_submit_proof` validates that
   `challenge.target_node == sender`, that the current height is
   less than or equal to `expires_at_height`, and that the Merkle
   proof reconstructs the file's on-chain `merkle_root`. On success
   the challenge is cleared and the archive earns the payout from
   the file's `fee_pool`; on failure or expiry, the chain's
   `process_expired_challenges` slashes a percentage of the
   archive's stake and flips its `NodeStatus` to `Slashed`.

The same `PorWorker` and `tx_builder` machinery handles every
challenge, whatever the state of the `assignment_targeting` gate. The
gate governs *which* archives receive challenges, not how those
archives respond. Where the proof comes from depends on what the
archive holds for the file:

- **The file's Public manifest** (V1 files, and Public V2 files): the
  responder finds the chunk through the manifest, reads it, and
  rebuilds the Merkle path from the manifest's chunk hashes.
- **No Public manifest** (Private V2 files, whose manifest the archive
  stores encrypted and cannot read; also a Public V2 file whose
  manifest has not reached the archive): the responder answers with
  the leaf and Merkle path that arrived with the chunk's V2 Push. When
  an archive accepts a V2 Push, for either visibility, it records the
  verified leaf and path in `manifests/<hex_root>.v2_proofs` (one
  `<chunk_index> <leaf> <path>` line per chunk, synced, with the
  file's directory entry, before the PushAck; a push whose record
  cannot be made durable is refused). At
  challenge time the responder finds the chunk through its held-index
  record (`<hex_root>.v2_held`) and sends the recorded leaf and path
  only if the chunk is on disk and its BLAKE3 hash equals the recorded
  leaf.

No proof is sent for a chunk the archive does not hold. For a file
without a Public manifest here, none is sent either when the chunk has
no recorded leaf and path, or when its bytes do not hash to the
recorded leaf. Chunks pushed to an archive running a version that did
not record leaf and path have none: a challenge on such a Private
chunk is logged (`failed to respond to challenge`, with a
`not answering: …` reason) and not answered, until the same chunk is
pushed to the archive again, which records them: the owner's
`sum-node repush` does that for a whole file, and `sum-node
repush-audit` on the archive checks the result (see
[`../operator/repush-repair.md`](../operator/repush-repair.md)). Public
files are answered from the manifest as before.

Operational tuning surface — CLI: `--por-poll-secs` (default 10 s;
env `SUM_POR_INTERVAL`). See [`../reference/cli.md`](../reference/cli.md).

## What a valid proof shows

**Limitation of the current protocol
([#59](https://github.com/SUM-INNOVATION/Storage-Node-Interface-Protocol/issues/59)).**
A storage proof demonstrates knowledge of the challenged chunk's hash
and its Merkle path. It does not demonstrate possession of the chunk's
bytes.

**What the chain checks.** `SubmitStorageProof` carries
`challenge_id`, `merkle_root`, `chunk_index`, `chunk_hash` and
`merkle_path` (built by `build_submit_proof_tx` in
[`tx_builder`](../../crates/sum-node/src/tx_builder.rs)). The chain's
`execute_submit_proof` (`sum-chain:crates/state/src/storage_metadata.rs`)
checks that the sender is the challenge's target, that the challenge
has not expired, that the root and index are the challenged ones, that
the path has the length the file's chunk count requires, and that
`chunk_hash` and `merkle_path` hash up to the registered `merkle_root`
at `chunk_index` (for a one-chunk file, that `chunk_hash` equals the
root). No chunk bytes reach the chain.

**What a valid proof shows:** that, before the deadline, the target
archive's key signed a chunk hash and a path that lead to the file's
registered root at the challenged position.

**What it does not show:**
- that the archive, or anyone, holds the chunk's bytes when it
  answers. A chunk's hash and path are fixed when the file is
  registered, and producing them does not require the bytes;
- that more than one copy of the chunk exists;
- anything about a file the chain no longer challenges: only Active
  files with a positive fee pool are challenged, and each answered
  challenge draws on that pool (see
  [Fee deposit policy](../client/upload-and-download.md#fee-deposit-policy)).

**Consequence for durability.** The reward and the slash hold an
archive to answering its challenges on time. They do not make keeping
the bytes the only way to be paid or to avoid a slash, so a record of
answered challenges is evidence that a file's archives are live and
answering, not evidence that its bytes still exist. Durability today
rests on archives running SNIP's storage and responder as published,
on replication across each chunk's `R` assigned archives, and on the
checks below, not on the proof itself.

**Current mitigations.**
- **The published responder answers only from bytes it holds.**
  [`build_answer`](../../crates/sum-node/src/por_worker.rs) reads the
  challenged chunk from the local store and sends nothing if it is
  missing or unreadable. From a Public manifest, the submitted hash is
  computed from the bytes read, so a corrupted chunk gives an answer
  the chain rejects; from a recorded push proof
  (`answer_from_pushed_proof`), it answers only if the stored bytes
  hash to the recorded leaf. On an archive running this responder, a
  lost or corrupted chunk therefore ends in a missed challenge and a
  slash: PoR detects accidental loss there. It does not detect an
  archive whose software answers without the bytes.
- **Archives can check themselves.** `sum-node repush-audit`
  ([`../operator/repush-repair.md`](../operator/repush-repair.md);
  [`crates/sum-node/src/repair_audit.rs`](../../crates/sum-node/src/repair_audit.rs))
  builds, read-only, the answer the responder would send for every
  chunk the latest epoch assigns the archive, for an explicit
  inventory, and checks it with the chain's verifier. The answer is
  built from the stored bytes, so a missing or altered chunk fails.
- **Integrity at push and download.** An archive verifies every pushed
  chunk against its Merkle proof before storing or attesting it
  ([`crates/sum-node/src/push_validator.rs`](../../crates/sum-node/src/push_validator.rs)),
  and `sum-node download` checks every chunk it receives against its
  content identifier ([`crates/sum-node/src/download.rs`](../../crates/sum-node/src/download.rs)).
  A download is an end-to-end check that a file is still retrievable;
  it is the check an owner can run for a file whose durability
  matters.
- **Chain-side rules.** Only the challenge's target can answer, within
  the deadline; a missed challenge slashes 5% of the target's stake
  and sets it to `Slashed`; with assignment targeting on, challenges
  go only to archives assigned the chunk.
- **Owner practice.** Keep the source of any file whose durability
  matters: it is also what `sum-node repush` needs to repair a file's
  archives.

A proof that requires the chunk bytes is a planned V2 change; its
acceptance criteria are in
[`../roadmap/roadmap.md`](../roadmap/roadmap.md#byte-possession-storage-proofs).

## Operator implications

Provisioning an archive depends on the current gate state on the
chain the archive is joining. Both behaviors are supported by SNIP;
the difference lies in what workload the archive must handle.

- **Gate on (assignment-targeting active).** An archive is asked to
  prove only chunks it was deterministically assigned to hold. Disk
  provisioning maps to the assignment algorithm's expected footprint
  for the archive's L1 address at the current active-node count.
  Off-assignment chunks are not challenged for this archive.
- **Gate off (uniform targeting).** An archive may be asked to prove
  any chunk of any funded V1 file; V2 files are not challenged on this
  path. The archive
  must be able to fetch an unassigned chunk from a peer and submit a
  valid Merkle proof within `CHALLENGE_TTL_BLOCKS` blocks, or accept
  the slash. Disk provisioning for the assigned set remains the
  same; incremental network + peer-discovery reliability becomes
  load-bearing.

An operator MUST verify the gate at runtime via
`chain_getChainParams` — the mainnet `assignment_targeting` value is
not restated as a fixed constant in SNIP documentation because that
value is a property of the chain deployment, not of SNIP itself. See
[`../reference/chain-compat.md`](../reference/chain-compat.md)
"Pinned chain version" for how the chain-facing feature-gate
surface is discovered.

## Cross-references

- Feature-gate table: [`../architecture/chain-integration.md`](../architecture/chain-integration.md).
- Current-day feature status: [`../status/implementation-status.md`](../status/implementation-status.md).
- Wire fixtures + RPC contract tests SNIP pins for the surface it
  interacts with: [`../reference/chain-compat.md`](../reference/chain-compat.md).
- V2 file lifecycle SNIP submits before PoR becomes eligible:
  [`v2-state-machine.md`](v2-state-machine.md).
- Upstream open items:
  [`sum-chain` issue #81](https://github.com/SUM-INNOVATION/sum-chain/issues/81)
  (bounded coverage scheduling — planned),
  [`sum-chain` issue #97](https://github.com/SUM-INNOVATION/sum-chain/issues/97)
  (assignment-aware challenge targeting — shipped, gated).
