# SNIP platform support

This document is the source of truth for which operating systems
and environments SNIP supports, in which roles, and at what
maturity level. The compact summary in [`README.md`](../../README.md)
points back here for the full rationale and per-environment setup
recipes.

Two operator roles are exercised through the same `sum-node`
binary with different flags:

1. **Client / user.** Stores and retrieves files by paying storage
   and transaction fees. Does **not** register as an archive node,
   does **not** stake, does **not** run `listen`. Cannot earn
   rewards; cannot be slashed. Sub-commands: `ingest-v2`,
   `download`, `share`, `revoke`, `update-access`,
   `register-encryption-key`, `resume`, `abandon`.
2. **Archive / operator.** Registers as `ArchiveNode` on chain,
   stakes `1_000_000_000` base units (1 Koppa), runs a
   long-running `listen` process, stores chunks on behalf of
   clients, can earn rewards, can be slashed for protocol
   violations.

## Support matrix

| Environment | Client mode | Archive mode |
|---|---|---|
| Linux x86_64 | ✅ Supported | ✅ Supported |
| Linux aarch64 | ✅ Supported | ⚠️ Supported with caveats |
| macOS (Apple Silicon) | ✅ Supported | ⚠️ Experimental |
| macOS (Intel) | Skip unless requested | Skip unless requested |
| Windows native | ❌ Not supported (store publication fails closed) | ❌ Not supported |
| Windows + WSL2 | ⚠️ Supported with caveats | ❌ Not supported |
| ChromeOS Crostini | ⚠️ Supported with caveats | ❌ Not supported |
| ChromeOS native | ❌ Not supported | ❌ Not supported |

### How to read the cells

- **✅ Supported.** CI builds + workspace tests pass on this
  environment AND at least one operator has exercised the path
  end-to-end against mainnet or the local mirror. Documented
  setup snippets exist in this file. No surprises expected for
  conformant operator setups.
- **⚠️ Supported with caveats.** Works for the documented use
  case. Operator-visible quirks are listed below. No SLA implied.
- **⚠️ Experimental.** Builds and likely works, but no end-to-end
  validation has been recorded. Use at your own risk; report
  outcomes so we can promote (or demote) the cell.
- **❌ Not supported.** Explicit non-goal for `v0.4.x`. Either
  architecturally blocked (e.g. inbound networking gated by the
  host OS) or out of scope until operator demand surfaces.

All four environments — Linux, macOS, Windows, and ChromeOS — have
a documented client path. Windows native and ChromeOS native are
explicitly not supported themselves; their documented client paths
are WSL2 and Crostini respectively.

## Per-environment setup

### Linux x86_64 / aarch64 (primary)

Validated on mainnet (`v0.4.0-rc3` bring-up: three archive nodes
on Hetzner CX21 VPSs, first Public V2 round-trip byte-identical).

**Linux x86_64 has a prebuilt tarball**, and so does **Linux
aarch64** from `v0.4.0-rc6`. These are the only
cells in the matrix with prebuilts. See
[`INSTALL.md`](../getting-started/install.md) for both the manual-verify path
(download, check SHA256, extract, move binaries) and the
curl-pipe convenience script. The build-from-source path below
remains supported and is the contract on every other cell.

```bash
# Build essentials.
sudo apt update
sudo apt install -y build-essential pkg-config libssl-dev curl git
# Rust toolchain (rustup reads rust-toolchain.toml).
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
source "$HOME/.cargo/env"

# Clone + build at the current release-candidate tag.
git clone https://github.com/SUM-INNOVATION/Storage-Node-Interface-Protocol.git
cd Storage-Node-Interface-Protocol
git checkout v0.4.0-rc6            # or <latest-release-candidate-tag>
make release-check
```

aarch64 builds from source with the same toolchain. `v0.4.0-rc5`
and earlier have no aarch64 tarball. Promotion of archive mode on
aarch64 from "with caveats" to "supported" requires one operator
to run a long-lived archive against mainnet for the documented
validation window; a prebuilt tarball does not change that.

A static `aarch64-unknown-linux-musl` build of `sum-node` runs in
CI ([`aarch64-musl.yml`](../../.github/workflows/aarch64-musl.yml),
[#58](https://github.com/SUM-INNOVATION/Storage-Node-Interface-Protocol/issues/58))
on pull requests that change the code. It checks that the binaries
link statically, runs `sum-node --version`, and runs the
`e2e-helper` tests for that target. On pull requests it publishes
nothing.

On a version tag, [`release.yml`](../../.github/workflows/release.yml)
calls that same lane and packages its binaries as
`snip-<tag>-linux-aarch64.tar.gz`, beside
`snip-<tag>-linux-x86_64.tar.gz`, with one `SHA256SUMS` over both.
`scripts/install.sh` picks the tarball from `uname -m` (`aarch64` or
`arm64` → `linux-aarch64`). The binaries need no libc on the host.
The draft's assets are checked on a GitHub-hosted arm64 runner before
publication. After publication, the `arm64-systemd` job of
[`release-install-smoke.yml`](../../.github/workflows/release-install-smoke.yml)
is the native arm64 acceptance (#58) on a GitHub-hosted `ubuntu-24.04-arm`
runner. It installs the published release, checks `file` and
`--version`, runs the read-only smoke, and runs `sum-node` as a systemd
service, then stops it cleanly. That runner is a hosted VM, not robot
hardware. Physical robot deployment testing is recorded separately and
does not block the release. The first release with the aarch64 tarball is
[`v0.4.0-rc6`](https://github.com/SUM-INNOVATION/Storage-Node-Interface-Protocol/releases/tag/v0.4.0-rc6), a pre-release whose draft assets
were verified on `ubuntu-22.04`, `ubuntu-24.04` and `ubuntu-24.04-arm`.

For the full mainnet archive bring-up flow see
[`MAINNET-BRINGUP.md`](../operator/mainnet-bringup.md).

### macOS (Apple Silicon)

Client mode is expected to work cleanly: cargo builds against the
`aarch64-apple-darwin` triple, the rustls-based TLS stack and
libp2p QUIC have no macOS-specific gotchas. CI build coverage is
a follow-up PR.

Archive mode on macOS is **experimental.** Known operator-visible
concerns:

- macOS Application Firewall prompts on first launch when
  `sum-node listen` opens its QUIC socket. Pre-approve via
  `socketfilterfw --add /path/to/sum-node` (requires admin) if
  running under launchd where the modal would be invisible.
- Lid-close / battery / sleep behavior is operator-controlled.
  Production archive operation on a laptop is not a sensible
  posture; use a Mac mini or dedicated host if you go this route.
- launchd plist templates are not in-tree yet (deferred).

Intel Mac (`x86_64-apple-darwin`) is not in the pull-request matrix.
The hosted platform-validation workflow has a manual-dispatch Intel cell
(below).

### Windows — recommended path is WSL2

For `v0.4.x` the supported Windows path is **WSL2 with Ubuntu**.

**Native Windows store publication fails closed.** Constructing the
chunk store on a non-Unix target returns
`StoreError::UnsupportedPlatform` before touching the filesystem, so
native Windows cannot write into a store at all — not in client mode
either. This is deliberate. Immutable publication depends on
descriptor-relative confined opens, a no-clobber link of a fully
staged file, and file *and* directory durability; no equivalent native
Windows implementation has been written or validated, and there is no
Windows CI lane in this repository to validate one. Rather than ship a
weaker path that silently claims the same guarantees, the platform is
refused with a message naming WSL2.

Equivalent native Windows support is tracked in
[#49](https://github.com/SUM-INNOVATION/Storage-Node-Interface-Protocol/issues/49)
(and [OmniNode#119](https://github.com/SUM-INNOVATION/OmniNode-Protocol/issues/119)
for the shard store). Until then, the rest of the operator surface
(POSIX-style commands, firewall, service management, mDNS /
multi-interface routing) is likewise uncovered by SNIP docs.

WSL2 + client mode is the practical answer:

```powershell
# In an elevated PowerShell:
wsl --install -d Ubuntu
```

Then inside the WSL2 shell (Ubuntu):

```bash
sudo apt update
sudo apt install -y build-essential pkg-config libssl-dev curl git make

curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
source "$HOME/.cargo/env"

git clone https://github.com/SUM-INNOVATION/Storage-Node-Interface-Protocol.git
cd Storage-Node-Interface-Protocol
git checkout v0.4.0-rc6            # or <latest-release-candidate-tag>
                                   # Replace with `v0.4.0` once the final tag exists.
make release-check

./target/release/e2e-helper smoke --rpc-url https://rpc.sumchain.io --require-v2
```

Caveats for WSL2 client mode:

- Outbound RPC + libp2p dial work fine via WSL2's NAT.
- File paths between Windows and WSL2: keep SNIP's working
  directory inside the WSL2 filesystem (`/home/<user>/...`), not
  on `/mnt/c/...`. Cross-filesystem I/O is dramatically slower
  and has subtle case-sensitivity differences.
- Time sync inside WSL2 occasionally drifts. If `tx_status`
  polling starts behaving oddly, run `sudo hwclock -s` inside
  the WSL2 shell.

Archive mode under WSL2 is **not supported.** WSL2's networking
NATs inbound traffic; libp2p peers cannot reach a `listen`
process inside WSL2 from the public internet without explicit
Hyper-V port-forwarding configuration that SNIP does not document
and does not validate. Operators wanting to run an archive should
provision a Linux VPS.

### ChromeOS — recommended path is Crostini

Use the Linux development environment (Crostini) for client mode.
ChromeOS native (no Crostini) is not a SNIP target.

Enable Crostini via ChromeOS Settings → Developers → Linux
development environment. Then in the Linux shell:

```bash
sudo apt update
sudo apt install -y build-essential pkg-config libssl-dev curl git make

curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
source "$HOME/.cargo/env"

git clone https://github.com/SUM-INNOVATION/Storage-Node-Interface-Protocol.git
cd Storage-Node-Interface-Protocol
git checkout v0.4.0-rc6            # or <latest-release-candidate-tag>
                                   # Replace with `v0.4.0` once the final tag exists.
make release-check

./target/release/e2e-helper smoke --rpc-url https://rpc.sumchain.io --require-v2
```

Caveats for Crostini client mode:

- Outbound RPC and outbound libp2p dialing work; client `ingest`
  + `download` flows are exercised here without issue.
- Chromebook lid-close suspends the Crostini container along
  with the rest of the system. Long-running operations cannot
  survive a closed lid.
- File paths inside the container are isolated from ChromeOS;
  operate inside `/home/<user>/...`.

Archive mode under Crostini is **architecturally not supported.**
Inbound UDP from the WAN is gated by ChromeOS; there is no
documented way to expose a port from the Crostini container to
the public internet. Operators wanting to run an archive should
provision a Linux VPS.

## Hosted platform-validation workflow

`.github/workflows/platform-validation.yml` runs the read-only cycle of
the #24 validation instructions through `scripts/platform-validation.sh`
on GitHub-hosted runners. What each job is evidence for:

| Job | Runner | Kind | Evidence for |
| --- | --- | --- | --- |
| macOS arm64 client | `macos-26` | Genuine, hosted VM | The macOS client cell on Apple silicon: § 2.2 build and tests; the § 2.3 smoke on manual dispatch only. |
| macOS Intel client | `macos-26-intel`, manual dispatch only | Genuine, hosted VM | The macOS client cell on Intel (§ 2.2 + § 2.3). The script fails unless `uname -m` is `x86_64`, the process is not translated by Rosetta 2 and the hardware is not Apple silicon. |
| WSL2 client | Ubuntu 24.04 in WSL2 on `windows-2025`, manual dispatch only | Genuine WSL2, hosted VM | The WSL2 client cell: § 3.1 install, § 3.2 setup, § 3.3 (repository in the WSL2 filesystem) and § 3.4 build, tests and smoke. The job fails unless the distribution runs a WSL2 kernel, so WSL1 cannot pass. The host is Windows Server 2025, not a Windows 10/11 desktop. |
| STAND-IN for WSL2 | `ubuntu:24.04` container on `ubuntu-24.04` | **Stand-in** | The § 3.2 setup snippet and the build on the Ubuntu userland. **Not WSL2 coverage.** |
| STAND-IN for Crostini (x86_64, aarch64) | `debian:12` container on `ubuntu-24.04` / `ubuntu-24.04-arm` | **Stand-in** | The § 4.2 setup snippet and the build on the Debian userland. **Not Crostini coverage.** |
| Windows fail-closed | `windows-2025` | Refusal check only | Only that store publication and the store lease refuse (SNIP #49). **Not native Windows support:** the client is never built or run. |

- **Hosted genuine cells are not tester machines.** The macOS and WSL2
  jobs run the real platform in GitHub-hosted VMs. Each report names the
  runner, the kernel, the CPU and, for WSL2, the Windows version.
- **Stand-ins are not WSL2 or Crostini.** The stand-in jobs have no WSL
  kernel, NAT or `/mnt/c`, and no ChromeOS VM or container.
  - Their results never close the WSL2 or Crostini cells, and never
    count towards them under any promotion criterion below.
  - GitHub has no hosted ChromeOS runner. The Crostini cell still needs
    a report from a tester on a Chromebook.
  - The script marks every stand-in report and verdict `STAND-IN`.
- **Pull-request runs stop after the tests and report PARTIAL.** The
  smoke reads two RPC methods and runs only on manual dispatch. The
  Intel and WSL2 cells run only on manual dispatch.
- **Never run:** client writes and archive mode.

## Promotion criteria (Experimental → Supported)

A cell promotes from ⚠️ Experimental to ✅ Supported when all of
the following land:

1. CI: `cargo build --workspace --release` and
   `cargo test --workspace --bins --lib` pass on the target on at
   least one supported runner image.
2. One operator (not the original developer) exercises the
   documented path end-to-end. For client cells: a full Public V2
   ingest + download round-trip, byte-identical. For archive
   cells: a continuous `listen` run reachable from mainnet peers
   for the validation window (default 7 days, longer if PoR
   cadence demands more samples).
3. Setup snippets in this document are confirmed accurate against
   the runner image / OS version validated.
4. Any platform-specific quirks observed during validation are
   documented in this file's "Per-environment setup" section.

## Not planned for v0.4.x

These items are deliberately deferred. Re-evaluate at the
`v0.5.x` planning cycle, or earlier if operator demand surfaces:

- **Native Windows archive support.** Service supervision
  (NSSM / `sc.exe`), Windows Defender Firewall rules, inbound
  UDP through corporate NICs, and the MSVC service-runtime
  posture are out of scope. Operators on Windows hosts should
  use a Linux VPS for archive duty.
- **Native Windows client tooling.** Building from source under
  raw PowerShell would require maintaining PowerShell-equivalent
  command snippets, native key-permission ACL recipes, and
  Windows path conventions throughout the docs. WSL2 sidesteps
  all of this for the cost of one `wsl --install`.
- **ChromeOS archive support.** Architecturally blocked by
  Chromebook inbound networking; no Google-documented API
  exposes Crostini ports to the WAN. Not planned without a
  ChromeOS-side change in policy.
- **macOS launchd plist templates.** Will land alongside the
  macOS archive promotion when its validation window closes.
- **Code signing, notarization, signed checksums.** `v0.4.x`
  ships Linux tarballs and a SHA256SUMS file but does
  NOT sign binaries, notarize for macOS Gatekeeper, sign
  `SHA256SUMS` with PGP, or publish Sigstore attestations.
  Operators with threat models that require any of these should
  build from source at the matching tag. The full signing
  workstream is deferred to `v0.5.x`.
- **Prebuilt distribution beyond Linux.** `v0.4.x` ships Linux
  x86_64 and (from `v0.4.0-rc6`) Linux aarch64 tarballs only. A
  macOS arm64 prebuilt is a candidate for `v0.4.1+` once its
  per-cell promotion criteria clear. Homebrew, winget, scoop,
  deb/rpm packaging is a `v0.5.x+` workstream.
- **`cargo xtask release-check` cross-platform dev-loop wrapper.**
  `make release-check` via Git Bash / WSL2 / Crostini is enough.

Operator demand changes the calculus on any of these. File a
ticket with the specific use case if you have one.

## Permanent non-goals

These won't be revisited:

- **ChromeOS native (non-Crostini) SNIP.** No Linux container,
  no SNIP. Refer ChromeOS users to Crostini.
- **iOS / Android client.** Out of scope for the lifetime of
  `v0.4.x`. Separate product workstream if it ever happens.
