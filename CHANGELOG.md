# Changelog

Notable changes to SNIP. The format follows Keep a Changelog
([keepachangelog.com](https://keepachangelog.com/en/1.1.0/)) and
loosely Semantic Versioning. Chain-version compatibility is tracked
in [`docs/reference/chain-compat.md`](docs/reference/chain-compat.md).

## [Unreleased]

### Added
- **Prepare offline, publish later, for Public files (SNIP #57 item 2).** `sum_node::client::prepare_offline` (or `PreparedPublic::create_from_file` / `create_from_bytes`) chunks the input into a new directory with no network and no key: `prepared.json`, `manifest.cbor` and a copy of the payload. The same contents and file name give byte-identical files and the same merkle root. `IngestPipeline::publish_prepared` publishes the directory later and is restart-safe: it reads the chain first (a Pending row of this account is resumed, pushing only the chunks the chain reports missing; an Active row sends nothing), and records each signed transaction in the directory's journal before broadcasting it, so a later call settles the recorded transaction by its chain status instead of signing again. No registration or activation is signed while an earlier one could still execute. Guide: [`docs/client/offline.md`](docs/client/offline.md).
- **Prepare offline, publish later, for Private files (SNIP #57 item 2).** `sum_node::client::prepare_offline_private` (or `PreparedPrivate::create_from_file` / `create_from_bytes`) encrypts the input under a fresh file key at preparation, with only the owner's and the recipients' public keys, and writes `prepared.json`, `ciphertext.bin` and `manifest.enc`. The directory keeps the ciphertext, the encrypted manifest and the file key wrapped to each reader (the bundles the registration carries); the file key is zeroized and never written, and no plaintext is written. A seal under the file key covers the descriptor. `publish_prepared` publishes it with the owner's key only: it opens the owner's bundle, checks the seal and the decrypted manifest against the ciphertext, and registers, pushes and activates from the stored artifacts, with the same journal, restart safety and chain-first reads as a Public file.
- **Audited recovery of stuck journal records (SNIP #57).** `IngestPipeline::recover_prepared` and `sum-node publish-recover <dir> --kind register|activate [--witness <tx>]` read the chain and set a recorded transaction aside only when its outcome is definitive or the chain's rules prevent its later execution: a finalized success is adopted, not replaced; a finalized failure that used its nonce, or a finalized transaction of the same account at the recorded nonce or above (`--witness`), allows a new transaction at the current nonce; a finalized failure that left the nonce unused allows one pinned to that same nonce. A lookup that does not find the transaction is refused, as is anything still settling. A set-aside writes an append-only audit record and allows exactly one new signature. Rules: [`docs/client/offline.md`](docs/client/offline.md#recovering-a-stuck-record).
- **`sum-node prepare-offline`, `publish` and `publish-recover`** ([`docs/reference/cli.md`](docs/reference/cli.md)): the offline workflow from the command line. `prepare-offline --visibility private` takes the owner and recipients as `<address>:<X25519 public key>`, or derives the owner's public keys from `--key-file`.
- **Offline publication E2E** (`offline_publication::` in the local-mirror suite, and the `offline publication E2E` workflow, run on pull requests that touch the offline code or the suite, or by manual dispatch): Public and Private publications stopped before and after broadcast and restarted in a new process, with the owner's fees and nonce checked on chain, Private download and decryption by the owner and a recipient, and the recovery of a record whose nonce another transaction used. `scripts/local-mirror-e2e.sh` takes `SNIP_E2E_FILTER` to run only matching scenarios.
- **Route-cut acceptance run for the controlled-network controls (SNIP #79).** `scripts/acceptance/route-cut.sh` runs real archives, an unrestricted control client and a restricted client (`--mdns off`, `--outbound-allow` = one relay address, over TCP by flags and over QUIC by `SUM_*` environment) in Linux network namespaces against the synthetic devnet, cuts the restricted client's only path with an nftables rule for at least 120 s while the archives' direct addresses stay reachable, and checks that the restricted client fails and recovers while the control succeeds at the start and the end of the cut. Packet counters, one-second samples of the cut and every process's log are kept as evidence; `REPORT.md` gives PASS or FAIL per gate. The `route-cut E2E` workflow (manual dispatch, and pull requests that change the runner) runs it on a GitHub-hosted runner. Guide: [`docs/acceptance/route-cut.md`](docs/acceptance/route-cut.md).
- **Native arm64 systemd acceptance of a published release** (SNIP #58). `release-install-smoke.yml` (manual dispatch) has a new `arm64-systemd` job, run by `scripts/arm64-systemd-acceptance.sh` on `ubuntu-24.04-arm`. It installs the published release with its own `install.sh` after verifying `SHA256SUMS` and the `linux-aarch64` digest, checks `file` and `sum-node --version`, and runs the read-only smoke. It then runs `sum-node listen` (no key file, no peers) as a systemd service and stops it cleanly. Nothing is built. Physical robot deployment testing is recorded separately and does not block a release (`docs/release/release-checklist.md` § 8a).
- **Genuine hosted WSL2 cell for the cross-platform validation** (SNIP #24). On manual dispatch, `platform-validation.yml` installs Ubuntu 24.04 in WSL2 on `windows-2025` and clones the repository into the WSL2 filesystem. It then runs § 3.4 (build, tests, read-only smoke) there. The job fails unless the distribution runs a WSL2 kernel. The host is Windows Server 2025, not a Windows 10/11 desktop.

### Changed
- **The offline journal is append-only** (SNIP #57). A record set aside stays in place, with a `<kind>.set-aside-<n>.json` audit record beside it, and its replacement is written as the next generation (`<kind>.1.json`, ...). A `Dropped` record is set aside automatically only while the account's nonce is still the recorded one, and its replacement takes that same nonce; it was previously renamed to `<kind>.dropped-<hash>.json` and replaced at the current nonce. The chain does not report `Dropped` today. Journals written by the previous code are read unchanged.
- **`scripts/platform-validation.sh` checks what a hosted cell runs on** (SNIP #24). With `SNIP_EXPECT_ARCH`, a run fails on another architecture, under Rosetta 2, or (for `x86_64` on macOS) on Apple silicon hardware. With `SNIP_EXPECT_WSL2=1`, it fails unless the kernel is a WSL2 kernel. WSL1 is now reported as `WSL1 (not WSL2)`; before, any WSL was reported as WSL2. Reports add the kernel and CPU, and under WSL the Windows version. The macOS Intel cell of `platform-validation.yml` sets `SNIP_EXPECT_ARCH=x86_64`. Pull-request macOS jobs are named PARTIAL, since their smoke is off.

### Fixed
- **The read-only smoke check expects the chain-params line as `e2e-helper` prints it** (SNIP #24, SNIP #58), with `block_time_ms` and `finality_depth`, as v0.4.0-rc5 and v0.4.0-rc6 do. `scripts/platform-validation.sh`, `scripts/arm64-systemd-acceptance.sh` and the operator smoke examples now include `block_time_ms` and `finality_depth` (overridable with `SNIP_EXPECT_BLOCK_TIME_MS` and `SNIP_EXPECT_FINALITY_DEPTH`). The old line failed every cell even when the smoke itself passed.

### Documentation
- **What a storage proof shows (SNIP #59).** `docs/protocol/proof-of-retrievability.md` "What a valid proof shows": a proof demonstrates knowledge of the challenged chunk's hash and Merkle path, not possession of its bytes. The section states what the chain checks, what a valid proof does and does not show, the consequence for durability, and the current mitigations (the responder answers only from bytes it holds, `repush-audit`, integrity checks at push and download, owner practice). The current protocol keeps this proof. A proof that requires the bytes is a new roadmap item with acceptance criteria (`docs/roadmap/roadmap.md` "Byte-possession storage proofs"). The lifecycle walkthrough and the threat model no longer say a proof shows the archive holds the data. No code or chain change.
- **Fee deposit policy (SNIP #56).** `docs/client/upload-and-download.md` "Fee deposit policy": the default deposit stays `0`. The page lists the knobs (`--fee-deposit`, `SUM_FEE_DEPOSIT`, `IngestParams::fee_deposit`), what a deposit does (makes an Active file a challenge candidate and pays 10 Koppa per answered challenge until the pool is spent; only on a chain where a V2 challenge path is active), what it does not buy (proof that the bytes are kept, more copies, audit after the pool is spent, a refund once the file is Active; `AbandonFileV2` refunds a Pending file's pool minus `abandonment_fee_percent`), and when to set one: Public files that need durability incentives; Private files stay at `0` for now, because a Private chunk pushed to an archive before `v0.4.0-rc5` cannot be answered until it is re-pushed. `docs/protocol/proof-of-retrievability.md` now says that with the assignment-targeting gate off only funded V1 files are challenged, not V2 files. No code or chain change; the default is unchanged.

## [0.4.0-rc6] - 2026-11-24

Release candidate after `v0.4.0-rc5` (2026-11-06), carrying every change merged since then. Prebuilt binaries are Linux x86_64 and, new in this release, Linux aarch64 (static `aarch64-unknown-linux-musl`); every other platform builds from source ([`docs/compatibility/platform-support.md`](docs/compatibility/platform-support.md)).

### Upgrade notes
- **`install.sh` refuses unknown platforms and verifies against one `SHA256SUMS` line** (see "Changed"). Run on aarch64 against `v0.4.0-rc5` or earlier, which list no aarch64 tarball, the new installer stops after downloading `SHA256SUMS`.
- **Rust 1.88 or newer** is still required to build from source.

### Added
- **Linux aarch64 release tarball** (SNIP #58). `release.yml` now also attaches `snip-<tag>-linux-aarch64.tar.gz`: a static `aarch64-unknown-linux-musl` `sum-node` and `e2e-helper`, built by the existing `aarch64-musl.yml` lane (native arm64 runner, no cross toolchain), which `release.yml` calls on the tag. Same layout as the x86_64 tarball; `SHA256SUMS` has one line for each. The draft's assets are verified on `ubuntu-22.04`, `ubuntu-24.04` and `ubuntu-24.04-arm`, each running its own platform's `sum-node --version`. Not yet run on the target aarch64 hardware.

### Changed
- **`install.sh` picks the tarball from `uname -m`**: `x86_64`/`amd64` → `linux-x86_64`, `aarch64`/`arm64` → `linux-aarch64`; any other OS or architecture is refused with exit code 2 before any download. It now downloads `SHA256SUMS` first, refuses a release that does not list its tarball, and compares the tarball's SHA256 with that one line before extracting or installing anything. `make release-check` runs a new installer self-test (`scripts/test-install.sh`, stubbed `uname` and `curl`, no network).
- The post-publish install smoke (`release-install-smoke.yml`, manual dispatch) also runs on `ubuntu-24.04-arm`.
- **Builds with Rust 1.100** (#92): `sum-net` scopes an `unreachable_code` allow to the derived mesh behaviour, and `sum-store` iterates Merkle levels directly in `generate_proof`. No behaviour change.

### Fixed
- **Dependency security updates** (#92, #93), lockfile only: `openssl` 0.10.76 → 0.10.82 and `openssl-sys` 0.9.112 → 0.9.118 (RUSTSEC-2026-0463 and RUSTSEC-2026-0473 to RUSTSEC-2026-0479); `quinn-proto` 0.11.18 → 0.11.19 (RUSTSEC-2026-0523, RUSTSEC-2026-0524) and `quinn-udp` 0.5.14 → 0.5.16 (RUSTSEC-2026-0538); `libp2p-gossipsub` 0.50.0 → 0.50.1 (RUSTSEC-2026-0534); `url` 2.5.8 → 2.5.9 and `form_urlencoded` 1.2.2 → 1.2.3 (RUSTSEC-2026-0592).
- **`rustix` 1.1.4 → 1.1.6** (RUSTSEC-2026-0486: `xattr` functions could mark unwritten bytes as initialized when given a zero-length buffer). `sum-store`'s requirement moves from the exact pin `=1.1.4` to a compatible requirement with 1.1.6 as the minimum.
- **Dependency security updates** (#96), lockfile only: `serde_json` 1.0.149 → 1.0.157 (RUSTSEC-2026-0650, RUSTSEC-2026-0649, RUSTSEC-2026-0659); `snow` 0.10.0 → 0.10.2 (RUSTSEC-2026-0626), which moves its AEAD and hash crates to the current RustCrypto generation (`aes` is held at 0.9.2 for the Rust 1.88 minimum); `curve25519-dalek` 5.0.0 → 5.1.0 for the copy under libp2p (RUSTSEC-2026-0620).
- **RUSTSEC-2026-0620 on `curve25519-dalek` 4.1.3** (used through `ed25519-dalek` 2 and `x25519-dalek` 2) is a scoped `cargo audit` exception in `.cargo/audit.toml`: no fixed 4.x release exists, and the affected AVX-512 backend is compiled only with nightly, while every build uses stable. `scripts/check-curve25519-dalek-exception.sh`, run by `make release-check`, fails if that stops holding.

### Chain compatibility
- Pinned chain commit unchanged from `v0.4.0-rc5`: `5ff6c7485bdfa1eb9143b8712cfb9c50ed6659e0` ([`docs/reference/chain-compat.md`](docs/reference/chain-compat.md)). It identifies a chain source state for wire format, not the validators' binary or runtime configuration.
- Chain wire types come from `sumchain-wire`, still exact-pinned at `=0.4.0`.
- The local mirror is still the chain's synthetic five-validator devnet at the E2E workflow's `SUMCHAIN_COMMIT` (`d8130ead3b77f38eff6eeb82b4e68bb1aca8e3b2`). A mirror run is not evidence about mainnet.

## [0.4.0-rc5] - 2026-11-06

Release candidate after `v0.4.0-rc4` (2026-10-20), carrying every change merged since then. Prebuilt binaries are Linux x86_64 only; every other platform builds from source ([`docs/compatibility/platform-support.md`](docs/compatibility/platform-support.md)).

### Upgrade notes
- **`sum-node resume` exit status changed** (see "Changed"): exit `0` now means the file is `Active`. Scripts that took `0` for a still-`Pending` file must check for `3`.
- **Archives write two more per-file records** beside each manifest, both synced before a push is acknowledged: `manifests/<root>.v2_held` (the chunk indices held) and `manifests/<root>.v2_proofs` (each pushed chunk's leaf and Merkle path). A Private chunk pushed to an earlier version has neither: its archive attests it again, and can answer a challenge on it, only after the owner pushes it again with `sum-node repush`. Public chunks are recovered from their manifests.
- **Rust 1.88 or newer** is still required to build from source.

### Fixed
- **Proof-of-retrievability answers for Private V2 files** (#86). An archive could not answer a challenge on a Private V2 chunk it held: the responder rebuilt the Merkle path from the file's manifest, which an archive holds only encrypted for a Private file. Archives now record the leaf and path each V2 push carries, for both visibilities, and answer a Private challenge from that record, only if the stored bytes hash to the recorded leaf. Public files are answered from the manifest as before. No wire, chain or consensus change. See `docs/protocol/proof-of-retrievability.md` "Responder side".
- **Push records durable before the acknowledgement** (#86). The push-proof record, the held index and a Private chunk's CID record (`<root>.private_chunks`) are each synced before the PushAck, and the first write to each file in a run also syncs `manifests/`. A failed sync refuses the push, so a repeat push repairs it. A final line torn by a failed write is cut before the next line is written; at startup only newline-terminated lines count, and a torn tail is dropped and the file rewritten, with a warning. See `docs/operator/monitoring.md`.
- **Download when a chunk's top-ranked archive is down** (#81, SNIP #78). A chunk whose top-ranked assigned archive was never identified on the network waited until `--download-timeout-secs`, even when the other assigned archives held it. After a 5-second grace period from the start of the chunk phase, the chunk is now asked of its next identified assigned archive; the archive passed over stays in line behind it. Chunks are still fetched only from assigned archives and verified against the manifest, for Public and Private files alike.
- **Dependency security updates** (#75, #76, #89), lockfile only: `rustls-webpki` 0.103.15 → 0.103.16 (RUSTSEC-2026-0382), `ctutils` 0.4.3 → 0.4.4 (RUSTSEC-2026-0385), and `async-executor` 1.14.0 → 1.14.1 (a use-after-free when a `Waker` fires during `Executor::drop`; 1.14.0 is yanked). `cargo audit` reports no vulnerabilities, with no advisory exception; the remaining warnings are for unmaintained or yanked crates.
- **Attestation and push validation after a reassignment.** Archives validated pushes and attested against a file's original assignment snapshot (`assignment_height`), but after a `ReassignChunksV2` the chain accepts `AcceptAssignmentV2` only against the latest epoch's snapshot. A replacement archive refused its newly assigned chunks and attested nothing; a surviving archive attested indices the chain refuses. Both now use the latest assignment epoch from `storage_getAssignmentCoverageV2` (sum-chain #129).
- **Held set after a restart.** The set of chunk indices an archive holds was in memory only. Each V2 push now records its index in `manifests/<root>.v2_held` before it is acknowledged, and the held set is rebuilt from these records and Public manifests at startup. Private chunks pushed by earlier versions are attested again only after a re-push.
- Attestation runs are serialized per account, so two runs never start from the same nonce.

### Added
- **Epoch watcher** (`--epoch-watch-secs`, `SUM_EPOCH_WATCH_INTERVAL`, default 60, `0` disables): attests held chunks again when a held file's assignment epoch changes, and once at startup for epochs the node missed. See `docs/operator/monitoring.md` "Assignment epochs and re-attestation".
- **Re-fetch of newly assigned Public chunks** (`--refetch-secs`, `SUM_REFETCH_INTERVAL`, **default 0: off**). After a reassignment, an archive pulls the Public chunks the latest epoch newly assigns to it from other archives over the existing V2 `Pull`/`ManifestPull`, refuses bytes that do not match the file's manifest, and accepts the rest through push validation, then attests what each run stored (the epoch watcher alone would miss chunks that arrive after it has handled the file's latest epoch; found by the reassignment E2E). Bounded per run; never deletes. **Private files are never re-fetched** (nothing is requested, stored or attested for them) pending an authorization policy. See `docs/operator/monitoring.md` "Re-fetch of newly assigned Public chunks".

- **Controlled networks (SNIP #79): `--mdns` and `--outbound-allow`.** `--mdns off` (`SUM_MDNS`, default `on`) builds no mDNS behaviour. `--outbound-allow` (`SUM_OUTBOUND_ALLOW`, repeatable or comma-separated, default unset) is an address allow-list of IPs/CIDRs and multiaddr prefixes: when set, every dial — bootstrap, mDNS, Identify, Kademlia, AutoNAT, DCUtR hole-punching and relay dials, over TCP and QUIC — is judged at the transport, refused addresses are kept out of Kademlia, relay candidates and peer stores, and direct inbound connections are kept only from allowed addresses, so an allowed peer advertising another address cannot open a second route. The effective policy is logged at startup; every refusal is logged and counted by source. The variables apply to every networking subcommand, including those OmniNode launches. Application-level routing control, **not an OS security boundary**. Unset, behaviour is unchanged. See `docs/architecture/networking.md` "Controlled networks".

- **`ingest-v2 --exit-status` (SNIP #77).** Opt-in: with the flag, each outcome exits with its own code, using `resume`'s values where the meaning is shared: `0` Active, `3` Pending, `6` refused before chain registration (not sent, or the chain reported the registration failed or dropped; a `Failed` one was included and paid its transaction fee, so `6` does not mean nothing was spent), `7` root already registered on chain, as a V1 or a V2 file, and not by this run, `8` registration sent but not confirmed (it can still finalize), `1` error (including a root lookup that could not be done), `2` usage. `6` and `7` are told apart by read-only lookups (`storage_getFileInfoV2`, then `storage_getAccessList`); if one fails and no row was found the code is `1`, never `6`; `8` makes none. With the flag, stdout is as without it except that `8` prints `merkle_root:` (and no `lifecycle:` line); `6` and `7` print no contract line. **Without the flag nothing changes:** exit 0 for every outcome and the same stdout lines. Library: `IngestOutcome::registration_tx` (`NotSent`, `Rejected`, `Unconfirmed`), `IngestOutcome::ingest_exit_code`, `IngestPipeline::ingest_exit_status` (`IngestExitStatus`, `RootOnChain`), and `V2IngestRpc::v1_root_registered`, whose default fails. See `docs/reference/cli.md`.

- **Library interface for ingest and download (SNIP #57 item 1).** `sum_node::client`: `IngestPipeline::ingest` / `ingest_private` take a file path or an in-memory byte slice (`IngestInput`); `IngestOutcome::manifest` / `merkle_root` return the manifest and root, including on a failed registration. `download_to_path` / `download_to_bytes` fetch by root with the CLI's routing and verification and return the manifest. Byte input and output are staged through an owner-only temporary directory. Thin layer over the existing pipeline and orchestrators; the CLI, the wire format, chain transactions and the manifest are unchanged. See `docs/client/library.md`.

- **`ingest-v2 --fee-deposit`** (`SUM_FEE_DEPOSIT`, **default `0`**; #82, SNIP #56). The Koppa locked in the file's fee pool by `RegisterFilePendingV2`, which was always `0` before. A file with no fee pool is never challenged and earns archives nothing; `AbandonFileV2` refunds 90% of a deposit. Library: `IngestParams::fee_deposit`. The default is unchanged; a nonzero default is a separate decision.

- **`sum-node repush` and `sum-node repush-audit`** (#88). For chunks pushed before archives recorded a push's leaf and path. Neither sends a chain transaction.
  - `repush` (the owner) re-pushes every chunk of a registered `Pending` or `Active` V2 file, and its manifest, to the archives the file's latest assignment epoch assigns them to; an archive holding a chunk without a recorded proof records one when it accepts the repeat push. It refuses, before pushing anything, unless the file rebuilds to the registered root, chunk count and sizes (a Private file under the `K_file` from the owner's own access entry). It exits `0` only when every push was acknowledged and the epoch read again afterwards is unchanged; a reassignment during the run is `incomplete` (exit `3`).
  - `repush-audit` (an archive) checks, read-only and beside a running archive, that every chunk the latest epoch assigns it, for each file of an explicit inventory (`--root` or `--roots-file`), can be answered if challenged, using the responder's own answer builder and the chain's verifier. With no inventory the verdict is `no_inventory` (exit `7`), never complete. A complete verdict holds for the epochs it names.

- **CI: an `aarch64-unknown-linux-musl` build lane** (#84, SNIP #58). A static `sum-node` and `e2e-helper` are built and smoke-tested on GitHub's arm64 runner. No aarch64 binary is published.

### Changed
- **`sum-node reassign` submits only when a departed archive holds a chunk** (#67). It submits `ReassignChunksV2` only when the latest assignment epoch lists an archive no longer active that is assigned at least one chunk of the file (the chain's `assigned_count` up to 16,384 chunks; above that, computed locally with the chain's scorer). Otherwise it prints `no departed assignee; not submitting` and signs nothing. The coverage read is used only when it is identical twice between two identical head reads (three attempts, then refused); this is a stability check, not an atomic snapshot, and the chain re-checks its rule at execution. Who may submit is unchanged: the owner.
- **`sum-node resume` exits non-zero unless activation completed.** Exit `0` only when the file is `Active` (`ActivateFileV2` finalized in this run, or already `Active` on chain); `3` still `Pending`; `4` `Abandoned` on chain; `5` root mismatch; `1` any error. The `lifecycle:` stdout line is unchanged. **Scripts that relied on exit 0 for a still-Pending file must adapt:** check for `0` (Active) or `3` (Pending). `ingest-v2` is unchanged.

### Documentation
- **Small files and packing (SNIP #57 item 3).** `docs/client/batching.md`: one registration per root is a chain rule, so a caller batches small files by packing them into one file. The page gives the per-file cost from `chain_getChainParams` (two transactions at `min_fee` each, plus the caller's `fee_deposit`; nothing per byte, and `storage_fee_per_byte` is not charged on them), why a file below one 1 MiB chunk costs as much as a full chunk, and what the members of a pack share: lifecycle, visibility and access, replication, challenges and whole-file retrieval. No code or chain change.
- **`ingest-v2` exit status.** `ingest-v2` exits 0 whenever it reaches an outcome, including a file left `Pending`; the outcome is the `lifecycle:` line on stdout. `lifecycle: Active` means `ActivateFileV2` was submitted and finalized. A registration that did not finalize during the run prints no `lifecycle:` line. Behaviour unchanged; documented in the CLI reference.
- **What a failed `ingest-v2` registration leaves on chain.** The pipeline docs said a `Failed` outcome means no chain state was created and the caller can retry from scratch. A registration that was submitted but not confirmed can still finalize and leave the file `Pending`, and an already-registered root exists on chain. The module docs, `run_private`, the library guide, the CLI reference and the recovery guide now say which cases created nothing (not sent; rejected by the chain), which may have left a `Pending` file (unconfirmed), and what to do for each. `run_private` also no longer suggests re-ingesting a Private file to recover it (a fresh key gives a new root): Private `resume` exists. Docs only.

### Not changed
- Owner-side push routing (`ingest`, `resume`) and download routing still use the original assignment snapshot, so without re-fetch a reassignment alone does not restore coverage, and Private files are not re-fetched at all. No latency is promised for a newly assigned archive. No wire, chain or consensus change. `repush` is the exception: it targets the latest epoch.

### Chain compatibility
- Pinned chain commit unchanged from `v0.4.0-rc4`: `5ff6c7485bdfa1eb9143b8712cfb9c50ed6659e0` ([`docs/reference/chain-compat.md`](docs/reference/chain-compat.md)). It identifies a chain source state for wire format, not the validators' binary or runtime configuration.
- Chain wire types come from `sumchain-wire`, still exact-pinned at `=0.4.0`.
- The local mirror is still the chain's synthetic five-validator devnet at the E2E workflow's `SUMCHAIN_COMMIT` (`d8130ead3b77f38eff6eeb82b4e68bb1aca8e3b2`). A mirror run is not evidence about mainnet.

## [0.4.0-rc4] - 2026-10-20

First release candidate since `v0.4.0-rc3` (2026-05-08). It carries
every change merged since then, including the documentation first
drafted on 2026-05-12 for a docs-only rc4 that was never tagged
(folded in at the end of this section). Prebuilt binaries are Linux
x86_64 only; every other platform builds from source
([`docs/compatibility/platform-support.md`](docs/compatibility/platform-support.md)).

### Upgrade notes
- **Rust 1.88 or newer** is required to build from source (was
  1.85). CI and release builds use `stable`.
- **The first start writes the protected-chunk list.** The node
  records every chunk already on disk in
  `<store_dir>/manifests/gc_protected.list` and writes the marker
  `manifests/gc_protected.initialized`. Chunks recorded at that
  first start are kept permanently, because their origin is unknown.
  Check free disk space beforehand: about 69 B per chunk present at
  the first start and about 128 B per later V2 chunk. See
  [`docs/operator/monitoring.md`](docs/operator/monitoring.md),
  "Garbage collection and the protected-chunk list".
- **Store root.** `--store-dir`, then `SUM_STORE_DIR`, then
  `$HOME/.sumnode/store`. With none of these the node refuses to
  start instead of falling back to a shared `/tmp` path. Each root is
  held under an exclusive lease: run one node per store root.
- **V1 push is retired.** `sum-node ingest` (V1) refuses at entry;
  use `ingest-v2`. Archives refuse inbound V1 chunk and manifest
  pushes. V1 pull is unchanged and still reaches V1-only peers.
- **Native Windows and other non-Unix targets:** the store refuses
  to start, before any filesystem change. They are not supported
  targets.

### Chain compatibility
- Pinned chain commit unchanged from `v0.4.0-rc3`:
  `5ff6c7485bdfa1eb9143b8712cfb9c50ed6659e0`
  ([`docs/reference/chain-compat.md`](docs/reference/chain-compat.md)).
- Mainnet, as recorded there: `chain_id` 1,
  `v2_enabled_from_height` 5,200,000, `finality_depth` 6, read from
  the public RPC on 2026-10-18 (UTC). `block_time_ms` reports 3000,
  which is the block producer's pacing parameter and not a consensus
  rule; the observed cadence is about 1.5 s. No SNIP code path
  consumes `block_time_ms`.
- The pin identifies a chain source state for wire format, not the
  validators' binary or runtime configuration. The "Genesis
  SHA-256" that `chain-compat.md` listed from
  2026-05-07 is withdrawn: it matches no genesis file in the chain
  repository's history, and the pin's `genesis/mainnet_genesis.json`
  is a placeholder template. A genesis-file hash does not identify
  the network, because activation heights are edited into each
  validator's runtime genesis. The only network identity SNIP uses
  is still `chain_id`; no check changed.
- Mainnet's network identity is now recorded: `chain_id` 1 and
  genesis block hash
  `0x1156d350e7d0ac45cb96bfca25d57c71675ceea5949ea44d81432d08baed68e6`,
  read from the public RPC on 2026-10-18 (UTC) and reproduced
  offline from the root `genesis.json` at the compatibility pin with
  the chain's own genesis code. That file is not the validators'
  runtime genesis, and the pin remains a wire-format pin.
- The local mirror is the chain's synthetic five-validator devnet
  at the E2E workflow's `SUMCHAIN_COMMIT`
  (`d8130ead3b77f38eff6eeb82b4e68bb1aca8e3b2`), kept separate from
  the compatibility pin. A mirror run is not evidence about
  mainnet.
- Chain wire types come from `sumchain-wire`, exact-pinned at
  `=0.4.0` in the workspace `Cargo.toml`.

### Added
- **`sum-node reassign <merkle-root-hex> [--dry-run]`** (#65).
  Submits an owner-triggered `ReassignChunksV2` for a V2 file owned
  by the `--key-file` address, and only when
  `storage_getAssignmentCoverageV2` reports `reassignment_needed`.
  The unsigned transaction comes from the chain's
  `storage_buildReassignChunksV2` builder and is checked byte for
  byte against the request (encoding, chain id, fee, sender, payload
  and the echoed fields) before it is signed with the existing owner
  key; `--dry-run` stops before signing. No new key or signing
  authority. **Limits:** this submits the chain transaction only.
  SNIP's push, attestation and download routing still use the file's
  original assignment snapshot, so a reassignment does not by itself
  restore coverage. Retrieving the file for the new assignment epoch
  and pushing it to the newly assigned archives, re-attestation under
  the new epoch, and garbage collection under the new epoch remain
  open requirements. How a newly assigned archive is protected from
  storage-proof challenges before it has fetched its chunks is not
  yet decided.
- **Platform validation** (#63). `scripts/platform-validation.sh`
  and the `platform-validation` workflow run the documented client
  checks per OS cell. The Ubuntu and Debian container jobs are
  labelled stand-ins and are not WSL2 or Crostini coverage. The
  Windows job checks only that the store refuses to run on native
  Windows, which is not a supported target.
- **GitHub-hosted verification of the draft release.** `release.yml`
  gains a `verify-draft` job that downloads the draft's assets on
  fresh `ubuntu-22.04` and `ubuntu-24.04` runners and checks them
  with `scripts/verify-release-assets.sh`: the exact asset set,
  `SHA256SUMS`, the tarball's confinement and layout, the bundled
  CHANGELOG section, `sum-node --version`, and that `install.sh` is
  the tag's. `make release-check` self-tests the verifier
  (`scripts/test-verify-release-assets.sh`). The manual-dispatch
  workflow `release-install-smoke.yml` runs the documented curl-pipe
  install against a published release. Neither publishes anything.
- **Local-mirror E2E on GitHub-hosted runners.** The
  `release-local-mirror-e2e.yml` workflow runs on pull requests from
  `release/` branches. `scripts/local-mirror-e2e.sh` brings up the
  chain's synthetic five-validator devnet from a pinned public chain
  commit, with throwaway keys generated on the runner, and runs the
  read-only smoke and the local-mirror suite against it. Read-only
  token, no secrets; not a required check.
- **`e2e-helper smoke` reports `block_time_ms` and
  `finality_depth`** alongside the chain id, R and the V2 height.
  Informational only; the smoke's pass/fail rules are unchanged.
- **Object/manifest cross-validation** (#45, #46). SNIP's object,
  manifest and Merkle encodings are tested byte for byte against
  vendored, hash-locked upstream golden vectors.
- **AssignmentCoverageV2 epoch fields** (closes #34). Adds four
  `#[serde(default)]` fields (`assignment_epochs`,
  `latest_assignment_epoch`, `reassignment_needed`, `per_epoch`) to
  `AssignmentCoverageV2` and a new `AssignmentEpochCoverageV2` type
  (upstream `sum-chain` issue #62). Pre-#62 chain responses (which
  omit the fields entirely) deserialize cleanly at the default
  values. `AssignmentCoverageV2::resolved_latest_epoch() ->
  Option<u64>` disambiguates legacy responses (empty
  `assignment_epochs`) from post-#62 responses. Aggregate
  `can_activate_now` and `missing_indices` semantics are preserved
  per upstream (verified against
  `sum-chain/crates/state/src/storage_metadata.rs:2181-2200`), so
  existing consumers (`s4_wait_coverage`,
  `collect_missing_indices`) require no behavior change.
  Consumer response to `reassignment_needed` and client-side
  `ReassignChunksV2` remain follow-ups; this change is
  observability + wire-compat only. `#[serde(default)]` cannot
  detect malformed partial metadata — SNIP trusts the upstream
  invariant that `epochs.last() == latest_assignment_epoch` when
  the field is present; this trade-off is documented in the type's
  docstring.

### Fixed
- **Ingest peer discovery ends on an explicit completion condition**
  (#68). `ingest-v2` and `resume` used to stop looking for archives
  about 0.7 s after the first one identified itself, so an archive
  that identified later received no push, a chunk stayed
  under-replicated and the file stayed `Pending`. Releases since
  rc1 have this. Discovery now completes only when every archive
  the push needs has a live identified peer, counted by chain
  address: two peer ids for one archive count once, and peers the
  assignment does not use never count. Otherwise it fails at a
  fixed 30 s bound and names the missing archives.
  - **Before registration:** `ingest-v2` checks the archives the
    file would be assigned under the current eligible snapshot. If
    one is unreachable, or the chain lists fewer eligible archives
    than R, it refuses before `RegisterFilePendingV2`: no
    transaction, no fee, nothing `Pending`. Interrupting it while it
    waits leaves no chain state.
  - **Before pushing** (and in `resume`, for the missing chunks'
    assignees only), it waits for the archives the pinned assignment
    names; if one never appears, the file stays `Pending` with that
    cause named. `resume` on a file that can already activate no
    longer waits for peers.
  - **Disconnects:** a peer counts as disconnected only when its
    last connection closes. Closing one of several connections no
    longer drops a still-connected, identified peer from the peer
    map.

  No CLI flag, wire format, chain interaction or compatibility
  check changes.
- **Garbage collection keeps V2 chunks** (#64). Earlier releases
  could delete chunks an archive had accepted through V2 Push. The
  collector now deletes a chunk only when it can positively
  attribute it: it belongs to a funded V1 file whose manifest is held
  locally, it is not assigned to this archive, and no other locally
  held manifest, Private chunk mapping or protected-list entry
  references it. Anything of uncertain ownership is kept. Each V2
  Push records its chunk in `manifests/gc_protected.list`, synced
  before the chunk is written; if the record cannot be written the
  push is refused. While the list is missing after its marker exists,
  unreadable, malformed, or after a failed write, the collector
  deletes nothing and V2 pushes are refused (recovery steps in
  [`docs/operator/monitoring.md`](docs/operator/monitoring.md)).
  Candidate selection and the sweep run under one store write guard.
  Storage grows as described under "Upgrade notes", and V2 chunks are
  retained until V2-aware collection exists. Chunks already deleted
  by an earlier release are not recovered by upgrading: they must be
  pushed again and re-attested. No wire, chain or configuration
  change; `SUM_GC_GRACE` behaves as before.
- **Bounded chunk-range arithmetic** (#50). Peer-supplied
  `offset`/`max_bytes` on V1 and V2 chunk pulls are resolved with
  checked `u64` arithmetic, so a malformed range request can no
  longer crash the node. Each endpoint keeps its out-of-range policy:
  V1 returns an empty read past the end, V2 returns its error.
- **Response correlation and manifest binding** (#52). Every
  response and failure is matched to the request this node issued
  (peer, protocol, request kind, CID or root, chunk index); anything
  unmatched is refused. A downloaded manifest is validated against
  the root this node requested, outside the store's write guard.
- **One store root per node** (#55). `--store-dir` and
  `SUM_STORE_DIR` select the root (an empty `SUM_STORE_DIR` is
  ignored); resolution fails closed when nothing names one; each
  root is held under an exclusive `flock` lease on
  `<root>/.store.lease` for the store's lifetime. The lease is
  advisory. `SumStore::cleanup`, which removed every chunk under the
  root, is gone.
- **Dependency security updates** (#60, #61, #62). quinn-proto
  0.11.18, rustls 0.23.46, rustls-webpki 0.103.15, crossbeam-epoch
  0.9.20, h2 0.4.16; libp2p 0.55 → 0.57 with hickory-proto 0.26.3;
  lru 0.18; soundness fixes for anyhow, event-listener, memmap2 and
  rand. `cargo audit` reports no vulnerabilities for this lockfile;
  the remaining warnings are unmaintained or yanked crates with no
  fixed release, and no advisory exception is configured.
- **Runtime replication factor plumbing** (closes #33). SNIP no
  longer hardcodes `R = 3` in receive-side and V1 code paths. Every
  production runtime consumer receives the live
  `ChainParamsInfo::assignment_replication_factor` via a new
  `sum_node::runtime_params::RuntimeChainParams` struct, cached once
  at process startup (`run_listen`) or operation entry
  (`run_ingest`, `run_ingest_v2`, `run_download`, `run_resume_v2`).
  Production profile hard-fails when `chain_getChainParams` fails
  (no silent fallback to `R = 3`); dev profile falls back to
  `RuntimeChainParams::dev_fallback` with a WARN naming the R value
  in use. `PushValidator` / `AssignmentAttestor` constructed via
  `V2Params::from_runtime`; `MarketSyncWorker`, `DownloadOrchestrator`,
  and `UploadOrchestrator` accept the runtime R directly.
- **Plan-derived upload success semantics** (part of #33). The V1
  upload orchestrator now stores `per_chunk_expected: Vec<u32>`
  computed at planning time from
  `assigned_archives(..., min(configured_r, N))`. `UploadResult::check_success`
  compares per-chunk ACKs to that plan target — bare configured R
  is never re-consulted, so R > N deployments correctly require
  only N ACKs per chunk (matching upstream chain aggregate
  coverage). A new `UploadFailure::NoEligibleTargets` variant
  surfaces the "R = 0 or empty snapshot" state to the CLI mapper.
- **V2 R = 0 preflight before S1** (part of #33). Fresh
  `ingest-v2` refuses to submit `RegisterFilePendingV2` when
  `assignment_replication_factor == 0`; no chain state created,
  no fees spent. Message is truthful (registration refused).
  `resume` under R = 0 reports the existing Pending lifecycle
  and suggests abandon / external `ReassignChunksV2` — never
  claims registration was prevented (which would be wrong because
  S1 already finalized on the prior invocation).
- **Constant rename with deprecated alias** (part of #33).
  `sum_types::storage::REPLICATION_FACTOR` renamed to
  `DEFAULT_REPLICATION_FACTOR`; the old name kept as a
  `#[deprecated(note = "...")]` alias for one release cycle to
  avoid breaking downstream compilations. **No production code
  path consumes either name.** The alias carries
  `since = "0.4.0-rc4"`, the release that introduces it.
  Non-consumption invariant is enforced by the
  release-checklist audit command
  `rg -n '\b(REPLICATION_FACTOR|DEFAULT_REPLICATION_FACTOR)\b' crates -g '*.rs'`
  — the only allowed matches are the constant definition site in
  `crates/sum-types/src/storage.rs`,
  `RuntimeChainParams::dev_fallback`, and test code under
  `#[cfg(test)]` or `tests/`.
- **NodeRecord eligibility contract enforcement** (closes #32).
  SNIP now defensively filters `storage_getActiveNodes` /
  `storage_getActiveNodesAtHeight` responses by the
  eligibility contract `role == "ArchiveNode" && status ==
  "Active"` at every assignment consumer. Adds
  `NodeRecordInfo::is_active_archive`,
  `NodeRecordInfo::known_status`, `KnownNodeStatus`, and the
  shared `filter_active_archives` helper in
  `crates/sum-types/src/rpc_types.rs`; wire representation
  stays `String` for both fields so future unknown chain
  variants (e.g. after the archive-unbonding gate #20 activates
  at height 8,900,000) deserialize without a SNIP release,
  remain observable via the raw string, and are treated as
  ineligible. Applied at V1 upload/download, MarketSync + GC,
  V2 ingest / resume snapshot, V2 push-validator admission
  cache, V2 public + private routing, V2 attest trigger, and
  the operator `--require-archives` gate. The consumer audit is
  documented in `docs/architecture/chain-integration.md`.

### Changed
- **Shard transfer split into two protocols; V1 push retired**
  (#53). V1 and V2 each run on their own request-response behaviour
  (`/sum/storage/v1`, `/sum/storage/v2`), so each request negotiates
  exactly its protocol. Outbound V1 push is removed; inbound V1 chunk
  and manifest pushes are refused before the store is touched, with
  an error naming the V2 replacement. Legacy `ingest` refuses at
  entry. One inbound dispatcher answers every shard request exactly
  once.
- **Immutable chunk publication** (#51). Chunks are staged in a
  private directory, verified, synced and published with a
  no-clobber link; an existing chunk is never overwritten. On
  non-Unix targets the store refuses construction
  (`StoreError::UnsupportedPlatform`) before any filesystem change.
- **Shared wire crate** (#42, #43, #44, #46, #47, #48). Storage
  primitives, V2 assignment scoring and transaction envelope types
  come from the published `sumchain-wire` crate, now exact-pinned at
  `=0.4.0`; SNIP's local mirrors and duplicate scorer are removed.
  Every builder's signed bytes, the Appendix-C assignment vectors and
  Merkle roots are locked by tests and unchanged. Decoding a signed
  transaction rejects trailing bytes.
- **Chain reads and access control** (#41; issues #37, #38, #39).
  V1 market-sync, upload and legacy download read the finalized
  height once per operation and call
  `storage_getActiveNodesAtHeight`. `storage_getFileInfoV2` and
  `storage_getAssignmentCoverageV2` return `Option`, and JSON `null`
  is the only authoritative absence: any V2 RPC error denies access
  with no V1 fallback, and the V1 fallback itself denies on null,
  malformed, error or an unlisted requester. The dev-profile
  fallback chain id is 1337 (was 31337); production `chain_id` 1 is
  unchanged and signing does not read this value.
- **libp2p 0.57** (#62). The request-response codecs drop
  `#[async_trait]`; the relay HOP protocol is still advertised as
  under 0.55. The upgrade itself changes no protocol name, gossipsub
  topic or mDNS default.
- **Documentation** (#28, #54, #63, #64, #65). README and diagram
  edits; the operator runbook states the store-root rules; platform
  support, monitoring, CLI and RPC references and status pages
  updated with the changes above.

### Changed (docs — audit)
- **Documentation restructure and audit** (closes #29, #31). The
  `docs/` tree is reorganised into subject-area subdirectories
  (`getting-started/`, `protocol/`, `architecture/`, `operator/`,
  `client/`, `reference/`, `security/`, `compatibility/`,
  `release/`, `status/`, `roadmap/`, `archive/`), with historical
  planning documents moved to `docs/archive/` under an ARCHIVED
  preamble and normative material either in place (edited) or
  extracted into new topic pages. The root README is now a concise
  landing page pointing into the new tree.
- **V2 Proof-of-Retrievability targeting is documented correctly.**
  The README previously described V2 PoR challenge targeting as
  unimplemented, citing a stale `sum-chain` source range. That
  claim is removed. The new canonical page
  [`docs/protocol/proof-of-retrievability.md`](docs/protocol/proof-of-retrievability.md)
  distinguishes shipped V2 assignment-aware challenge targeting
  (upstream `sum-chain` issue #97, gated by `assignment_targeting`
  on `chain_getChainParams`) from the still-planned bounded
  coverage scheduler (upstream `sum-chain` issue #81,
  design-only). The gate value on any given deployment is described
  as "verify at runtime" — SNIP documentation does not restate the
  current mainnet value as a constant. Cross-repository chain
  references cite symbols rather than line ranges to degrade more
  gracefully.
- **Chain-ID safety callouts.** Every mainnet-directed example in
  [`docs/operator/mainnet-bringup.md`](docs/operator/mainnet-bringup.md)
  and [`docs/operator/runbook.md`](docs/operator/runbook.md) now
  passes `--chain-id 1` explicitly on the write commands that
  consume the CLI-supplied `chain_id` directly
  (`register-encryption-key`, `share`, `revoke`, `update-access`,
  `abandon`, and `listen`'s background `AssignmentAttestor`).
  [`docs/reference/config-flags.md`](docs/reference/config-flags.md)
  "Chain ID safety" enumerates which code paths consume the CLI
  value vs. read `chain_id` from RPC.
- **Feature-status matrix.** New
  [`docs/status/implementation-status.md`](docs/status/implementation-status.md)
  lists every user-visible feature with shipped/planned status and
  entry-point references; new
  [`docs/roadmap/roadmap.md`](docs/roadmap/roadmap.md) collects
  forward-looking items including a listener-side runtime fix that
  should read `chain_id` from RPC in every V2 tx-signing path.
- **Terminology.** SNIP uses "Proof of Retrievability" (PoR)
  consistently. Upstream issue titles that use "Proof-of-Retention"
  are preserved verbatim when cited, with a one-time terminology
  note at the top of the PoR page.
- **CLI reference.** [`docs/reference/cli.md`](docs/reference/cli.md)
  is now the sole source of truth for `sum-node` and `e2e-helper`
  subcommands and flags. Adds previously-undocumented
  `--download-timeout-secs` and `--manifest-push-timeout-secs`;
  fixes the V1 `ingest` row's `--client` branch behavior.
- Every operator-runbook `e2e-helper register-node` example now
  includes `--allow-live-chain-write`.
- Sum-chain-repo path references in
  [`docs/reference/chain-compat.md`](docs/reference/chain-compat.md)
  and [`docs/release/release-checklist.md`](docs/release/release-checklist.md)
  are prefixed `sum-chain:` (or accompanied by an inline
  "in the chain repo" clarifier) to disambiguate from local paths.
- Root-level `docs/*.md` compatibility stubs left at every moved
  authoritative path so external links continue to resolve for one
  release cycle.
- Compressed workspace `Cargo.toml` `repository` URL from
  `SUM-Storage-Node-Protocol` to `Storage-Node-Interface-Protocol`
  (actual GitHub name). All five workspace crates inherit and
  now advertise the correct URL.

### Added (docs — audit)
- `scripts/check-docs-links.sh`. Mechanical link checker: every
  relative Markdown link inside `docs/**/*.md`, `README.md`, and
  `CHANGELOG.md` must resolve to an existing file. Ignores
  external URLs, mailto, pure fragment links, and code-formatted
  cross-repository paths prefixed `sum-chain:`. Reports source
  file, line, and unresolved target on failure. Wired into
  `make release-check`.
- `scripts/check-cli-doc.sh`. Verifies every clap flag on
  `sum-node` and `e2e-helper` has a row under its subcommand
  section in `docs/reference/cli.md`. Wired into
  `make release-check`.

### Added
- Prebuilt Linux x86_64 binary tarball published as a GitHub
  Release asset. Tarball layout:
  `snip-vX.Y.Z-linux-x86_64/{bin/{sum-node,e2e-helper},README.md,CHANGELOG.md,LICENSE-MIT,LICENSE-APACHE}`.
  Sibling `SHA256SUMS` asset published alongside. Linux x86_64
  is the only platform with prebuilts in `v0.4.x`; every other
  cell builds from source per `docs/PLATFORM-SUPPORT.md`.
- `.github/workflows/release.yml`. Tag-triggered (`v*`) workflow
  that builds release binaries from the tag checkout, validates
  the tag format (`vX.Y.Z` or `vX.Y.Z-rcN`), runs
  `make release-check`, packages the tarball, computes
  `SHA256SUMS`, and uploads tarball + checksums +
  `scripts/install.sh` to a **draft** GitHub Release. The
  workflow never auto-publishes. rc tags additionally carry the
  GitHub `--prerelease` flag.
- `scripts/install.sh`. Idempotent installer that pins the
  release version (no implicit "latest"), refuses to run on
  anything other than Linux x86_64, downloads tarball +
  checksums into `mktemp -d`, verifies the SHA256, and installs
  `sum-node` + `e2e-helper` into `$HOME/.local/bin` by default
  (or `$PREFIX/bin` if `--prefix` is supplied). The installer
  does NOT invoke `sudo`; system installs run the curl-pipe
  under user-supplied sudo. Released as a versioned release
  asset alongside the tarball.

### Added (docs)
- `docs/INSTALL.md`. Documents both the manual-verify install
  path (download → check SHA256 → extract → move binaries) and
  the curl-pipe convenience script. Manual-verify is documented
  first; curl-pipe references the release-asset URL (never
  `main`). Includes the build-from-source fallback for cells
  without a prebuilt and the v0.4.x security-model notes (no
  code signing, no notarization, no signed checksums — these
  are deferred packaging items).
- `docs/PLATFORM-SUPPORT.md`. Initial cross-platform support
  matrix establishing the `v0.4.x` contract: client mode runs on
  any Linux-compatible environment (Linux native, macOS native,
  Windows via WSL2, ChromeOS via Crostini); archive mode is
  Linux-first with macOS as experimental pending operator
  long-run validation; Windows and ChromeOS archive modes are
  not supported. Records per-environment setup recipes (WSL2
  install + Crostini quickstart), promotion criteria for
  Experimental → Supported, items not planned for `v0.4.x`
  (native Windows tooling, launchd templates, signed packaging),
  and permanent non-goals (ChromeOS native, iOS / Android
  client).

### Changed (docs)
- `README.md` adds a compact platform support matrix near the
  top with a pointer to `docs/PLATFORM-SUPPORT.md` for the full
  rationale, plus a top-level `## Install` section pointing at
  `docs/INSTALL.md` and showing the curl-pipe convenience line.
- `docs/PLATFORM-SUPPORT.md` Linux x86_64 / aarch64 section
  records that x86_64 has a prebuilt tarball; aarch64 remains
  build-from-source in `v0.4.x` and is a `v0.4.1+` candidate
  pending operator validation. "Not planned for v0.4.x" section
  splits the old "Pre-built binary distribution, code signing,
  notarization" bullet into two: code signing / notarization /
  signed checksums (still deferred to `v0.5.x`) and prebuilts
  beyond Linux x86_64 (aarch64 / macOS arm64 in `v0.4.1+`;
  Homebrew / winget / scoop / deb / rpm in `v0.5.x+`).
- `docs/RELEASE-CHECKLIST.md` § 8 adds a new "8a. Verify the
  prebuilt-binary draft release" subsection covering the
  manual-verify preflight against draft assets via
  `gh release download`, the manual publish step (no
  auto-publish), and a post-publish curl-pipe smoke gate.

### Documentation first drafted for rc4 on 2026-05-12

This part was written on 2026-05-12 for a docs-only rc4 that was
never tagged. Its documentation ships in this release. Its
statements that rc4 has the same binary surface as rc1–rc3 and no
code changes described that plan, not this release, and its
"Verified" results were obtained with the `v0.4.0-rc3` binary; they
have not been re-run for this tag. File names are as they were then;
the documents have since moved (see "Changed (docs — audit)").

Docs-only release candidate. Same binary surface as `v0.4.0-rc1` /
`rc2` / `rc3`. Lands the mainnet bring-up field guide previously
tracked in GitHub issue #20, fixes one stale string in the operator
runbook, corrects the README's client-vs-archive workflow language,
and records the first verified mainnet Public V2 round-trip
artifacts.

#### Added (docs)
- `docs/MAINNET-BRINGUP.md`. Standalone field guide for mainnet
  archive bring-up. Covers host prerequisites (including the
  recommended separate owner/client identity), install at the
  current release-candidate tag, read-only smoke + balance +
  active-archive preflight, per-archive registration, the
  three-archive bootstrap gate, the canonical throwaway Public V2
  round-trip (success + below-quorum Pending paths), Private file
  readiness, operational notes, the four-gate promotion criteria
  from `RELEASE-CHECKLIST.md` § 7, and mainnet-specific failure
  triage.

#### Changed (docs)
- `docs/OPERATOR-RUNBOOK.md` § Mainnet bring-up step 3.1 smoke
  sample updated to match the actual `format_smoke_human` output
  (`ENABLED_FROM_HEIGHT`, two-line `[1/2]` + `[2/2]` check format).
  Adds a pointer to `MAINNET-BRINGUP.md` at the end of the section.
- `docs/RELEASE-CHECKLIST.md` § 7 adds a pointer to
  `MAINNET-BRINGUP.md` for step-by-step gate-satisfaction
  instructions.
- `README.md` CLI Reference workflow language corrected to clearly
  distinguish two SNIP operator roles: client (file user, pays
  fees, no stake, no `listen`) and archive operator (registers,
  stakes, runs `listen`). Client examples updated to use V2
  (`ingest-v2 --visibility public`) since V2 is the chain-canonical
  path on mainnet. Archive-operator examples now show
  `register-encryption-key` + `register-node --stake 1000000000`
  before `listen --profile production`. Cross-links to
  `docs/MAINNET-BRINGUP.md` and `docs/CHAIN-COMPAT.md` added.

#### Verified (informational; no code changes)
First mainnet Public V2 round-trip executed against `v0.4.0-rc3`
with a three-archive fleet:

- merkle_root: `0x617538f7ecd0d36f65e82802227d4fb4081af7ec5ed5d8ea2fb8d9ae07f53ba0`
- RegisterFilePendingV2 tx: `0x8ba095ac329170ad610ad714f29566cfb446bc4f369dbb2695ca731057138117` (height 5,647,745)
- ActivateFileV2 tx: `0x6d2cabd10cfef15cdfbaf23983d37ffa2411432dfbb48c835c802d805e88538f` (height 5,647,755)
- file size / SHA-256: 4,096 B / `036536268a41f495e13ca8d6f52b9f3c9118280848339f2b6eee266cd67ee812`
- archive fleet (L1 base58): `EbhtpDt6DUgviJfPcQvQoiett8GtS5s71`, `79oSi1TAfTjv76pPQhhgEpgqJFiBDKcdZ`, `8c7viqt3gKjwgEw9BbNVmoJDxcqSvjToe`
- owner (L1 base58): `2udfFGPbxMnfEJ8sdrK9uvnJ1zmPbwL69`
- outcome: `lifecycle: Active` on single-pass ingest; recovered file
  byte-identical to source.

All four `RELEASE-CHECKLIST.md` § 7 pre-final-release gates green
against the rc3 binary: fresh-machine local-mirror E2E (11/11),
mainnet read-only smoke, ≥ 3 archives registered + listening,
single-pass byte-identical Public V2 round-trip.

#### Constraints honored
- No code changes; no tests changed.
- `v0.4.0-rc1`, `rc2`, `rc3` tags unchanged. `v0.4.0-rc4` is a
  separate annotated tag at the new main tip.
- No private keys, validator hostnames, or chain-team-private
  facts. No validator binary SHA reproducibility claim — chain
  commit remains the canonical reference.
- Stable stdout claim for ingest/resume limited to `merkle_root:`
  and `lifecycle:` lines; tx hashes documented as best-effort log
  output, not as pinned stdout.

## [0.4.0-rc3] - 2026-05-08

Operator-safety follow-up to `v0.4.0-rc2`. Adds a single
`e2e-helper` subcommand that lets bring-up scripts gate the first
mainnet ingest on the chain plan's `assignment_replication_factor = 3`
quorum. No production `sum-node` logic is touched.

### Added (e2e-helper)
- **`e2e-helper active-nodes-at-height`.** Read-only chain
  snapshot: resolves the finalized head (or an explicit u64),
  calls `storage_getActiveNodesAtHeight`, and prints the role ×
  status breakdown. Optional `--require-archives N` converts the
  helper into a script-friendly pre-flight gate — exit `2` if
  the ArchiveNode/Active count is below `N`, exit `0` if met or
  no requirement, exit `1` on RPC/wire failure. JSON output via
  `--json`.

### Changed (docs)
- `docs/OPERATOR-RUNBOOK.md` "Mainnet bring-up" hard pre-flight
  replaces the inline `curl + jq` snippet with the new helper.
- `docs/RELEASE-CHECKLIST.md` § 7 "Pre-final-release gates" likewise
  uses the helper for the `≥ 3 archives` check.

### Verification
- 7 new unit tests in `e2e_helper.rs` pin the role × status tally,
  the exit-code decision (no requirement, threshold met exactly,
  below threshold), and the human-output formatting (key:value
  shape + empty-snapshot hint).
- `make release-check` clean.
- Live smoke against the local mirror exercises both branches
  (`exit 0` without threshold, `exit 2` when threshold unmet).

### Constraints honored
- Production `sum-node` logic untouched. WS2 tests untouched.
- No new mainnet writes; helper is read-only.
- `v0.4.0-rc1` and `v0.4.0-rc2` tags unchanged. `v0.4.0-rc3` is a
  separate annotated tag at the new main tip.

## [0.4.0-rc2] - 2026-05-07

Docs-only release candidate. No code changes; same binary as
`v0.4.0-rc1`. Promotes the operator-facing docs to mainnet-ready
state by recording the chain team's confirmed-public mainnet pin
and the bring-up flow that goes with it.

### Added (docs)
- **`docs/CHAIN-COMPAT.md` "Mainnet pin / deployed chain"
  section.** Records the publicly observable mainnet facts at the
  pinned chain commit — `chain_id = 1`, public RPC, genesis SHA-256,
  `v2_enabled_from_height = 5200000`, `finality_depth = 6`,
  `block_time_ms = 3000`. Documents the canonical TxPayload shapes
  SNIP submits (V1 archive registration at tag 17, V2 encryption-key
  registration at tag 19) and the JSON-RPC method set SNIP
  intentionally uses, with explicit notes that aliases like
  `sum_sendRawTransaction` are NOT used by SNIP. New
  "Mainnet vs local-mirror" comparison table catches mis-configured
  RPC URLs.
- **`docs/OPERATOR-RUNBOOK.md` "Mainnet bring-up" section.**
  Step-by-step flow: read-only smoke → balance check → smallest
  write canary (`register-encryption-key`) → archive registration
  (`register-node`) → verify node record → start `listen` with
  `--profile production`. Includes a hard pre-flight that bars the
  first ingest until `storage_getActiveNodesAtHeight` shows ≥ 3
  active archives — single-archive registration is structurally
  insufficient under chain plan `R = 3`. Operational shape options
  documented: coordinated ramp (3 independent operators) or
  single-org bootstrap (3 identities on 3 hosts).
- **`docs/RELEASE-CHECKLIST.md` "Pre-final-release gates" section
  (new § 7).** Codifies the four gates an `rcN` must clear before
  promoting to a final `vX.Y.Z` tag: fresh-machine local-mirror
  E2E reproduction, mainnet read-only smoke, ≥ 3 mainnet archive
  nodes registered + listening, and a first Public V2 ingest +
  download round-trip against mainnet using a throwaway file.

### Constraints honored
- Validator binary SHA is intentionally NOT documented as a
  reproducibility requirement — release builds are not
  byte-reproducible across hosts (toolchain, build flags, system
  libraries vary). The chain commit is the canonical reference.
- Validator hostnames, RPC admin endpoints, and any other chain-
  team-private facts are excluded. Only operator-visible mainnet
  facts the chain team has confirmed for public docs are recorded.
- No code changes. Same binary surface as `v0.4.0-rc1`. The
  release-candidate jump from rc1 to rc2 reflects docs-readiness,
  not a behavioral change.

### Verification
- `make release-check` clean (fmt + lint + tests + release build).
- `v0.4.0-rc1` tag is unchanged; this release-candidate is a
  separate annotated tag at the new main tip.

## [0.4.0-rc1] - 2026-05-07

Release candidate; not final production. Operators on a fresh
machine should follow [`docs/OPERATOR-RUNBOOK.md`](docs/OPERATOR-RUNBOOK.md)
end-to-end and reproduce the local-mirror E2E suite at least once
before this is promoted to `v0.4.0`.

### Added (WS2b — chain compatibility + local-mirror E2E)
- **V2 download protocol fix.** SNIP's download paths now use the
  V2 request/response helpers (`pull_manifest_v2`, `pull_chunk_v2`,
  `ShardReceivedV2::{ManifestData, Data}`) for any file that has a
  V2 chain row. With V2 advertised first in the request_response
  codec list, libp2p picks `/sum/storage/v2` for every new outbound
  substream between V2-capable peers, so V1 helpers were
  unreachable on V2-enabled chains and every V2 download timed out
  with "V1 request written to non-V1 stream". V1 helpers + the V1
  `FetchManager` are retained for `DownloadPath::V1Legacy` only.
  The fix preserves the existing decrypt / plaintext-hash / ACL
  logic; only the byte transport changed.
- **`DownloadOrchestrator::run_v2_public`.** New V2-aware Public
  download path that mirrors the V1 four-phase flow on V2 helpers
  end-to-end. Hard-fails with a typed
  "exhausted all V2-assigned archives" message when assignment is
  unresolvable — no "any connected peer" fallback. For V2 rows the
  chain's assignment is the truth.
- **Strict single-shot V2 Pull validation.** Both Private and
  Public V2 chunk-fetch paths reject windowed responses
  (`offset != 0`, `total_bytes != expected`, `data.len() !=
  expected`) and try the next assigned archive rather than
  silently assembling partial ciphertext.
- **`crates/sum-node/src/download_v2_routing.rs`.** Shared module
  for V2 routing helpers — `V2AssignmentView` /
  `build_v2_assignment_view` (snapshot + per-chunk archive list)
  and `decode_v2_manifest_bytes` (CBOR + root-equality check).
  Pure code motion that lets Public and Private V2 paths share the
  assignment build.
- **`sum-node register-node` operator CLI.** Production submit-and-
  wait flow for `NodeRegistry::Register(ArchiveNode { stake })`.
  Reads `chain_id` live from RPC (no `--chain-id` flag drift
  burning a fee against the wrong network), waits for finality via
  `wait_for_finalized`, and prints a stable
  `tx_hash: 0x<hex>` + `finalized_height: <N>` stdout contract.
  The dev-only `e2e-helper register-node` (RPC fire-and-forget) is
  retained for legacy callers.
- **Stable `merkle_root:` / `lifecycle:` stdout from `ingest-v2`
  and `resume`.** Every IngestOutcome variant that carries a
  recorded merkle root prints a parseable
  `merkle_root: 0x<hex>` line + a `lifecycle:
  <Active|Pending|Abandoned>` line on stdout (tracing log lines
  preserved for humans). Operators get a machine-readable handle
  on the root regardless of whether S2/S3/S4 succeeded.
- **`archive_3` role in `e2e-helper generate-e2e-keys`.** The
  chain plan fixes `assignment_replication_factor = 3`; the e2e
  role set previously shipped only `archive_1` and `archive_2`,
  leaving the harness stuck in S2 under-replication. The
  generator now emits seeds and an alloc snippet for all three
  archives. Operators bringing up a new mirror after this release
  must `down -v` so the genesis allocation overlay can fund the
  third address.
- **Local-mirror E2E harness.** 11 ignored scenarios under
  `crates/sum-node/tests/e2e_mirror.rs`, gated behind
  `make e2e-mirror`, never part of `release-check` or PR CI.
  Order-independent — each scenario stands up its own preconditions
  via idempotent helpers (`ensure_archive_registered`,
  `ensure_encryption_key_registered`, `spawn_archive_fleet` that
  waits for `storage_getActiveNodesAtHeight` to show ≥ R archives).
  `unique_plaintext(scenario, bytes)` generates fresh bytes per
  invocation so two runs of the same scenario never collide on
  merkle root. Scenario 12 (archive restart) deferred to a
  follow-up.

### Fixed (WS2b)
- **`L1RpcClient::send_raw_transaction`** now returns
  `Result<String>` and tolerates two chain wire shapes: bare hex
  string (`"0xabc..."`) and wrapped object
  (`{"tx_hash": "0xabc..."}`). Previously the wrapped form silently
  passed a JSON blob into `chain_getTransactionStatus` and the
  finality lookup failed with a non-actionable error. 6 contract
  tests pin both wire shapes plus 4 typed-error rejection paths.

### Added (Phase 4 — Private V2 file lifecycle)
- Private V2 file ingest, including encrypted manifest and
  per-chunk encryption under a per-file `K_file`. Owners receive
  their own access bundle automatically; recipients can be added
  at ingest time.
- Private V2 file download with V2-aware serving ACL. Caller
  resolves their access entry via paginated chain RPC, derives
  `K_file` via X25519 unwrap, fetches and decrypts the manifest,
  and fetches V2-assignment-aware ciphertext chunks. Non-authorized
  peers are refused at the serving boundary.
- Owner-side `share` / `revoke` / `update-access` CLI for Private
  V2 files. Signs `AddAccessV2` / `RemoveAccessV2` /
  `UpdateAccessV2`; the chain never sees `K_file`. Revoke does NOT
  rotate `K_file` (forward secrecy is a known Phase 5+ gap; see
  "Known gaps" below).
- Private V2 ingest **resume**. Recovers `K_file` from the on-chain
  access bundle (sync sibling of the paginated helper, safe under
  the access-list byte cap) and re-derives Private artifacts
  deterministically. Chain probe runs before re-derivation so
  abandoned/activated rows short-circuit.
- **Bounded per-chunk Private V2 download concurrency**. Wires the
  existing `--max-concurrent` CLI flag through to the chunk-fetch
  loop; assignment-aware routing preserved; pure
  `select_chunks_to_dispatch` selector keeps concurrency
  invariants testable without mocking the network layer.
- **Multi-peer Private V2 manifest fetch**. Dispatches up to
  `max_concurrent.clamp(1, 3).min(|distinct_assigned|)` requests
  to the V2-assigned archive set; first valid response wins;
  wrong-root / undecryptable / malformed responses fail only that
  archive. New typed `ManifestFetchAllArchivesFailed` error.

### Production-readiness scaffolding
- Top-level [`Makefile`](Makefile) with discoverable operator
  commands: `test`, `fmt`, `lint`, `lint-strict`, `build`,
  `release-check`.
- **Strict lint gate.** Workspace-level lint policy in
  [`Cargo.toml`](Cargo.toml) `[workspace.lints.clippy]` with three
  documented exemptions (orchestration entry-point arg counts,
  type-alias-not-warranted test fixtures, hanging-indent doc
  comments). All other clippy warnings cleared.
  `make lint-strict` enforces zero-warning workspace.
- Operator runbook ([`docs/OPERATOR-RUNBOOK.md`](docs/OPERATOR-RUNBOOK.md)),
  release checklist
  ([`docs/RELEASE-CHECKLIST.md`](docs/RELEASE-CHECKLIST.md)),
  privacy audit
  ([`docs/PRIVACY-AUDIT.md`](docs/PRIVACY-AUDIT.md)),
  chain-compatibility policy
  ([`docs/CHAIN-COMPAT.md`](docs/CHAIN-COMPAT.md)).

### Chain compatibility
- Targets internal chain release tag `<internal-chain-release-tag>`
  (private chain repository; exact commit verified out-of-band by
  chain ops).
- Local-mirror chain emits `v2_enabled_from_height: 0` (V2 enabled
  from genesis); SNIP deserializes as `Some(0)`, distinct from
  `None` (V2 disabled). Three deserialization tests in
  [`rpc_types.rs`](crates/sum-types/src/rpc_types.rs) pin this
  distinction.
- 14 bincode-v1 transaction fixtures and 7 RPC contract tests pin
  the V2 wire surface.

### Known gaps (deferred to Phase 5+)
- **Forward secrecy on revoke.** `revoke` removes the chain access
  entry but does NOT rotate `K_file`; a revoked recipient who
  cached ciphertext + bundle can still decrypt past content.
  Operators wanting forward secrecy must revoke + re-ingest under
  a fresh `K_file`.
- **Scenario 12 (archive restart).** Process-lifecycle / port-reuse
  / store-reload coverage is deferred from the WS2b harness; it
  needs an isolated review pass before landing.
- **Windowed V2 Pull responses.** The V2 download orchestrator
  rejects partial responses with "partial V2 pull unsupported"
  and tries the next assigned archive. Acceptable for now because
  every V2 ingest path stores chunks ≤ `CHUNK_SIZE` (1 MiB) whole;
  revisit when a future ingest format breaks that assumption.
- **Live testnet validation.** The 11/11 local-mirror E2E suite
  exercises the chain-compat surface end-to-end against a
  fresh-genesis mirror, but a live testnet replay against an
  upstream chain release remains a Phase 5+ workstream.

### Resolved since `[Unreleased]` was opened
- **Local-mirror E2E suite** — landed in WS2b; see
  `crates/sum-node/tests/e2e_mirror.rs` and `make e2e-mirror`.
- **CI** — `.github/workflows/ci.yml` shipped earlier and is now
  the canonical PR gate; the new branch protection on `main`
  requires `release-check (linux)` to pass.
