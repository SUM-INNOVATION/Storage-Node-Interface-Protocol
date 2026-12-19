# Route-cut acceptance run (SNIP #79)

[`scripts/acceptance/route-cut.sh`](../../scripts/acceptance/route-cut.sh)
checks the controlled-network controls (`--mdns off`, `--outbound-allow`;
see [Controlled networks](../architecture/networking.md#controlled-networks))
end to end, with real processes, while the restricted client's single
configured path is cut for at least 120 seconds. It answers four questions:

1. Does a restricted client transfer only through its configured path?
2. While that path is cut, do its transfers fail, and does nothing else
   carry them, even though the archives' own addresses stay reachable?
3. Does an unrestricted control client keep using the archives at the
   start of the cut and again just before it ends?
4. When the path is restored, does the restricted client recover, and do
   transfers succeed again?

The [`route-cut E2E`](../../.github/workflows/route-cut-e2e.yml) workflow
runs it on a fresh GitHub-hosted `ubuntu-24.04` runner. Nothing here
reaches a deployed network.

## Topology

One Linux host, three network namespaces:

```text
 client namespace                router namespace                    host namespace
 10.79.2.2 restricted client ──► 10.79.2.1 ┐                         devnet (Docker, chain id 1337)
 10.79.2.3 probes                          │ relay address 10.79.9.1  archives 1-3 on 10.79.0.1
                                           │  TCP 21001-21003 ─DNAT─► TCP 27901-27903
                                           │  UDP 22001-22003 ─DNAT─► QUIC 27911-27913
                                           └ 10.79.0.2 ─────────────► 10.79.0.1
                                             nftables `ip snip79`:     control client (SNIP defaults)
                                             cut rule + counters
```

- **Host namespace.** The chain's synthetic five-validator devnet (the one
  [`scripts/local-mirror-e2e.sh`](../../scripts/local-mirror-e2e.sh) uses,
  with throwaway keys made on the host), three archives
  (`sum-node listen` with SNIP's defaults plus `--enable-wan` and fixed TCP
  and QUIC ports), and the control client with SNIP's defaults: mDNS on, no
  allow-list.
- **Router namespace.** Routes between the client namespace and the host.
  The configured path is one address, the relay address, whose TCP and UDP
  ports the kernel DNATs to each archive's TCP and QUIC ports. The router
  holds the cut and the packet counters.
- **Client namespace.** The restricted client. Over TCP it is configured by
  flags:

  ```bash
  sum-node --mdns off --enable-wan \
    --outbound-allow /ip4/10.79.9.1/tcp/21001,/ip4/10.79.9.1/tcp/21002,/ip4/10.79.9.1/tcp/21003 \
    --bootstrap-peer /ip4/10.79.9.1/tcp/21001/p2p/<archive-1>,...,<the archives' direct addresses> \
    ...
  ```

  Over QUIC it gets the same through `SUM_MDNS`, `SUM_ENABLE_WAN`,
  `SUM_OUTBOUND_ALLOW` and `SUM_BOOTSTRAP_PEERS`, the way OmniNode launches
  `sum-node`.

The archives' direct addresses stay routable from the client namespace for
the whole run, and the restricted client is handed them as bootstrap peers.
Only SNIP's policy keeps it on the configured path.

The probes share the client namespace, and the restricted `sum-node` listens
on the probe address too. So the probe tool marks its flows (DSCP CS1), and
the router counts only marked flows as probes. Every other flow on either
address counts as the restricted client's, and a positive control checks
that an unmarked flow from the probe address is counted that way.

The chain RPC (`--rpc-url`) is plain HTTP outside libp2p and outside the
policy. It stays reachable from the client namespace throughout, so a failed
transfer during the cut is caused by the cut, not by losing the chain.

## The cut

The cut is one nftables rule in the router's forward hook. It drops every
packet, in both directions, of every connection first addressed to the relay
address. It is inserted, held for `ROUTECUT_CUT_SECS` (default 128, at least
120), and deleted. Evidence that it was continuous:

- the rule's handle at insertion and just before deletion, and its position
  (first in the relay chain) in the snapshots at both ends;
- a dump of the router's table every second: every sample inside the window
  shows the rule in place and the relay path's pass counter unchanged;
- the pass counter is equal at both ends, while the drop counter grows (the
  restricted client kept trying);
- `nft monitor rules`, timestamped, as supplementary evidence.

## Phases

| Phase | What happens | Must hold |
|---|---|---|
| 0 Positive controls | Before any `sum-node` runs: probes through the relay address (TCP and UDP), a direct connection from the client's address, the RPC port, and a rehearsal cut | Each counter moves when it should; the rehearsal cut drops relay packets only; removal reopens the path |
| 1 Baseline | Control upload and downloads; restricted uploads and downloads over TCP and QUIC | All succeed; every restricted connection is to the relay address; the direct addresses are refused |
| 2 Cut | The rule goes in. Restricted downloads (alternating TCP and QUIC) and one restricted upload keep trying. The control downloads and reads the chain head at the start of the cut and again in its last `ROUTECUT_END_LEAD_SECS` (default 30) | Every restricted attempt fails inside the window; no restricted connection at all; the upload registers nothing (owner nonce unchanged); the control succeeds both times and the chain advances |
| 3 Restoration | The rule comes out | The next restricted download succeeds within `ROUTECUT_RECOVERY_SECS` (default 120) |
| 4 After restoration | Restricted uploads, including the one refused during the cut, and downloads over both transports; a control download | All succeed |

## Running it

On a GitHub-hosted runner: dispatch `route-cut E2E` (input `cut_secs`,
default 128); a pull request that changes the runner runs it too. The job
summary shows `REPORT.md`; the `route-cut-evidence-<run id>` artifact holds
everything.

Locally, on a disposable Linux host with passwordless `sudo`, Docker,
`nft`, `ip`, Python 3 and a Rust toolchain:

```bash
scripts/acceptance/route-cut.sh selftest      # the network part only, about a minute
SUMCHAIN_DIR=<sum-chain checkout> SUMCHAIN_COMMIT=<its full commit> \
  scripts/acceptance/route-cut.sh run
```

It refuses to run if the host already has an address in `10.79.0.0/16` or
namespaces named `snip79-rtr` or `snip79-cli`, and removes everything it
created when it ends.

## Evidence

`ROUTECUT_OUT` (the workflow uses `$RUNNER_TEMP/route-cut`) holds:

| File | Contents |
|---|---|
| `REPORT.md`, `report.json` | Verdict, gates and checks, counters per window, every process |
| `events.jsonl` | Every step with its timestamp: processes, results, probes, chain heads, the cut |
| `samples.jsonl` | The router's table, once a second |
| `nft/*.json` | Snapshots of the router's table at the phase boundaries |
| `nft-monitor.log` | Rule changes as they happened |
| `logs/` | Every `sum-node`'s output, the probes |
| `topology.txt`, `roles.txt` | Addresses and routes; the devnet's public role addresses |

No key material is written there: the throwaway role keys live in a
temporary directory that is deleted at the end, with the devnet.

The verdict is PASS only when every gate passes. Checks marked
supplementary are reported but do not decide it.

## Limits

- One host, one synthetic devnet. It shows what an honest `sum-node` does
  under these settings. It is not a security boundary test: the controls
  are application-level and a modified client can ignore them.
- The configured path is a kernel DNAT to the archives' own listeners, not
  a separate relay process. Relayed (`/p2p-circuit`) paths are not covered.
- The chain RPC is outside the policy and is not cut.
