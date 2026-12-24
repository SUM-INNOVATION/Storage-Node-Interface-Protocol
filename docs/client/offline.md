# Client: prepare offline, publish later

A file can be prepared on one machine, with no network and no secret
key, and published later, on that machine or another. Publication can
stop at any point (a crash, a kill, a lost connection) and be started
again with the same call. It resumes from the chain's state and never
pays for a transaction twice. This is SNIP #57 item 2, for Public and
Private files. The library surface it extends is in
[`library.md`](library.md); the commands are `sum-node prepare-offline`,
`publish` and `publish-recover` ([`cli.md`](../reference/cli.md)).

**Signing policy.** Transactions are signed at publication, with the
nonce the chain assigns then. Preparation signs nothing and holds no
signing key. Publication needs the owner's key online.

## Prepare a Public file

```rust
use sum_node::client::{IngestInput, prepare_offline};

let prepared = prepare_offline(
    IngestInput::Bytes { file_name: "episode-0017.bin", data: &episode },
    &out_dir.join("episode-0017"),
)?;
let root = prepared.merkle_root(); // known before anything is sent
```

`prepare_offline` (or `PreparedPublic::create_from_file` /
`create_from_bytes`, or `sum-node prepare-offline <file> --out <dir>`)
chunks the input and writes a new directory:

| File | Contents |
|---|---|
| `prepared.json` | Format, version, file name, merkle root, file hash, size, chunk count, and the BLAKE3 of `manifest.cbor`. |
| `manifest.cbor` | The manifest, exactly as it is pushed to archives. |
| `payload/<file_name>` | A copy of the input. |

- **Deterministic.** The same contents and file name give byte-identical
  files and the same merkle root, on any machine. A preparation can be
  checked by preparing again and comparing. The root depends only on the
  contents; the file name is part of the manifest.
- **Atomic.** The directory is written under a temporary name next to the
  target and renamed into place once every file is synced, so an
  interrupted preparation leaves no partial directory (at most a
  `.sum-prepare-*` staging directory beside it). Preparing into a
  directory that already holds the same preparation returns it unchanged;
  a different one is refused.
- **No key.** The directory holds no secret and can be copied or moved as
  a whole. Empty input is refused.

`PreparedPublic::open(dir)` checks a directory: the descriptor, the
manifest, and the payload, which is chunked again and must give the
manifest byte for byte.

## Prepare a Private file

A Private file's merkle root is the root of its ciphertext under a fresh
file key (`K_file`), so it exists only once the file is encrypted.
Preparation therefore encrypts:

```rust
use sum_node::client::{IngestInput, PrivateIngestSpec, PrivateRecipient, prepare_offline_private};

let spec = PrivateIngestSpec {
    owner_l1_address,       // the account that will publish
    owner_x25519_pubkey,    // its registered encryption key
    recipients: vec![PrivateRecipient { l1_address, x25519_pubkey, expires_at: None }],
};
let prepared = prepare_offline_private(IngestInput::Path(&clip), &spec, &dir)?;
```

or `sum-node prepare-offline <file> --out <dir> --visibility private
[--owner <address>:<x25519 key>] [--recipient <address>:<x25519 key>[:<expires_at>]]...`
(without `--owner`, the owner is the `--key-file` account, of which only
the public keys are used). Only public keys are needed:

| File | Contents |
|---|---|
| `prepared.json` | Format, version, root, plaintext and stored sizes, chunk count, the BLAKE3 of `manifest.enc`, the owner, the access list (each address with its X25519 public key, its expiry and `K_file` wrapped to it), and a seal. |
| `ciphertext.bin` | The ciphertext chunks, exactly as they are pushed. |
| `manifest.enc` | The manifest, encrypted under `K_file`, exactly as it is pushed. |

- **No secret and no plaintext at rest.** `K_file` is generated, used and
  zeroized during preparation and never written; only the 80-byte
  wrapped bundles, the same values the registration carries on chain,
  are kept. No plaintext is written (a `Bytes` input is encrypted from
  memory, a `Path` input is read in place), and the file name and the
  plaintext hashes are only inside `manifest.enc`. Every file is mode
  0600 in a mode-0700 directory.
- **Atomic,** as for Public files.
- **Never reused.** Each preparation uses a fresh `K_file`, so the same
  input gives a different root every time, and preparing into a
  directory that already holds a preparation is refused. The owner may
  not also be a recipient, and no recipient may appear twice.
- **Sealed.** The seal is a keyed BLAKE3 of `prepared.json` under a key
  derived from `K_file`. `PreparedPrivate::open(dir)` needs no key and
  checks everything the files determine (the descriptor's form, the access
  list, the sizes, the BLAKE3 of `manifest.enc`, and the ciphertext,
  chunked again to the recorded root). At publication, the owner's key
  opens the owner's bundle, the seal is checked (a changed access list,
  expiry or size is refused), and the decrypted manifest must describe
  the ciphertext chunk for chunk; then `K_file` is zeroized again.

## Publish

```rust
let outcome = pipeline.publish_prepared(&dir).await;
```

or `sum-node --key-file <owner key> publish <dir>`. `pipeline` is an
`IngestPipeline` built as in [`library.md`](library.md), with the owner's
key for a Private directory. `publish_prepared` checks the directory,
reads the chain, and continues from where the chain stands:

| Chain state for the root | What it does | Outcome |
|---|---|---|
| Not registered | Registers (a Private file with the prepared access list), pushes every chunk and the manifest (the encrypted one for a Private file), waits for coverage, activates. | `Activated` |
| Pending, this account's, same visibility | Pushes only the chunks the chain reports missing, then the manifest, waits for coverage, activates. If every chunk is already covered, it pushes the manifest first and then activates. A Private file is pushed from the stored ciphertext. | `ResumedActivated` |
| Active | Nothing. | `ActivatedOnChain` |
| Abandoned | Nothing. | `AbandonedOnChain` |
| Another account's, or the other visibility | Nothing. | `Failed` |

A Private directory published by any account but its owner, or changed
after preparation, is refused before anything is read from or sent to
the chain. Any other outcome (`PendingNeedsAction`, or `Failed` with a
registration that may still finalize) is finished by calling
`publish_prepared` again on the same directory.

### Transactions are recorded before they are sent

Each transaction is signed at publish time with the account's current
nonce, then written to the directory's journal (`journal/register.json`,
`journal/activate.json`) and synced **before** it is broadcast. A later
call that finds a record asks the chain for that transaction's status
instead of signing a new one:

| Status of the recorded transaction | What publish does |
|---|---|
| `Finalized` | Uses it and continues. |
| `Pending`, `Included` | Waits for it. Sends nothing. |
| `Unknown` | Sends the same recorded bytes again (the earlier call may have stopped before they reached the node), then waits. Same nonce, so it executes at most once. |
| `Dropped` | If the account's nonce is still the recorded one, sets the record aside (with an audited record, as below) and signs one new transaction **at that same nonce**, so at most one of the two can execute. Otherwise it stops. |
| `Failed` | Stops and reports it: a new transaction would pay another fee. See [Recovering a stuck record](#recovering-a-stuck-record). |

So a registration or an activation is never signed again while an
earlier one could still execute: no duplicate registration, and no fee
charged twice. A record is used only by the account that signed it, on
the same chain, for the same root. A record file is created with a link
that never replaces an existing one, so two publications of one
directory at once cannot both send a registration.

The per-file cost is unchanged ([`batching.md`](batching.md)): one
`RegisterFilePendingV2` and one `ActivateFileV2` at `min_fee` each, plus
the deposit.

## Recovering a stuck record

Publication stops at a recorded transaction that `Failed`, and keeps
re-sending one the chain reports `Unknown`. To continue past such a
record, the operator runs the audited recovery:

```text
sum-node --key-file <owner key> publish-recover <dir> --kind register|activate [--witness <tx hash>]
```

(`IngestPipeline::recover_prepared` in the library). It reads the chain,
sends nothing, and allows a new signature only when the recorded
transaction's outcome is definitive or the chain's rules prevent it from
executing later. **A lookup that does not find the transaction is never
enough on its own.**

What it relies on, from the chain:

- A transaction executes only at the sender's next nonce, and the nonce
  only grows: once a finalized block has moved the account past nonce
  `n`, no transaction at `n` can ever execute.
- `Unknown` is the answer both for a transaction the node never saw and
  for one its mempool evicted (`Dropped` is not emitted), so it proves
  nothing.
- `Failed` is a receipt in a block, final once the block is at or below
  the finalized height.
- A failure before execution (bad nonce, insufficient balance, fee too
  low, a protocol gate) charges no fee and leaves the nonce unused, and
  the mempool admits a transaction by hash alone, so such a
  transaction's bytes can be sent again and still execute. A storage
  operation that fails its validity checks has paid its fee and used its
  nonce.
- Transactions have no expiry.

The rules, for the recorded transaction `T` at nonce `n`:

| Evidence | Verdict |
|---|---|
| `T` is `Finalized` | **adopted**: it succeeded. Nothing is set aside; `publish` uses it. |
| `T` is `Pending` or `Included` | **refused**: it can still finalize. |
| `--witness W`: a transaction of this account, not `T`, at nonce `>= n`, `Finalized` | **set aside** (`witness`): nonce `n` is used for good. The replacement takes the current nonce. |
| `T` `Failed` in a finalized block with a reason that shows it executed after its fee (`... validity check failed`), and the account's nonce is past `n` | **set aside** (`failed_consumed_nonce`). The replacement takes the current nonce. |
| `T` `Failed` in a finalized block, and the account's nonce is still `n` | **set aside** (`failed_same_nonce`), with the replacement **pinned to nonce `n`**, so at most one of the two can ever execute. |
| Anything else: `Unknown` without a witness, a failure not yet final, a nonce moved by something unproven | **refused**. |

A set-aside writes `journal/<kind>.set-aside-<generation>.json`: the
record set aside, the rule, the evidence (the status read, the finalized
height, the account's nonce, the witness), the pinned nonce, the account,
the chain and the time. It is created once and never replaced, and the
record itself stays where it is: the journal is append-only. It allows
exactly one new record, written as the next generation
(`<kind>.1.json`, then `<kind>.2.json`); that one, if it gets stuck too,
needs its own recovery. A replacement that would repeat the set-aside
transaction's bytes (same nonce, same fee) is signed with one more base
unit of fee, so that each generation's status names its own transaction.

If a replacement is pinned to nonce `n` and the account uses `n` for
something else before `publish` signs it, `publish` refuses and sends
nothing; `publish-recover --witness <that transaction>` then writes
`journal/<kind>.lift-<generation>.json`, after which the replacement
takes the current nonce.

`publish-recover` exits `0` (set aside, adopted, or pin lifted), `3`
(refused; nothing written) or `1` (an error; nothing written).

## End-to-end coverage

The in-process tests (`ingest_v2::offline`) run every path above against
a chain and network that keep state, including a kill at each step of a
Public and of a Private publication, with a third publication that must
send nothing. `crates/sum-node/tests/offline_cli.rs` runs the commands
without a chain, including preparations killed at random points. The
local-mirror suite's `offline_publication::` scenarios run them on the
real path (the `sum-node` binary, real archives, the chain's synthetic
devnet): Public and Private publications stopped before and after
broadcast and restarted in a new process, with the owner's fees and
nonce checked on chain, Private download and decryption by the owner and
a recipient, and the recovery of a record whose nonce another
transaction used. The `offline publication E2E` workflow runs them on a
hosted runner.
