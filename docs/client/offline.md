# Client: prepare offline, publish later

A Public file can be prepared on one machine, with no network and no
key, and published later, on that machine or another. Publication can
stop at any point (a crash, a kill, a lost connection) and be started
again with the same call. It resumes from the chain's state and never
sends a transaction twice. This is SNIP #57 item 2, for Public files.
The library surface it extends is in [`library.md`](library.md).

## Prepare

```rust
use sum_node::client::{IngestInput, prepare_offline};

let prepared = prepare_offline(
    IngestInput::Bytes { file_name: "episode-0017.bin", data: &episode },
    &out_dir.join("episode-0017"),
)?;
let root = prepared.merkle_root(); // known before anything is sent
```

`prepare_offline` (or `PreparedPublic::create_from_file` /
`create_from_bytes`) chunks the input and writes a new directory:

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
  interrupted preparation leaves no partial directory. Preparing into a
  directory that already holds the same preparation returns it unchanged;
  a different one is refused.
- **No key.** The directory holds no secret and can be copied or moved as
  a whole. Empty input is refused.

`PreparedPublic::open(dir)` checks a directory: the descriptor, the
manifest, and the payload, which is chunked again and must give the
manifest byte for byte.

## Publish

```rust
let outcome = pipeline.publish_prepared(&dir).await;
```

`pipeline` is an `IngestPipeline` built as in [`library.md`](library.md).
`publish_prepared` checks the directory, reads the chain, and continues
from where the chain stands:

| Chain state for the root | What it does | Outcome |
|---|---|---|
| Not registered | Registers, pushes every chunk and the manifest, waits for coverage, activates. | `Activated` |
| Pending, this account's | Pushes only the chunks the chain reports missing, then the manifest, waits for coverage, activates. If every chunk is already covered, it pushes the manifest first and then activates. | `ResumedActivated` |
| Active | Nothing. | `ActivatedOnChain` |
| Abandoned | Nothing. | `AbandonedOnChain` |
| Another account's, or Private | Nothing. | `Failed` |

Any other outcome (`PendingNeedsAction`, or `Failed` with a registration
that may still finalize) is finished by calling `publish_prepared` again
on the same directory.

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
| `Dropped` | It was not included and will not be. The record is kept as `<kind>.dropped-<hash>.json` and a new transaction is signed with the current nonce. |
| `Failed` | It executed and was refused; its fee is spent. Publish stops and reports it, because a new transaction would pay another fee. |

So a registration or an activation is never signed again while an
earlier one could still execute: no duplicate registration, and no fee
charged twice. A record is used only by the account that signed it, on
the same chain, for the same root. A record file is created with a link
that never replaces an existing one, so two publications of one
directory at once cannot both send a registration.

The per-file cost is unchanged ([`batching.md`](batching.md)): one
`RegisterFilePendingV2` and one `ActivateFileV2` at `min_fee` each, plus
the deposit.

## Not covered

- **Private files.** A Private file's root is the root of its
  ciphertext, so it is known only after encryption under a fresh file
  key. Preparing one offline needs a decision on where that key and the
  ciphertext live between the two steps.
- **Signing at preparation time.** The transactions are signed at
  publish time, with the nonce the chain reports then. Signing offline
  needs a decision on when the chain nonce is assigned.
- **Continuing after a `Failed` record, or after an `Unknown` record
  whose nonce another transaction has used.** Publish stops in both
  cases rather than sign a transaction that would pay another fee. There
  is no command yet to set such a record aside after checking the
  account's history.
