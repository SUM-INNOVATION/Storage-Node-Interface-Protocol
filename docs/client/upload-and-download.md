# Client: upload and download

End-user paths through the SNIP CLI. This document covers what
happens on `ingest-v2`, `download`, `share`, `revoke`, and
`update-access` — the commands a file owner or file reader
actually runs.

The archive operator's counterpart material is in
[`../operator/runbook.md`](../operator/runbook.md). The full CLI
reference is in [`../reference/cli.md`](../reference/cli.md). To run
the same ingest and download from Rust, see
[`library.md`](library.md).

## Prerequisites

- SNIP built or installed — see
  [`../getting-started/install.md`](../getting-started/install.md).
- An Ed25519 seed hex file (32 bytes, `chmod 600`), passed via
  `--key-file` or `SUM_KEY_FILE`. See
  [`key-management.md`](key-management.md).
- The seed's L1 address must have enough Koppa to pay the file's
  `fee_deposit` plus transaction fees.
- For Private files: the owner and each recipient must have already
  called `sum-node register-encryption-key` at least once (registers
  the derived X25519 pubkey on chain so `K_file` can be wrapped for
  them).

## Upload

### Public file

```bash
sum-node --client \
    --key-file /secure/path/owner.seed.hex \
    --rpc-url https://<chain-rpc-host> \
    --chain-id 1 \
    ingest-v2 ./photo.jpg --visibility public
```

The client:

1. Chunks the file locally into 1 MB pieces.
2. Waits until every archive the file would be assigned to is
   identified on the network. If the chain lists fewer eligible
   archives than `R`, or one of them is not reachable within 30 s,
   it stops here: nothing is registered and no fee is spent.
3. Signs and submits `RegisterFilePendingV2`, waits for finality.
4. Reads the active-node snapshot at `assignment_height`.
5. Pushes each chunk to its `R = 3` assigned archives in parallel,
   each push carrying an inline Merkle proof.
6. Pushes the CBOR manifest to each distinct assigned archive.
7. Polls `storage_getAssignmentCoverageV2` until
   `can_activate_now == true`.
8. Signs and submits `ActivateFileV2`, waits for finality.

Stable stdout on success:

```text
merkle_root: 0x<hex>
lifecycle: Active
```

### Private file

```bash
sum-node --client \
    --key-file /secure/path/owner.seed.hex \
    --rpc-url https://<chain-rpc-host> \
    --chain-id 1 \
    ingest-v2 ./diary.txt --visibility private
```

Same pipeline, but with encryption inserted before chunking. The
client generates a fresh `K_file` (ChaCha20-Poly1305 key), encrypts
every chunk + the manifest, and adds one `AccessEntryV2` per
recipient wrapping `K_file` for that recipient's registered X25519
pubkey. The owner is automatically added as a recipient.

Shared Private file:

```bash
sum-node --client \
    --key-file /secure/path/owner.seed.hex \
    --rpc-url https://<chain-rpc-host> \
    --chain-id 1 \
    ingest-v2 ./report.pdf --visibility private \
    --recipient <recipient-l1-address> \
    --recipient <recipient-l1-address>:<expires-at-height>
```

If any recipient has not registered their encryption pubkey on
chain, the command aborts before any state is written.

### Recovery

If `ingest-v2` prints no `lifecycle:` line, the registration did not
finalize during the run; the warning says why. A refusal before it was
sent (step 2 above, for example) left nothing on chain. A registration
that was sent but not confirmed (a finality timeout, a failed status
query, an error from the submission call) can still finalize and leave
the file `Pending`: look the root up with `storage_getFileInfoV2` before
ingesting again, and finish a `Pending` row with `resume` or `abandon`
below. `--exit-status` reports these cases as codes `6`, `7` and `8`,
and with `8` prints the root as `merkle_root:`
([CLI reference](../reference/cli.md#sum-node-ingest-v2)).

If `ingest-v2` prints `lifecycle: Pending` (chunks pushed but
coverage or activation stalled), the file is recoverable. The exit
status is 0 either way, so read the `lifecycle:` line (or pass
`--exit-status` for a code per outcome; see the
[CLI reference](../reference/cli.md#sum-node-ingest-v2)):

- **`sum-node resume <merkle-root-hex> <path>`** — replay only the
  residual portion of the pipeline. Re-chunks `<path>` locally,
  asserts its computed root matches `<merkle-root-hex>`, then
  fills only what's missing. It exits 0 and prints `lifecycle: Active`
  only after `ActivateFileV2` has finalized (or when the file is already
  Active). A file still Pending exits 3 (`lifecycle: Pending`), an
  Abandoned file 4, a root mismatch 5 and any error 1
  ([CLI reference](../reference/cli.md#sum-node-resume)).
- **`sum-node abandon <merkle-root-hex>`** — after
  `activation_grace_blocks` blocks past `created_at`, submit
  `AbandonFileV2` to release the deposit (minus the
  chain-configured `abandonment_fee_percent`).
- **`sum-node reassign <merkle-root-hex> [--dry-run]`** — submit an
  owner-triggered `ReassignChunksV2` for a file this key owns, only
  when `storage_getAssignmentCoverageV2` reports
  `reassignment_needed` and an archive that has left the active set
  holds a chunk of the file under the latest epoch. See
  [Reassignment](#reassignment) below.

`resume` and `abandon` read `chain_id` from the CLI value on the current
release, so pass `--chain-id 1` on mainnet until the runtime fix
lands (see [`../roadmap/roadmap.md`](../roadmap/roadmap.md)).

### Reassignment

`sum-node --key-file <owner.seed.hex> reassign <merkle-root-hex>`:

1. Reads `storage_getFileInfoV2` and refuses unless the file's owner
   is the `--key-file` address. It never signs for another owner's file.
2. Reads the replication factor from `chain_getChainParams`.
3. Reads `storage_getAssignmentCoverageV2` and refuses unless the chain
   reports `reassignment_needed`, so no fee is spent on a transaction the
   executor would refuse.
4. **Selection policy (N2).** The chain accepts a reassignment as soon as
   *any* archive in the latest epoch's snapshot leaves, whether or not it
   held part of this file. The command is stricter: it submits only if an
   archive that has left (`currently_active: false` in the latest
   `per_epoch` entry) is assigned at least one chunk of the file under that
   epoch. Otherwise it prints `no departed assignee; not submitting` and
   exits without building or signing anything.
   - The chain's own `assigned_count` decides when the response carries it.
   - Above 16,384 chunks the chain returns `assigned_count: null`. The
     command then computes the assignment locally, with the chain's scorer
     (`sumchain-wire`), over the archive list of that same latest `per_epoch`
     entry, which is the chain's snapshot at that epoch. Chain-generated
     vectors check this computation on both sides of the cap
     (`crates/sum-store/tests/n2_assignment_vectors.rs`).
5. **Read stability (not an atomic snapshot).** The snapshot, the chunk
   count and the active flags all come from one coverage response. The chain
   offers no coverage query pinned to a height or state root, and the
   response carries no height, block hash or state root. So each attempt
   reads the latest block (`get_latest_block`: height, hash and state root of
   one block), then coverage twice, then the latest block again. It uses the
   response only if both block reads are identical (a new block, or a
   different block at the same height, in between is caught), both coverage
   reads are identical, and the response agrees with itself (the flag is set
   only if some archive in the latest snapshot is inactive). Otherwise it
   tries again, three attempts in all, then refuses.

   This is a stability check, not an atomic snapshot. The node writes some
   state while it is still executing a block, before it stores the block and
   moves its head, so a read can show state from a block in progress while
   both block reads still agree. The chain re-checks its own rule when it
   executes the transaction, so the worst case is one fee for a reassignment
   the chain still accepts, or a skipped one you can re-run.
6. Asks the chain's no-key builder, `storage_buildReassignChunksV2`, for
   the unsigned transaction.
7. Verifies the built bytes before signing: canonical encoding, chain
   id, sender, fee, the exact `ReassignChunksV2 { merkle_root }`
   payload, and agreement of the echoed nonce, fee, sender, chain id and
   signing hash. `ReassignChunksV2` carries no epoch field; the executor
   stamps the new epoch at the current height.
8. Signs with the same owner key and signing path as every other owner
   transaction, submits, and waits for finality. A chain refusal is
   printed with its receipt reason, which carries the refusal code.

`reassign` takes `chain_id` and the fee (`min_fee`) from `chain_getChainParams`; the production profile refuses to fall back to CLI values, and the built transaction must carry exactly that chain id and fee.

`--dry-run` stops after step 7: nothing is signed or sent; it prints the
departed assignee that justified the reassignment. Every refusal or
failure exits non-zero. The command uses no network stack, adds no key,
delegation or background signing, and runs only when invoked. Only the
file's owner can submit; the chain enforces that too.

**Limits in this release.**
- The command submits the chain transaction only. Archives validate pushes
  and attest against the file's latest assignment epoch, and attest their
  held chunks again when it changes. But `ingest`/`resume` still push to,
  and downloads still route to, the archives of the file's original
  assignment snapshot. A newly assigned archive fetches its new chunks of a
  Public file from other archives only if its operator enabled re-fetch
  (`--refetch-secs`, off by default), and never for a Private file. So a
  reassignment does not by itself restore coverage under the new epoch.
- How a newly assigned archive is protected from storage-proof challenges
  before it has fetched its chunks is a separate, unratified protocol
  decision.

## Fee deposit policy

Refs [#56](https://github.com/SUM-INNOVATION/Storage-Node-Interface-Protocol/issues/56).
The fee deposit is the Koppa, in base units (1 Koppa =
1,000,000,000 base units), that `RegisterFilePendingV2` moves from the
owner's balance into the file's fee pool. **The default is 0**, and
SNIP never sets a deposit unless the caller asks for one.

### The knobs

| Surface | Setting | Default |
|---|---|---|
| CLI | `sum-node ingest-v2 --fee-deposit <base units>` | `0` |
| Environment | `SUM_FEE_DEPOSIT` (read by `--fee-deposit`) | unset → `0` |
| Library | `IngestParamsDefaults { fee_deposit, ..Default::default() }` passed to `IngestParams::from_chain_params`, or `IngestParams::fee_deposit` directly | `0` |

The library value applies to every registration the `IngestPipeline`
signs: `ingest`, `ingest_private` and `publish_prepared`
([`library.md`](library.md#fee-deposit), [`offline.md`](offline.md)).
The deposit is fixed at registration: `resume` does not change it, and
a V2 file's pool cannot be topped up later (the chain's
`TopUpFeePool` applies to V1 files only).

### What a deposit does

- **It makes the file a challenge candidate.** The chain challenges
  only Active V2 files with a positive fee pool. A file with a zero
  deposit is never challenged and pays archives nothing.
- **It pays for answered challenges.** Each valid proof pays the
  challenged archive the smaller of the pool and 10 Koppa
  (`CHALLENGE_REWARD`) from the pool. When the pool reaches 0 the file
  is no longer challenged. A deposit therefore funds at most
  `ceil(deposit / 10 Koppa)` answered challenges over the file's life;
  it sets how many answers are paid, not how often the file is
  challenged.
- **A missed challenge does not touch the pool.** The archive is
  slashed 5% of its stake and set to `Slashed`; the pool stays for
  later challenges.
- **It only works where V2 challenges run.** V2 files are challenged
  only on a chain where one of the V2 challenge paths is active:
  assignment targeting (`por_assignment_targeting_enabled_from_height`)
  or the assignment-aware scheduler
  (`assignment_aware_por_scheduler_enabled_from_height`). A node
  reports its activation heights through `chain_getActivationStatus`.
  Where neither is active, a V2 deposit stays locked and pays nothing.

### What a deposit does not buy

- **Proof that the bytes are kept.** A storage proof demonstrates
  knowledge of the chunk's hash and Merkle path, not possession of the
  chunk's bytes
  ([What a valid proof shows](../protocol/proof-of-retrievability.md#what-a-valid-proof-shows)).
  A deposit pays archives for answering challenges; it does not prove
  that they still store the file, and a record of answered challenges
  is not evidence that its bytes exist. For a file whose durability
  matters, keep its source and confirm it is retrievable by
  downloading it.
- **More copies or faster service.** Replication (`R`), assignment,
  activation and downloads are the same at any deposit.
- **Audit after the pool is spent.** Once the pool is drawn down to
  0, the file is no longer challenged.
- **A refund once the file is Active.** No V2 operation returns the
  pool of an Active file; whatever is not paid out to archives stays
  locked. Only a `Pending` file can be abandoned: `sum-node abandon`
  (`AbandonFileV2`), admissible after `activation_grace_blocks` past the
  file's `created_at`, refunds the pool minus the chain's
  `abandonment_fee_percent` (10% by default, so 90% is refunded); the
  retained part is not returned. See [Recovery](#recovery).

### When to set a nonzero deposit

- **Keep the default of 0** for files that do not need durability
  incentives: temporary or re-creatable files, and files kept
  elsewhere.
- **Public files that need durability incentives:** set a nonzero
  deposit, on a chain where V2 challenges run (above). Size it as the
  number of answered challenges you want to fund times 10 Koppa, and
  read the limits above first: the deposit buys challenges and
  payments, not proof of storage, and none of it comes back once the
  file is Active. A pack of small files shares one pool
  ([`batching.md`](batching.md)).
- **Private files: keep the deposit at 0 for now.** An archive answers
  a challenge on a Private chunk only from the leaf and path it recorded
  when it accepted the chunk's push (SNIP `v0.4.0-rc5` and later); a
  Private chunk pushed to an earlier version cannot be answered until
  the owner pushes it again (`sum-node repush`, checked on the archive
  with `sum-node repush-audit`; see
  [`../operator/repush-repair.md`](../operator/repush-repair.md)), and an
  unanswered challenge slashes the archive. This guidance will be
  revisited once the archives that hold Private files run a version
  that records push proofs and older Private chunks have been re-pushed.

## Download

```bash
sum-node --client \
    --key-file /secure/path/reader.seed.hex \
    --rpc-url https://<chain-rpc-host> \
    download <merkle-root-hex> --output ./out.bin --max-concurrent 4
```

The client:

1. Reads the chain row for `<merkle-root-hex>` (`storage_getFileInfoV2`).
2. Routes based on visibility:
   - Public → fetch manifest + chunks unencrypted.
   - Private → resolve the reader's access entry, unwrap the
     `K_file` bundle with the reader's X25519 secret, then fetch
     the encrypted manifest + ciphertext chunks and decrypt.
3. Fans out per-chunk pulls to the chunk's assigned-active archive
   set, bounded by `--max-concurrent`.
4. Verifies each chunk's BLAKE3 hash against the manifest.
5. Rebuilds the Merkle tree from the received chunk hashes and
   confirms it matches the on-chain merkle_root.
6. Writes the reassembled file to `--output`.

`--key-file` is required for Private files (the reader's seed is
needed to derive X25519 for the unwrap). Public files download
without a key.

## Share, revoke, update-access

Owner-only operations that mutate the file's access list on chain.
All three require the owner's key and read `chain_id` from the CLI
value on the current release; pass `--chain-id 1` explicitly on
mainnet.

### Share

```bash
sum-node --key-file /secure/path/owner.seed.hex \
    --rpc-url https://<chain-rpc-host> \
    --chain-id 1 \
    share <merkle-root-hex> \
    --recipient <recipient-l1-address>:<expires-at-height>
```

The owner locally recovers `K_file` from their own access bundle
on chain, wraps it for the new recipient's registered X25519
pubkey, and submits `AddAccessV2`. The chain never sees `K_file`.

Recipients without a registered encryption pubkey cause `share`
to abort BEFORE any transaction is submitted.

### Revoke

```bash
sum-node --key-file /secure/path/owner.seed.hex \
    --rpc-url https://<chain-rpc-host> \
    --chain-id 1 \
    revoke <merkle-root-hex> \
    --recipient <recipient-l1-address>
```

Removes the chain-side access entry. The revoked recipient no
longer appears in the file's access list; archives deny their
subsequent pulls at ACL check. **Does NOT rotate `K_file`.** For
forward secrecy — revoking access to already-cached ciphertext —
revoke and re-ingest under a fresh `K_file`. See row 14 of
[`../security/privacy-audit.md`](../security/privacy-audit.md).

### Update-access

```bash
sum-node --key-file /secure/path/owner.seed.hex \
    --rpc-url https://<chain-rpc-host> \
    --chain-id 1 \
    update-access <merkle-root-hex> \
    --recipient <recipient-l1-address>:<expires-at-height>
```

Updates a recipient's `expires_at` on chain. The encrypted key
bundle is preserved byte-for-byte; only the expiry changes. An
explicit directive is required: `<addr>:<height>` sets, `<addr>:none`
clears. A bare `<addr>` is rejected.

## Cross-references

- Key management: [`key-management.md`](key-management.md).
- Full CLI reference: [`../reference/cli.md`](../reference/cli.md).
- Chain compatibility (which RPC methods this uses):
  [`../reference/rpc-methods.md`](../reference/rpc-methods.md).
- Threat model: [`../security/threat-model.md`](../security/threat-model.md).
- Privacy pinning guardrails: [`../security/privacy-audit.md`](../security/privacy-audit.md).
