#!/usr/bin/env bash
# SNIP #79 route-cut runner. Does an honest `sum-node` restricted with
# `--mdns off` and `--outbound-allow` keep to its single configured path while
# that path is cut for two minutes or more, while an unrestricted control
# client keeps using the archives, and does it recover when the path is back?
#
# Everything runs for real on one Linux host (a fresh GitHub-hosted runner in
# .github/workflows/route-cut-e2e.yml): the chain's synthetic five-validator
# devnet (the same one scripts/local-mirror-e2e.sh uses; throwaway keys made
# on the host), three archives, and `sum-node` clients. Network namespaces
# give the restricted client its own network stack:
#
#   host namespace     the devnet (Docker), three archives (`sum-node listen`
#                      with SNIP's defaults plus fixed TCP and QUIC ports), and
#                      the unrestricted control client (SNIP's defaults: mDNS
#                      on, no allow-list)
#   router namespace   routes between the client namespace and the host. The
#                      configured path is one address, the relay address,
#                      whose TCP and UDP ports are DNATed by the kernel to each
#                      archive's TCP and QUIC ports. The router holds the cut
#                      and the packet counters (nftables table `ip snip79`).
#   client namespace   the restricted client: `--mdns off --enable-wan
#                      --outbound-allow <relay address ports>`, bootstrapped
#                      through the relay address and also handed the archives'
#                      direct addresses, which its policy must refuse
#
# The archives' direct addresses stay routable from the client namespace for
# the whole run (a probe shows it during the cut), so only SNIP's policy keeps
# the restricted client on the configured path. The cut is one nftables drop
# rule in the router matching every packet of every connection addressed to
# the relay address, held for ROUTECUT_CUT_SECS (at least 120). The chain RPC
# is outside SNIP's policy and stays reachable from the client namespace.
#
# Usage:
#   route-cut.sh selftest
#       Namespaces, rules and the network positive controls only (no chain,
#       no sum-node), then tear down. About a minute. Needs passwordless sudo.
#   SUMCHAIN_DIR=<sum-chain checkout> SUMCHAIN_COMMIT=<full sha> route-cut.sh run
#       The whole run. Needs passwordless sudo and Docker.
#
# Phases of `run`, every step timestamped in events.jsonl:
#   0  positive controls: the relay path forwards TCP and UDP; a direct
#      connection from the client address is counted as a bypass; the cut
#      drops relay packets and nothing else; removal reopens the path
#   1  baseline: the control uploads and downloads; the restricted client
#      uploads and downloads over TCP (CLI flags) and QUIC (SUM_* environment,
#      as OmniNode launches sum-node) through the relay address
#   2  cut: the rule goes in; the restricted client keeps trying (downloads
#      alternating TCP and QUIC, one upload) and must fail; the control
#      downloads and reads the chain at the start of the cut and again in its
#      last ROUTECUT_END_LEAD_SECS; the router is sampled every second
#   3  restoration: the rule comes out; the restricted client's next download
#      must succeed within ROUTECUT_RECOVERY_SECS
#   4  after restoration: restricted uploads (including the one refused
#      during the cut) and downloads over both transports; control download
#   Then scripts/acceptance/route-cut-tool.py report writes REPORT.md and
#   report.json with PASS/FAIL per gate.
#
# Environment (default):
#   ROUTECUT_CUT_SECS          128   cut length in seconds; at least 120
#   ROUTECUT_END_LEAD_SECS     30    the end-of-cut control starts this long
#                                    before the planned end of the cut
#   ROUTECUT_RECOVERY_SECS     120   budget for the first restricted transfer
#                                    after restoration
#   ROUTECUT_FILE_BYTES        3149824  size of each test file (4 chunks)
#   ROUTECUT_BYPASS_BYTES_MAX  262144 most bytes the restricted node may
#                                    exchange on flows outside the relay
#                                    address and the RPC during the cut (a
#                                    quarter of one 1 MiB chunk)
#   ROUTECUT_SUM_NODE          unset: cargo build --release --locked -p sum-node
#   ROUTECUT_OUT               ${TMPDIR:-/tmp}/snip-route-cut-<UTC>; evidence
#                              directory (logs, counters, report; no keys)
#   ROUTECUT_CLIENT_RPC_URL    unset: detected; chain RPC as seen from the
#                              client namespace (counted as RPC only on
#                              10.79.0.1 port 8545 or 18545)
#
# Exit status: 0 PASS, 1 FAIL (see REPORT.md), 2 could not run.

set -euo pipefail

die() { echo "route-cut: $*" >&2; exit 2; }
usage() { sed -n '2,/^# Exit status/p' "$0" | sed 's/^# \{0,1\}//'; }

MODE=${1:-}
case "$MODE" in
    run|selftest) ;;
    -h|--help|help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
esac

SNIP_DIR="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"
TOOL="$SNIP_DIR/scripts/acceptance/route-cut-tool.py"

CUT_SECS=${ROUTECUT_CUT_SECS:-128}
END_LEAD=${ROUTECUT_END_LEAD_SECS:-30}
RECOVERY_SECS=${ROUTECUT_RECOVERY_SECS:-120}
FILE_BYTES=${ROUTECUT_FILE_BYTES:-3149824}
BYPASS_BYTES_MAX=${ROUTECUT_BYPASS_BYTES_MAX:-262144}
OUT=${ROUTECUT_OUT:-${TMPDIR:-/tmp}/snip-route-cut-$(date -u +%Y%m%dT%H%M%SZ)}
SUM_NODE=${ROUTECUT_SUM_NODE:-}

for v in CUT_SECS END_LEAD RECOVERY_SECS FILE_BYTES BYPASS_BYTES_MAX; do
    case "${!v}" in ''|*[!0-9]*) die "$v must be a whole number (got '${!v}')" ;; esac
done
[ "$CUT_SECS" -ge 120 ] || die "ROUTECUT_CUT_SECS must be at least 120 (got $CUT_SECS)"
[ "$END_LEAD" -ge 20 ] && [ "$END_LEAD" -le $((CUT_SECS - 60)) ] \
    || die "ROUTECUT_END_LEAD_SECS must lie in 20..$((CUT_SECS - 60)) (got $END_LEAD)"
[ "$RECOVERY_SECS" -ge 30 ] || die "ROUTECUT_RECOVERY_SECS must be at least 30"
[ "$FILE_BYTES" -ge 1048576 ] || die "ROUTECUT_FILE_BYTES must be at least 1 MiB"

# ── addressing (all inside 10.79.0.0/16, refused if the host already uses it)
NS_R=snip79-rtr                 # router namespace
NS_C=snip79-cli                 # client namespace
V_HOST=rc79-h; V_RTR=rc79-r     # host <-> router veth pair
V_RC=rc79-rc;  V_CLI=rc79-c     # router <-> client veth pair
HOST_IP=10.79.0.1               # host end; the archives' direct address
RTR_UP=10.79.0.2
RTR_DOWN=10.79.2.1
CLI_IP=10.79.2.2                # the restricted client's only address
PROBE_IP=10.79.2.3              # probes; their flows carry DSCP CS1 (see net_up)
VIP=10.79.9.1                   # the relay address (the configured path)
ARCH_TCP=(27901 27902 27903)    # archives' TCP listeners
ARCH_UDP=(27911 27912 27913)    # archives' QUIC listeners
VIP_TCP=(21001 21002 21003)     # relay address TCP ports -> ARCH_TCP
VIP_UDP=(22001 22002 22003)     # relay address UDP ports -> ARCH_UDP
RPC_PORT=8545                   # the devnet's published JSON-RPC port
RPC_FWD_PORT=18545              # fallback RPC forwarder (see client_rpc_setup)
CUT_ATTEMPT_SECS=35             # bound on each restricted attempt in the cut

RPC_H="http://127.0.0.1:$RPC_PORT"
RPC_C=""
KEYS_DIR=""
WORK=""
LOGS="$OUT/logs"
NET_CREATED=0
DEVNET_STARTED=0
MAIN_DONE=0
MONITOR_PID=""
PC_LISTENER=""
FORWARDER_PID=""
ARCHIVE_PIDS=""
LAST_RC=0
PROBE_MET=1
PC_FAILED=0
CUT_T0=""; CUT_T1=""; CUT_T2=""; CUT_HANDLE=""
PEER_1=""; PEER_2=""; PEER_3=""
ALLOW_TCP=""; ALLOW_QUIC=""; BOOT_TCP=""; BOOT_QUIC=""; BAIT=""
DEVNET_CREATED=0
COMPOSE=()

# ── helpers ─────────────────────────────────────────────────────────────────

now() { date +%s.%N; }

# ev <event> [key=value ...]: one JSON line in events.jsonl. Values are
# recorded as strings; quotes, backslashes and control characters are dropped.
ev() {
    local name=$1 kv k v body
    shift
    body="\"ts\":$(now),\"event\":\"$name\""
    for kv in "$@"; do
        k=${kv%%=*}
        v=$(printf '%s' "${kv#*=}" | tr -d '"\\\000-\037')
        body="$body,\"$k\":\"$v\""
    done
    printf '{%s}\n' "$body" >>"$OUT/events.jsonl"
}

S() { sudo -n "$@"; }
in_rtr() { sudo -n ip netns exec "$NS_R" "$@"; }
# Run a command in the client namespace as this (unprivileged) user, with a
# clean environment; leading NAME=VALUE arguments set variables.
in_cli() {
    sudo -n ip netns exec "$NS_C" setpriv --reuid="$(id -u)" --regid="$(id -g)" --clear-groups -- \
        env -i PATH=/usr/bin:/bin NO_COLOR=1 "$@"
}
host_env() { env -i PATH=/usr/bin:/bin NO_COLOR=1 "$@"; }

sleep_until() {
    local d
    d=$(awk -v t="$1" -v n="$(now)" 'BEGIN { d = t - n; if (d > 0) printf "%.3f", d; else printf "0" }')
    sleep "$d"
}
add_secs() { awk -v t="$1" -v s="$2" 'BEGIN { printf "%.6f", t + s }'; }

wait_listen() { # wait_listen tcp|udp <port> <seconds>
    local i=0 flags=-Hltn
    [ "$1" = udp ] && flags=-Hlun
    while [ "$i" -lt "$3" ]; do
        if [ -n "$(ss "$flags" "sport = :$2" 2>/dev/null)" ]; then return 0; fi
        sleep 1
        i=$((i + 1))
    done
    return 1
}

snap() { # snap <name>: the router's whole table (rules + counters) as JSON
    in_rtr nft -j list table ip snip79 >"$OUT/nft/$1.json"
    ev snapshot name="$1"
}
cval() { python3 "$TOOL" counter "$OUT/nft/$1.json" "$2" ${3:+"--bytes"}; }
cdelta() { # cdelta <snapA> <snapB> <counter> [bytes]
    local a b
    a=$(cval "$1" "$3" "${4:-}")
    b=$(cval "$2" "$3" "${4:-}")
    echo $((b - a))
}

cut_handle() {
    in_rtr nft -a list chain ip snip79 relay \
        | awk '/relay_cut/ && /drop/ && !found { for (i = 1; i < NF; i++) if ($i == "handle") { print $(i + 1); found = 1 } }'
}
cut_on() { # cut_on <tag>
    in_rtr nft insert rule ip snip79 relay counter name relay_cut drop
    CUT_T0=$(now)
    CUT_HANDLE=$(cut_handle)
    [ -n "$CUT_HANDLE" ] || die "cut rule not found after insertion"
    ev cut.on tag="$1" t="$CUT_T0" handle="$CUT_HANDLE"
    snap "$1-cut-start"
}
cut_off() { # cut_off <tag>
    local h
    h=$(cut_handle)
    snap "$1-cut-end"
    CUT_T1=$(now)
    ev cut.off tag="$1" t="$CUT_T1" handle="$CUT_HANDLE" present_handle="$h"
    if [ -n "$h" ]; then in_rtr nft delete rule ip snip79 relay handle "$h"; fi
    CUT_T2=$(now)
    ev cut.deleted tag="$1" t="$CUT_T2" remaining="$(cut_handle)"
    snap "$1-restored"
}

# probe <phase> <src: cli|probe> <target: vip|vip2|vip3|direct|rpc> <expect: ok|fail> [tos]
# Probes are marked DSCP CS1 (tos 32) unless a tos is given.
probe() {
    local ip=$PROBE_IP dst port rc=0 tos=${5:-32}
    [ "$2" = cli ] && ip=$CLI_IP
    case "$3" in
        vip) dst=$VIP; port=${VIP_TCP[0]} ;;
        vip2) dst=$VIP; port=${VIP_TCP[1]} ;;
        vip3) dst=$VIP; port=${VIP_TCP[2]} ;;
        direct) dst=$HOST_IP; port=${ARCH_TCP[0]} ;;
        rpc) dst=$HOST_IP; port=$RPC_FWD_PORT ;;
        *) die "probe: unknown target $3" ;;
    esac
    in_cli python3 "$TOOL" probe-tcp --src "$ip" --dst "$dst" --port "$port" --timeout 3 --tos "$tos" \
        >>"$LOGS/probes.log" 2>&1 || rc=$?
    ev probe phase="$1" src="$2" target="$3" expect="$4" ok=$((rc == 0)) dst="$dst:$port" tos="$tos"
    PROBE_MET=0
    if { [ "$4" = ok ] && [ "$rc" -eq 0 ]; } || { [ "$4" = fail ] && [ "$rc" -ne 0 ]; }; then PROBE_MET=1; fi
}
udp_probe() { # udp_probe <phase> <src: cli|probe>: three datagrams to each relay UDP port
    local ip=$PROBE_IP p
    [ "$2" = cli ] && ip=$CLI_IP
    for p in "${VIP_UDP[@]}"; do
        in_cli python3 "$TOOL" probe-udp --src "$ip" --dst "$VIP" --port "$p" --count 3 \
            >>"$LOGS/probes.log" 2>&1 || true
    done
    ev probe-udp phase="$1" src="$2" datagrams=9
}

pc() { # pc <name> <ok 0|1> <detail>
    ev pc name="$1" ok="$2" detail="$3"
    [ "$2" = 1 ] || PC_FAILED=1
    echo "positive control $1: $([ "$2" = 1 ] && echo ok || echo FAILED) ($3)"
}

head_check() { # head_check <phase> <where: host|cli>
    local h="" rc=0
    if [ "$2" = cli ]; then
        h=$(in_cli python3 "$TOOL" rpc "$RPC_C" chain_getBlockHeight '["finalized"]' --field height 2>>"$LOGS/rpc.log") || rc=$?
    else
        h=$(python3 "$TOOL" rpc "$RPC_H" chain_getBlockHeight '["finalized"]' --field height 2>>"$LOGS/rpc.log") || rc=$?
    fi
    ev chain.head phase="$1" where="$2" ok=$((rc == 0)) height="$h"
}

addr_of() { awk -v r="$1" '$1 == r { print $2 }' "$OUT/roles.txt"; }

account() { # account <phase>: the restricted client's owner account
    local a nonce="" bal="" rc=0
    a=$(addr_of owner)
    nonce=$(python3 "$TOOL" rpc "$RPC_H" get_nonce "[\"$a\"]" 2>>"$LOGS/rpc.log") || rc=$?
    bal=$(python3 "$TOOL" rpc "$RPC_H" get_balance "[\"$a\"]" 2>>"$LOGS/rpc.log") || rc=$?
    ev account phase="$1" who=owner ok=$((rc == 0)) nonce="$nonce" balance="$bal"
}

# node <label> <phase> <where: host|cli> <config: ctl|tcp|quic|plain> <timeout> <sum-node args...>
# Runs one sum-node command to completion (bounded) and sets LAST_RC.
#   ctl    SNIP's defaults: mDNS on, no WAN, no allow-list (the control)
#   tcp    restricted, by CLI flags: relay TCP ports only
#   quic   restricted, by SUM_* environment (as OmniNode does): relay QUIC only
#   plain  no network flags (registration)
node() {
    local label=$1 phase=$2 where=$3 cfg=$4 tmo=$5 rc=0 rpc=$RPC_H
    shift 5
    local store="$WORK/store/$label"
    local -a envs=(RUST_LOG=info) flags=()
    mkdir -p "$store"
    case "$cfg" in
        ctl|plain) ;;
        tcp)
            envs=("RUST_LOG=info,sum_net::swarm=debug")
            flags=(--mdns off --enable-wan --outbound-allow "$ALLOW_TCP" --bootstrap-peer "$BOOT_TCP,$BAIT")
            ;;
        quic)
            envs=("RUST_LOG=info,sum_net::swarm=debug" SUM_MDNS=off SUM_ENABLE_WAN=true
                  "SUM_OUTBOUND_ALLOW=$ALLOW_QUIC" "SUM_BOOTSTRAP_PEERS=$BOOT_QUIC,$BAIT")
            ;;
        *) die "node: unknown config $cfg" ;;
    esac
    [ "$where" = cli ] && rpc=$RPC_C
    # stdout (sum-node's tracing output and its `merkle_root:` / `lifecycle:`
    # lines) goes to <label>.out, stderr (errors) to <label>.log; the report
    # reads the tracing output from both.
    ev proc.start label="$label" phase="$phase" where="$where" mode="$cfg"
    if [ "$where" = cli ]; then
        in_cli "${envs[@]}" timeout -k 5 "$tmo" "$SUM_NODE" --store-dir "$store" --rpc-url "$rpc" \
            --chain-id 1337 ${flags[@]+"${flags[@]}"} "$@" >"$LOGS/$label.out" 2>"$LOGS/$label.log" || rc=$?
    else
        host_env "${envs[@]}" timeout -k 5 "$tmo" "$SUM_NODE" --store-dir "$store" --rpc-url "$rpc" \
            --chain-id 1337 ${flags[@]+"${flags[@]}"} "$@" >"$LOGS/$label.out" 2>"$LOGS/$label.log" || rc=$?
    fi
    ev proc.end label="$label" phase="$phase" rc="$rc"
    LAST_RC=$rc
}

# ingest <label> <phase> <where> <config> <role> <file> <timeout> [ingest-v2 flags...]
ingest() {
    local label=$1 phase=$2 where=$3 cfg=$4 role=$5 file=$6 tmo=$7 root life outcome
    shift 7
    node "$label" "$phase" "$where" "$cfg" "$tmo" --key-file "$KEYS_DIR/$role.seed.hex" \
        ingest-v2 "$WORK/files/$file" --visibility public --exit-status "$@"
    root=$(awk '/^merkle_root: / { print $2; exit }' "$LOGS/$label.out")
    life=$(awk '/^lifecycle: / { print $2; exit }' "$LOGS/$label.out")
    case "$LAST_RC:$life" in
        0:Active) outcome=active ;;
        3:*) outcome=pending ;;
        6:*) outcome=refused ;;
        7:*) outcome=already_registered ;;
        8:*) outcome=unconfirmed ;;
        *) outcome=other ;;
    esac
    if [ "$outcome" = active ] && [ -n "$root" ]; then printf '%s\n' "$root" >"$WORK/roots/$file"; fi
    ev result label="$label" kind=ingest file="$file" outcome="$outcome" root="$root" rc="$LAST_RC"
    echo "$label: $outcome (exit $LAST_RC)"
}

# download <label> <phase> <where> <config> <role> <file> <timeout> <inner timeout>
download() {
    local label=$1 phase=$2 where=$3 cfg=$4 role=$5 file=$6 tmo=$7 inner=$8 root outcome
    local out="$WORK/dl/$label.bin"
    root=$(cat "$WORK/roots/$file" 2>/dev/null || true)
    if [ -z "$root" ]; then
        ev result label="$label" kind=download file="$file" outcome=no_root
        echo "$label: no root recorded for $file; skipped"
        LAST_RC=99
        return 0
    fi
    node "$label" "$phase" "$where" "$cfg" "$tmo" --key-file "$KEYS_DIR/$role.seed.hex" \
        download "$root" --output "$out" --download-timeout-secs "$inner"
    if [ "$LAST_RC" -eq 0 ] && cmp -s "$WORK/files/$file" "$out"; then
        outcome=identical
    elif [ -e "$out" ]; then
        outcome=different
    else
        outcome=missing
    fi
    ev result label="$label" kind=download file="$file" outcome="$outcome" rc="$LAST_RC"
    echo "$label: $outcome (exit $LAST_RC)"
}

# ── setup and teardown ──────────────────────────────────────────────────────

preflight() {
    [ "$(uname -s)" = Linux ] || die "needs Linux (network namespaces)"
    sudo -n true 2>/dev/null || die "needs passwordless sudo"
    local c
    for c in ip nft python3 setpriv timeout ss awk cmp stdbuf; do
        command -v "$c" >/dev/null 2>&1 || S sh -c "command -v $c" >/dev/null 2>&1 || die "missing command: $c"
    done
    if [ "$MODE" = run ]; then
        for c in docker curl git cargo; do command -v "$c" >/dev/null 2>&1 || die "missing command: $c"; done
    fi
    local existing
    existing=$(S ip netns list)
    case " $(printf '%s' "$existing" | awk '{ print $1 }' | tr '\n' ' ') " in
        *" $NS_R "*|*" $NS_C "*) die "namespace $NS_R or $NS_C exists; refusing" ;;
    esac
    existing=$(S ip -4 -o addr show)
    case "$existing" in *" inet 10.79."*) die "this host already has an address in 10.79.0.0/16; refusing" ;; esac
    if S ip link show "$V_HOST" >/dev/null 2>&1; then die "interface $V_HOST exists; refusing"; fi
}

net_up() {
    NET_CREATED=1
    S ip netns add "$NS_R"
    S ip netns add "$NS_C"
    S ip link add "$V_HOST" type veth peer name "$V_RTR"
    S ip link set "$V_RTR" netns "$NS_R"
    S ip link add "$V_CLI" type veth peer name "$V_RC"
    S ip link set "$V_CLI" netns "$NS_C"
    S ip link set "$V_RC" netns "$NS_R"
    S ip addr add "$HOST_IP/30" dev "$V_HOST"
    S ip link set "$V_HOST" up
    S ip route add 10.79.2.0/24 via "$RTR_UP" dev "$V_HOST"

    in_rtr sysctl -qw net.ipv6.conf.all.disable_ipv6=1 net.ipv6.conf.default.disable_ipv6=1 net.ipv4.ip_forward=1
    in_rtr ip link set lo up
    in_rtr ip addr add "$RTR_UP/30" dev "$V_RTR"
    in_rtr ip link set "$V_RTR" up
    in_rtr ip addr add "$RTR_DOWN/24" dev "$V_RC"
    in_rtr ip link set "$V_RC" up
    in_rtr ip route add default via "$HOST_IP" dev "$V_RTR"

    S ip netns exec "$NS_C" sysctl -qw net.ipv6.conf.all.disable_ipv6=1 net.ipv6.conf.default.disable_ipv6=1
    S ip netns exec "$NS_C" ip link set lo up
    S ip netns exec "$NS_C" ip addr add "$CLI_IP/24" dev "$V_CLI"
    S ip netns exec "$NS_C" ip addr add "$PROBE_IP/24" dev "$V_CLI"
    S ip netns exec "$NS_C" ip link set "$V_CLI" up
    S ip netns exec "$NS_C" ip route add default via "$RTR_DOWN" src "$CLI_IP"

    # Counters are named so every snapshot and sample can be compared. Every
    # forwarded packet lands in exactly one of them. The restricted sum-node
    # listens on every address of its namespace, the probe address included,
    # so only flows the probe tool opens (DSCP CS1, conntrack mark 0x79) are
    # counted as probes; any other flow on either address is the node's.
    in_rtr nft -f - <<EOF
table ip snip79 {
    counter relay_pass { }
    counter relay_cut { }
    counter rpc { }
    counter probe { }
    counter client_new_other { }
    counter inbound_new { }
    counter client_other_out { }
    counter client_other_in { }
    counter other { }

    chain prerouting {
        type nat hook prerouting priority dstnat; policy accept;
        ip daddr $VIP tcp dport ${VIP_TCP[0]} dnat to $HOST_IP:${ARCH_TCP[0]}
        ip daddr $VIP tcp dport ${VIP_TCP[1]} dnat to $HOST_IP:${ARCH_TCP[1]}
        ip daddr $VIP tcp dport ${VIP_TCP[2]} dnat to $HOST_IP:${ARCH_TCP[2]}
        ip daddr $VIP udp dport ${VIP_UDP[0]} dnat to $HOST_IP:${ARCH_UDP[0]}
        ip daddr $VIP udp dport ${VIP_UDP[1]} dnat to $HOST_IP:${ARCH_UDP[1]}
        ip daddr $VIP udp dport ${VIP_UDP[2]} dnat to $HOST_IP:${ARCH_UDP[2]}
    }

    # The configured path: every packet, both directions, of a connection
    # first addressed to the relay address. The cut is inserted at the top.
    chain relay {
        counter name relay_pass accept
    }

    chain forward {
        type filter hook forward priority filter; policy accept;
        ct original ip daddr $VIP jump relay
        ip saddr $PROBE_IP ip dscp cs1 ct state new ct mark set 0x79
        ct mark 0x79 counter name probe accept
        ip saddr $CLI_IP ip daddr $HOST_IP tcp dport { $RPC_PORT, $RPC_FWD_PORT } counter name rpc accept
        ip daddr $CLI_IP ip saddr $HOST_IP tcp sport { $RPC_PORT, $RPC_FWD_PORT } counter name rpc accept
        ip saddr { $CLI_IP, $PROBE_IP } ct state new counter name client_new_other accept
        ip daddr { $CLI_IP, $PROBE_IP } ct state new counter name inbound_new accept
        ip saddr { $CLI_IP, $PROBE_IP } counter name client_other_out accept
        ip daddr { $CLI_IP, $PROBE_IP } counter name client_other_in accept
        counter name other accept
    }
}
EOF
    {
        echo "== host"; S ip -4 addr show dev "$V_HOST"; ip -4 route show
        echo "== $NS_R"; in_rtr ip -4 addr; in_rtr ip -4 route; in_rtr nft list table ip snip79
        echo "== $NS_C"; S ip netns exec "$NS_C" ip addr; S ip netns exec "$NS_C" ip route
    } >"$OUT/topology.txt" 2>&1
    ev net.ready vip="$VIP" host_ip="$HOST_IP" cli_ip="$CLI_IP" probe_ip="$PROBE_IP"

    # Rule changes in the router, with their handles, timestamped as they happen.
    ( in_rtr stdbuf -oL nft -a monitor rules 2>&1 | while IFS= read -r line; do
          printf '%s %s\n' "$(now)" "$line"
      done >>"$OUT/nft-monitor.log" ) &
    MONITOR_PID=$!
    # The whole router table every second.
    ( while :; do
          ts=$(now)
          j=$(in_rtr nft -j list table ip snip79 2>/dev/null) || j=null
          printf '{"ts":%s,"nft":%s}\n' "$ts" "${j:-null}" >>"$OUT/samples.jsonl"
          sleep 1
      done ) &
    sleep 1
}

cleanup() {
    local status=$? ns pids rs pid
    set +e
    trap - EXIT INT TERM
    # Background jobs of this shell first (sampler, restricted attempts), so
    # nothing starts a new process while the rest is torn down.
    for pid in $(jobs -p); do kill "$pid" 2>/dev/null; done
    if [ "$NET_CREATED" = 1 ]; then
        for ns in "$NS_C" "$NS_R"; do
            pids=$(S ip netns pids "$ns" 2>/dev/null | tr '\n' ' ')
            # shellcheck disable=SC2086  # a list of pids
            if [ -n "${pids// /}" ]; then S kill $pids 2>/dev/null; fi
        done
    fi
    for pid in $ARCHIVE_PIDS $PC_LISTENER $FORWARDER_PID; do kill "$pid" 2>/dev/null; done
    sleep 2
    if [ "$NET_CREATED" = 1 ]; then
        for ns in "$NS_C" "$NS_R"; do
            pids=$(S ip netns pids "$ns" 2>/dev/null | tr '\n' ' ')
            # shellcheck disable=SC2086  # a list of pids
            if [ -n "${pids// /}" ]; then S kill -9 $pids 2>/dev/null; fi
        done
    fi
    for pid in $ARCHIVE_PIDS $PC_LISTENER $FORWARDER_PID $MONITOR_PID; do kill -9 "$pid" 2>/dev/null; done
    wait 2>/dev/null
    if [ "$NET_CREATED" = 1 ]; then
        S ip netns del "$NS_C" 2>/dev/null
        S ip netns del "$NS_R" 2>/dev/null
        S ip link del "$V_HOST" 2>/dev/null
    fi
    if [ "$DEVNET_STARTED" = 1 ]; then
        if [ "$MAIN_DONE" != 1 ]; then
            "${COMPOSE[@]}" logs --no-color --tail 300 >"$OUT/devnet-failure.log" 2>&1
        fi
        "${COMPOSE[@]}" down -v --remove-orphans >/dev/null 2>&1
    fi
    if [ "$MODE" = run ] && [ -n "${SUMCHAIN_DIR:-}" ] && [ "${DEVNET_CREATED:-0}" = 1 ]; then
        rm -rf "$SUMCHAIN_DIR/devnet"
    fi
    [ -n "$KEYS_DIR" ] && rm -rf "$KEYS_DIR"
    [ -n "$WORK" ] && rm -rf "$WORK"
    if [ -f "$OUT/events.jsonl" ]; then
        if [ "$MAIN_DONE" = 1 ]; then ev run.end status=complete; else ev run.end status="aborted-exit-$status"; fi
        python3 "$TOOL" report "$OUT"
        rs=$?
        echo "evidence: $OUT"
        if [ "$MAIN_DONE" = 1 ]; then exit "$rs"; fi
    fi
    if [ "$status" -eq 0 ]; then status=2; fi
    exit "$status"
}

positive_controls() {
    local d n r met
    PC_FAILED=0
    ev phase name=positive-controls state=begin
    python3 "$TOOL" listen-tcp --host "$HOST_IP" \
        --ports "${ARCH_TCP[0]},${ARCH_TCP[1]},${ARCH_TCP[2]},$RPC_FWD_PORT" --seconds 600 \
        >"$LOGS/pc-listener.log" 2>&1 &
    PC_LISTENER=$!
    wait_listen tcp "$RPC_FWD_PORT" 20 || die "positive-control listener did not start"

    snap pc-0
    met=1
    probe pc cli vip ok; met=$((met & PROBE_MET))
    probe pc cli vip2 ok; met=$((met & PROBE_MET))
    probe pc cli vip3 ok; met=$((met & PROBE_MET))
    snap pc-1
    d=$(cdelta pc-0 pc-1 relay_pass); n=$(cdelta pc-0 pc-1 client_new_other)
    pc relay-path-forwards $((met && d > 0 && n == 0)) "3 TCP connections via the relay address: connected=$met, relay_pass +$d packets, client_new_other +$n"

    udp_probe pc cli
    snap pc-2
    d=$(cdelta pc-1 pc-2 relay_pass); n=$(cdelta pc-1 pc-2 client_new_other)
    pc relay-udp-forwards $((d >= 9 && n == 0)) "9 datagrams to the relay UDP ports: relay_pass +$d packets, client_new_other +$n"

    probe pc cli direct ok; met=$PROBE_MET
    snap pc-3
    n=$(cdelta pc-2 pc-3 client_new_other); d=$(cdelta pc-2 pc-3 relay_pass)
    pc bypass-detector $((met && n >= 1 && d == 0)) "client address -> archive's direct address: connected=$met, client_new_other +$n, relay_pass +$d"

    probe pc cli rpc ok; met=$PROBE_MET
    snap pc-4
    r=$(cdelta pc-3 pc-4 rpc); n=$(cdelta pc-3 pc-4 client_new_other)
    pc rpc-accounted $((met && r > 0 && n == 0)) "client address -> RPC port: connected=$met, rpc +$r, client_new_other +$n"

    met=1
    probe pc probe vip ok; met=$((met & PROBE_MET))
    probe pc probe direct ok; met=$((met & PROBE_MET))
    snap pc-5
    r=$(cdelta pc-4 pc-5 probe); n=$(cdelta pc-4 pc-5 client_new_other)
    pc probe-accounted $((met && r > 0 && n == 0)) "probe address -> relay and direct: connected=$met, probe +$r, client_new_other +$n"

    probe pc probe direct ok 0; met=$PROBE_MET
    snap pc-5b
    r=$(cdelta pc-5 pc-5b probe); n=$(cdelta pc-5 pc-5b client_new_other)
    pc unmarked-probe-address-is-client $((met && r == 0 && n >= 1)) "probe address -> direct without the probe mark: connected=$met, probe +$r, client_new_other +$n (the restricted node's traffic on the probe address is not hidden as probe traffic)"

    cut_on rehearsal
    met=1
    probe pc-cut cli vip fail; met=$((met & PROBE_MET))
    udp_probe pc-cut cli
    local sel=1
    probe pc-cut probe direct ok; sel=$((sel & PROBE_MET))
    probe pc-cut cli rpc ok; sel=$((sel & PROBE_MET))
    cut_off rehearsal
    d=$(cdelta rehearsal-cut-start rehearsal-cut-end relay_pass)
    r=$(cdelta rehearsal-cut-start rehearsal-cut-end relay_cut)
    pc cut-drops-relay $((met && d == 0 && r >= 10)) "during a rehearsal cut: relay TCP refused=$met, relay_pass +$d, relay_cut +$r packets"
    pc cut-is-selective "$sel" "during the rehearsal cut the direct address and the RPC port stayed reachable: $sel"

    probe pc cli vip ok; met=$PROBE_MET
    snap pc-6
    d=$(cdelta rehearsal-restored pc-6 relay_pass)
    pc restore-reopens $((met && d > 0)) "after removal: relay TCP connected=$met, relay_pass +$d"

    sleep 1
    if grep -q 'relay_cut' "$OUT/nft-monitor.log" 2>/dev/null \
        && grep -q "delete rule ip snip79 relay handle $CUT_HANDLE" "$OUT/nft-monitor.log" 2>/dev/null; then
        ev pc name=monitor-sees-cut ok=1 detail="insert and delete of handle $CUT_HANDLE logged"
    else
        ev pc name=monitor-sees-cut ok=0 detail="nft monitor did not log both changes (supplementary)"
    fi

    kill "$PC_LISTENER" 2>/dev/null || true
    wait "$PC_LISTENER" 2>/dev/null || true
    PC_LISTENER=""
    ev phase name=positive-controls state=end
}

# ── run: devnet, archives, phases ────────────────────────────────────────────

provision_devnet() {
    : "${SUMCHAIN_DIR:?set SUMCHAIN_DIR to the sum-chain checkout}"
    : "${SUMCHAIN_COMMIT:?set SUMCHAIN_COMMIT to the expected full chain commit}"
    SUMCHAIN_DIR="$(cd "$SUMCHAIN_DIR" && pwd)"
    COMPOSE=(docker compose -p snip-route-cut -f "$SUMCHAIN_DIR/deploy/snip-local-mirror.yaml")
    local head
    head="$(git -C "$SUMCHAIN_DIR" rev-parse HEAD)"
    [ "$head" = "$SUMCHAIN_COMMIT" ] || die "chain checkout is at $head, expected $SUMCHAIN_COMMIT"
    [ ! -e "$SUMCHAIN_DIR/devnet" ] || die "$SUMCHAIN_DIR/devnet already exists; refusing to touch it"

    echo "== devnet: provision at chain commit $SUMCHAIN_COMMIT (as scripts/local-mirror-e2e.sh)"
    DEVNET_CREATED=1
    (
        cd "$SUMCHAIN_DIR"
        mkdir -m 0700 devnet
        cargo run --locked --bin setup-local-testnet -- \
            --mode topology --validator-count 5 --output-dir devnet
    )
    chmod 0644 "$SUMCHAIN_DIR"/devnet/keys/validator*.json

    echo "== devnet: build and start the five validators"
    DEVNET_STARTED=1
    GIT_HASH="$SUMCHAIN_COMMIT" "${COMPOSE[@]}" up -d --build --wait --wait-timeout 300
    local deadline=$(( $(date +%s) + 300 ))
    until curl -fsS http://127.0.0.1:8546/ready >/dev/null 2>&1; do
        [ "$(date +%s)" -lt "$deadline" ] || die "devnet not ready within 300 s"
        sleep 2
    done

    # SNIP role seeds from the devnet's funded roles (mapping as in
    # scripts/local-mirror-e2e.sh), into a 0700 directory outside the
    # evidence; the public addresses go to roles.txt.
    python3 - "$SUMCHAIN_DIR/devnet" "$KEYS_DIR" "$OUT/roles.txt" <<'PY'
import json
import os
import sys

devnet, dst, roles_out = sys.argv[1], sys.argv[2], sys.argv[3]
roles = {
    "owner": "client",
    "recipient": "verifier",
    "third_party": "funder",
    "archive_1": "archive1",
    "archive_2": "archive2",
    "archive_3": "archive3",
}
with open(os.path.join(devnet, "manifest.json")) as f:
    manifest = json.load(f)
if manifest.get("chain_id") != 1337:
    sys.exit(f"refusing: chain id {manifest.get('chain_id')!r} is not the synthetic devnet's 1337")
addresses = {r["name"]: r["address"] for r in manifest["roles"]}
with open(roles_out, "w") as out:
    for snip_role, chain_role in roles.items():
        with open(os.path.join(devnet, "keys", chain_role + ".json")) as f:
            seed = bytes(json.load(f))
        if len(seed) != 32:
            sys.exit(f"{chain_role}: seed is {len(seed)} bytes, expected 32")
        path = os.path.join(dst, snip_role + ".seed.hex")
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write(seed.hex() + "\n")
        out.write(f"{snip_role} {addresses[chain_role]}\n")
print(f"wrote {len(roles)} role seed files")
PY
}

client_rpc_setup() {
    local mode
    if [ -n "${ROUTECUT_CLIENT_RPC_URL:-}" ]; then
        RPC_C=$ROUTECUT_CLIENT_RPC_URL
        mode=configured
    elif in_cli python3 "$TOOL" rpc "http://$HOST_IP:$RPC_PORT" chain_id >/dev/null 2>>"$LOGS/rpc.log"; then
        RPC_C="http://$HOST_IP:$RPC_PORT"
        mode=published-port
    else
        # Docker's published port is not reachable from the namespace here;
        # forward the host's loopback RPC instead. Either way the RPC is
        # outside SNIP's policy and outside the cut.
        python3 "$TOOL" forward --listen "$HOST_IP:$RPC_FWD_PORT" --to "127.0.0.1:$RPC_PORT" \
            >"$LOGS/rpc-forwarder.log" 2>&1 &
        FORWARDER_PID=$!
        wait_listen tcp "$RPC_FWD_PORT" 10 || die "RPC forwarder did not start"
        RPC_C="http://$HOST_IP:$RPC_FWD_PORT"
        mode=forwarder
    fi
    in_cli python3 "$TOOL" rpc "$RPC_C" chain_id >/dev/null || die "chain RPC not reachable from the client namespace at $RPC_C"
    ev rpc.client url="$RPC_C" mode="$mode"
    echo "client namespace chain RPC: $RPC_C ($mode)"
}

register_archives() {
    local i a rec
    for i in 1 2 3; do
        a=$(addr_of "archive_$i")
        rec=$(python3 "$TOOL" rpc "$RPC_H" storage_getNodeRecord "[\"$a\"]") || die "storage_getNodeRecord failed"
        if [ "$rec" = null ]; then
            node "register-archive-$i" setup host plain 180 --key-file "$KEYS_DIR/archive_$i.seed.hex" register-node
            [ "$LAST_RC" -eq 0 ] || die "register-node for archive_$i failed (see $LOGS/register-archive-$i.log)"
        fi
    done
    local deadline=$(( $(date +%s) + 120 )) h c=0
    while :; do
        h=$(python3 "$TOOL" rpc "$RPC_H" chain_getBlockHeight '["finalized"]' --field height) || h=""
        if [ -n "$h" ]; then
            c=$(python3 "$TOOL" rpc "$RPC_H" storage_getActiveNodesAtHeight "[$h]" --count-where role=ArchiveNode) || c=0
        fi
        [ "$c" -ge 3 ] && break
        [ "$(date +%s)" -lt "$deadline" ] || die "chain shows $c active archives after 120 s, expected 3"
        sleep 2
    done
    ev archives.registered active="$c" height="$h"
}

start_archives() {
    local i pid
    for i in 1 2 3; do
        mkdir -p "$WORK/store/archive-$i"
        # `env` directly, not a shell function: `env` execs sum-node, so $! is
        # the archive's own pid and cleanup can stop it.
        env -i PATH=/usr/bin:/bin NO_COLOR=1 RUST_LOG=info "$SUM_NODE" --key-file "$KEYS_DIR/archive_$i.seed.hex" \
            --store-dir "$WORK/store/archive-$i" --rpc-url "$RPC_H" --chain-id 1337 \
            --enable-wan --tcp-port "${ARCH_TCP[$((i - 1))]}" --udp-port "${ARCH_UDP[$((i - 1))]}" \
            listen >"$LOGS/archive-$i.log" 2>&1 &
        ARCHIVE_PIDS="$ARCHIVE_PIDS $!"
    done
    for i in 1 2 3; do
        wait_listen tcp "${ARCH_TCP[$((i - 1))]}" 60 || die "archive $i not listening on TCP ${ARCH_TCP[$((i - 1))]}"
        wait_listen udp "${ARCH_UDP[$((i - 1))]}" 60 || die "archive $i not listening on UDP ${ARCH_UDP[$((i - 1))]}"
        pid=""
        for _ in $(seq 1 30); do
            pid=$(awk '/loaded L1 keypair/ { if (match($0, /12D3KooW[1-9A-HJ-NP-Za-km-z]+/)) { print substr($0, RSTART, RLENGTH); exit } }' \
                "$LOGS/archive-$i.log")
            [ -n "$pid" ] && break
            sleep 1
        done
        [ -n "$pid" ] || die "archive $i: no peer id in its log"
        eval "PEER_$i=\$pid"
        ev peer archive="$i" peer_id="$pid" tcp="${ARCH_TCP[$((i - 1))]}" udp="${ARCH_UDP[$((i - 1))]}"
    done
    # The restricted configurations. The bait is the archives' direct
    # addresses, which stay routable; the allow-list must keep them unused.
    ALLOW_TCP="/ip4/$VIP/tcp/${VIP_TCP[0]},/ip4/$VIP/tcp/${VIP_TCP[1]},/ip4/$VIP/tcp/${VIP_TCP[2]}"
    ALLOW_QUIC="/ip4/$VIP/udp/${VIP_UDP[0]}/quic-v1,/ip4/$VIP/udp/${VIP_UDP[1]}/quic-v1,/ip4/$VIP/udp/${VIP_UDP[2]}/quic-v1"
    BOOT_TCP="/ip4/$VIP/tcp/${VIP_TCP[0]}/p2p/$PEER_1,/ip4/$VIP/tcp/${VIP_TCP[1]}/p2p/$PEER_2,/ip4/$VIP/tcp/${VIP_TCP[2]}/p2p/$PEER_3"
    BOOT_QUIC="/ip4/$VIP/udp/${VIP_UDP[0]}/quic-v1/p2p/$PEER_1,/ip4/$VIP/udp/${VIP_UDP[1]}/quic-v1/p2p/$PEER_2,/ip4/$VIP/udp/${VIP_UDP[2]}/quic-v1/p2p/$PEER_3"
    BAIT="/ip4/$HOST_IP/tcp/${ARCH_TCP[0]}/p2p/$PEER_1,/ip4/$HOST_IP/tcp/${ARCH_TCP[1]}/p2p/$PEER_2,/ip4/$HOST_IP/tcp/${ARCH_TCP[2]}/p2p/$PEER_3"
    BAIT="$BAIT,/ip4/$HOST_IP/udp/${ARCH_UDP[0]}/quic-v1/p2p/$PEER_1,/ip4/$HOST_IP/udp/${ARCH_UDP[1]}/quic-v1/p2p/$PEER_2,/ip4/$HOST_IP/udp/${ARCH_UDP[2]}/quic-v1/p2p/$PEER_3"
    ev config allow_tcp="$ALLOW_TCP" allow_quic="$ALLOW_QUIC" boot_tcp="$BOOT_TCP" boot_quic="$BOOT_QUIC" bait="$BAIT"
    sleep 5   # mDNS settle for the control client, as the local-mirror suite does
}

make_files() {
    local f
    mkdir -p "$WORK/files" "$WORK/roots" "$WORK/dl"
    for f in F_ctl0 F_r_tcp F_r_quic F_mid F_cut F_post; do
        { printf 'snip79 route-cut %s %s\n' "$f" "$(now)"; head -c "$FILE_BYTES" /dev/urandom; } >"$WORK/files/$f"
    done
}

phase_baseline() {
    echo "== phase 1: baseline (no cut)"
    ev phase name=baseline state=begin
    snap base_start
    probe baseline probe vip ok
    probe baseline probe direct ok
    ingest ctl-base-ingest baseline host ctl third_party F_ctl0 300
    download ctl-base-dl baseline host ctl third_party F_ctl0 180 150
    ingest rc-base-tcp-ingest baseline cli tcp owner F_r_tcp 300
    ingest rc-base-quic-ingest baseline cli quic owner F_r_quic 300
    download rc-base-tcp-dl baseline cli tcp recipient F_r_quic 180 150
    download rc-base-quic-dl baseline cli quic recipient F_ctl0 180 150
    download ctl-base-dl2 baseline host ctl third_party F_r_tcp 180 150
    head_check baseline host
    account baseline_end
    snap base_end
    ev phase name=baseline state=end
}

# Restricted downloads, back to back, alternating TCP and QUIC, until the next
# one could not end by $1 (epoch seconds).
restricted_cut_downloads() {
    local stop=$1 n=0 cfg file
    while [ $(( $(date +%s) + CUT_ATTEMPT_SECS )) -le "$stop" ]; do
        n=$((n + 1))
        if [ $((n % 2)) -eq 1 ]; then cfg=tcp; file=F_ctl0; else cfg=quic; file=F_r_tcp; fi
        download "rc-cut-dl$n" cut cli "$cfg" recipient "$file" "$CUT_ATTEMPT_SECS" $((CUT_ATTEMPT_SECS - 10))
    done
}

phase_cut() {
    local plan_end end_ctl_at stop bg_dl bg_ing mid
    echo "== phase 2: cut the configured path for $CUT_SECS s"
    ev phase name=cut state=begin
    cut_on main
    plan_end=$(add_secs "$CUT_T0" "$CUT_SECS")
    end_ctl_at=$(add_secs "$CUT_T0" $((CUT_SECS - END_LEAD)))
    stop=$(( ${CUT_T0%%.*} + CUT_SECS - 8 ))

    probe cut-start probe vip fail
    probe cut-start probe direct ok
    udp_probe cut-start probe
    head_check cut-start cli

    restricted_cut_downloads "$stop" >>"$LOGS/cut-restricted.txt" 2>&1 &
    bg_dl=$!
    ingest rc-cut-ingest cut cli quic owner F_cut 60 >>"$LOGS/cut-restricted.txt" 2>&1 &
    bg_ing=$!

    ev control check=start state=begin
    head_check cut-ctl-start host
    download ctl-cut-start-dl cut host ctl third_party F_r_tcp 60 45
    ev control check=start state=end

    # Supplementary: the control also writes during the cut.
    ingest ctl-cut-ingest cut host ctl third_party F_mid 85 --activation-wait-secs 70

    sleep_until "$end_ctl_at"
    ev control check=end state=begin
    head_check cut-ctl-end host
    mid=F_ctl0
    [ -s "$WORK/roots/F_mid" ] && mid=F_mid
    download ctl-cut-end-dl cut host ctl third_party "$mid" 60 45
    ev control check=end state=end
    head_check cut-end cli
    probe cut-end probe vip fail
    probe cut-end probe direct ok

    # Every restricted attempt is bounded and ends before the planned end.
    # Should one still run, the cut stays in place until it has ended.
    wait "$bg_dl" || true
    wait "$bg_ing" || true
    account cut_end
    sleep_until "$plan_end"
    cut_off main
    echo "cut held $(awk -v a="$CUT_T0" -v b="$CUT_T1" 'BEGIN { printf "%.3f", b - a }') s"
    ev phase name=cut state=end
}

phase_restore() {
    local mid=F_ctl0
    echo "== phase 3: restoration"
    ev phase name=restore state=begin
    [ -s "$WORK/roots/F_mid" ] && mid=F_mid
    for _ in 1 2 3 4 5; do
        probe restore probe vip ok
        [ "$PROBE_MET" = 1 ] && break
        sleep 1
    done
    download rc-rec-tcp-dl restore cli tcp recipient "$mid" "$RECOVERY_SECS" $((RECOVERY_SECS - 10))
    download rc-rec-quic-dl restore cli quic recipient F_r_tcp 180 150
    ev phase name=restore state=end
}

phase_post() {
    echo "== phase 4: transfers after restoration"
    ev phase name=post state=begin
    ingest rc-post-quic-ingest post cli quic owner F_cut 300
    ingest rc-post-tcp-ingest post cli tcp owner F_post 300
    download rc-post-tcp-dl post cli tcp recipient F_cut 180 150
    download ctl-post-dl post host ctl third_party F_post 180 150
    head_check post host
    account post_end
    snap post_end
    ev phase name=post state=end
}

record_params() {
    local snip_commit kernel nftv sumv=""
    snip_commit=$(git -C "$SNIP_DIR" rev-parse HEAD)
    kernel=$(uname -r)
    nftv=$(S nft --version 2>&1 | sed -n 1p)
    if [ -n "$SUM_NODE" ]; then sumv=$("$SUM_NODE" --version 2>&1 | sed -n 1p); fi
    ev run.params mode="$MODE" cut_secs="$CUT_SECS" end_lead="$END_LEAD" recovery_secs="$RECOVERY_SECS" \
        file_bytes="$FILE_BYTES" bypass_bytes_max="$BYPASS_BYTES_MAX" snip_commit="$snip_commit" \
        sumchain_commit="${SUMCHAIN_COMMIT:-}" sum_node_version="$sumv" kernel="$kernel" nft_version="$nftv" \
        vip="$VIP" host_ip="$HOST_IP" cli_ip="$CLI_IP" probe_ip="$PROBE_IP"
}

# ── main ────────────────────────────────────────────────────────────────────

mkdir -p "$OUT" "$LOGS" "$OUT/nft"
[ ! -s "$OUT/events.jsonl" ] || die "$OUT already holds a run; choose another ROUTECUT_OUT"
: >"$OUT/events.jsonl"
trap cleanup EXIT
trap 'exit 130' INT TERM

preflight

if [ "$MODE" = selftest ]; then
    record_params
    net_up
    positive_controls
    MAIN_DONE=1
    exit 0   # cleanup writes the report and exits with its verdict
fi

KEYS_DIR="$(mktemp -d)"
chmod 0700 "$KEYS_DIR"
WORK="$(mktemp -d)"
mkdir -p "$WORK/store"

if [ -z "$SUM_NODE" ]; then
    echo "== build sum-node (release)"
    (cd "$SNIP_DIR" && cargo build --locked --release -p sum-node --bin sum-node)
    SUM_NODE="${CARGO_TARGET_DIR:-$SNIP_DIR/target}/release/sum-node"
fi
[ -x "$SUM_NODE" ] || die "sum-node not found at $SUM_NODE"

provision_devnet
record_params
net_up
positive_controls
[ "$PC_FAILED" = 0 ] || echo "route-cut: a positive control failed; continuing so the report shows everything" >&2
client_rpc_setup
register_archives
start_archives
make_files
phase_baseline
phase_cut
phase_restore
phase_post
MAIN_DONE=1
