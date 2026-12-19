#!/usr/bin/env bash
# arm64-systemd-acceptance.sh — native arm64 acceptance of a PUBLISHED SNIP
# release, with sum-node run as a systemd service (SNIP #58).
#
# Usage (from the repository root, on Linux aarch64 with systemd as PID 1
# and passwordless sudo, e.g. a GitHub-hosted ubuntu-24.04-arm runner):
#   scripts/arm64-systemd-acceptance.sh <tag>
#
# Nothing is built: every binary comes from the release's own assets.
# Steps, each fail-closed; a failed step skips the steps that need it:
#   1. Install. <tag> is published (not a draft), flagged pre-release
#      exactly when it is an rc, and carries exactly the four assets. They
#      are downloaded from the public release URLs. SHA256SUMS must verify;
#      the linux-aarch64 tarball's SHA-256 must equal its SHA256SUMS line,
#      the digest the release API reports (when it reports one) and
#      SNIP_EXPECT_AARCH64_SHA256 (when set).
#      scripts/verify-release-assets.sh then checks the asset set, layout,
#      `sum-node --version` and that install.sh is the tag's own. Finally
#      the published install.sh installs the release to /usr/local, and the
#      installed binaries must be byte-identical to the verified tarball's.
#   2. `file`: both installed binaries are static ELF aarch64 (no program
#      interpreter, no DT_NEEDED); `sum-node --version` prints exactly
#      "sum-node <version>".
#   3. Read-only smoke: `e2e-helper smoke --rpc-url <URL> --require-v2`,
#      two read RPC methods (#24 § 2.3). No key; nothing is written.
#   4. systemd. Installs a unit that runs `sum-node listen` with no key file
#      (it can sign nothing), `--mdns off`, no `--enable-wan` and
#      `--outbound-allow 127.0.0.1`, so it discovers and dials no peers.
#      Without a key it starts no chain workers and makes no RPC call; its
#      only writes are to its own state directory. Then it checks that the
#      unit is enabled, starts it, and checks that it is still active with
#      the same main PID, as a non-root user, after SNIP_HOLD_SECS. The
#      journal must hold the expected start-up lines and no ERROR or panic.
#      The unit stops with SIGINT, the node's own graceful-shutdown signal:
#      the stop must end in exit status 0 with Result=success, before the
#      stop timeout, with the node's shutdown lines in the journal.
#
# This is a GitHub-hosted arm64 VM, not robot hardware. Physical robot
# deployment testing is a separate, non-blocking record.
#
# Environment:
#   SNIP_EXPECT_AARCH64_SHA256  optional; required SHA-256 of the
#                               linux-aarch64 tarball (64 lowercase hex)
#   SNIP_HOLD_SECS              seconds the service must stay up (default
#                               60; 10..1800)
#   SNIP_RPC_URL                read-only smoke endpoint (default
#                               https://rpc.sumchain.io)
#   SNIP_EXPECT_CHAIN_ID (1)  SNIP_EXPECT_R (3)  SNIP_EXPECT_V2_FROM (5200000)
#   SNIP_EXPECT_BLOCK_TIME_MS (3000)  SNIP_EXPECT_FINALITY_DEPTH (6)
#   GH_TOKEN                    read-only token for the release API (gh api)
#
# Prints a report on stdout (also appended to $GITHUB_STEP_SUMMARY when
# set). Exit 0 = PASS, 1 = a check failed, 2 = usage error or wrong host.

set -uo pipefail

REPO="SUM-INNOVATION/Storage-Node-Interface-Protocol"
PREFIX=/usr/local
UNIT=sum-node-acceptance.service
STATE_NAME=sum-node-acceptance
STOP_TIMEOUT=30
HOLD_SECS="${SNIP_HOLD_SECS:-60}"
RPC_URL="${SNIP_RPC_URL:-https://rpc.sumchain.io}"
EXPECT_SHA="${SNIP_EXPECT_AARCH64_SHA256:-}"
EXPECT_CHAIN_ID="${SNIP_EXPECT_CHAIN_ID:-1}"
EXPECT_R="${SNIP_EXPECT_R:-3}"
EXPECT_V2_FROM="${SNIP_EXPECT_V2_FROM:-5200000}"
EXPECT_BLOCK_TIME_MS="${SNIP_EXPECT_BLOCK_TIME_MS:-3000}"
EXPECT_FINALITY_DEPTH="${SNIP_EXPECT_FINALITY_DEPTH:-6}"
export LC_ALL=C

usage() {
    sed -n '5,7p' "$0" | sed 's/^# \{0,1\}//' >&2
    exit 2
}
die() {
    echo "error: $*" >&2
    exit 2
}

[ $# -eq 1 ] || usage
TAG=$1
case "$TAG" in
    v[0-9]*.[0-9]*.[0-9]*-rc[0-9]*) WANT_PRE=true ;;
    v[0-9]*.[0-9]*.[0-9]*) WANT_PRE=false ;;
    *) die "tag '$TAG' does not match vX.Y.Z or vX.Y.Z-rcN" ;;
esac
VERSION=${TAG#v}
case "$HOLD_SECS" in '' | *[!0-9]*) die "SNIP_HOLD_SECS must be a whole number of seconds" ;; esac
[ "$HOLD_SECS" -ge 10 ] && [ "$HOLD_SECS" -le 1800 ] || die "SNIP_HOLD_SECS must be 10..1800"
if [ -n "$EXPECT_SHA" ]; then
    case "$EXPECT_SHA" in *[!0-9a-f]*) die "SNIP_EXPECT_AARCH64_SHA256 must be lowercase hex" ;; esac
    [ "${#EXPECT_SHA}" -eq 64 ] || die "SNIP_EXPECT_AARCH64_SHA256 must be 64 hex characters"
fi

[ "$(uname -s)" = Linux ] && [ "$(uname -m)" = aarch64 ] ||
    die "must run natively on Linux aarch64 (this is $(uname -s) $(uname -m))"
[ "$(ps -p 1 -o comm= 2>/dev/null)" = systemd ] || die "PID 1 is not systemd"
sudo -n true 2>/dev/null || die "needs passwordless sudo (to install to $PREFIX and manage the unit)"
for tool in curl gh jq sha256sum file readelf git systemctl journalctl; do
    command -v "$tool" >/dev/null 2>&1 || die "missing tool: $tool"
done
[ -x scripts/verify-release-assets.sh ] || die "run from the repository root"

ARM_TARBALL="snip-${TAG}-linux-aarch64.tar.gz"
X86_TARBALL="snip-${TAG}-linux-x86_64.tar.gz"
ROOT_NAME="snip-${TAG}-linux-aarch64"
BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"

WORK=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/snip-arm64.XXXXXX") || exit 1
ASSETS=$WORK/assets
mkdir "$ASSETS" "$WORK/x" || exit 1
UNIT_INSTALLED=0

cleanup() {
    if [ "$UNIT_INSTALLED" -eq 1 ]; then
        sudo systemctl stop "$UNIT" >/dev/null 2>&1 || true
        sudo systemctl disable "$UNIT" >/dev/null 2>&1 || true
    fi
    rm -rf "${WORK:?}"
}
trap cleanup EXIT

FAILED=0
RESULTS=""
FAILURES=""
EVIDENCE=""

result() { RESULTS="${RESULTS}$1"$'\n'; }
fail() {
    FAILED=1
    FAILURES="${FAILURES}$1"$'\n'
}
# evidence <title> <text>: a block for the report.
evidence() { EVIDENCE="${EVIDENCE}--- $1"$'\n'"$2"$'\n\n'; }
# check <description> <command...>: run, record pass or fail.
check() {
    local what=$1
    shift
    if "$@"; then
        result "  pass  $what"
        return 0
    fi
    result "  FAIL  $what"
    fail "$what"
    return 1
}

# ── Step 1: the published release, verified, installed ───────────────────────

STEP1=FAIL
step1() {
    local meta=$WORK/release.json names want api_digest sums_line actual peeled ok=0
    if ! gh api "repos/${REPO}/releases/tags/${TAG}" >"$meta" 2>"$WORK/gh.err"; then
        result "  FAIL  release API: GET repos/${REPO}/releases/tags/${TAG}"
        fail "release API: $(tr '\n' ' ' <"$WORK/gh.err")"
        return 1
    fi
    evidence "release (API)" "$(jq -r '"tag: \(.tag_name)\ndraft: \(.draft)\nprerelease: \(.prerelease)\npublished_at: \(.published_at)\nassets:", (.assets[] | "  \(.name)  \(.size) bytes  \(.digest // "no digest reported")")' "$meta")"
    check "release is published (draft=false)" test "$(jq -r .draft "$meta")" = false || ok=1
    check "release pre-release flag is $WANT_PRE" test "$(jq -r .prerelease "$meta")" = "$WANT_PRE" || ok=1
    names=$(jq -r '.assets[].name' "$meta" | sort)
    want=$(printf '%s\n' SHA256SUMS install.sh "$X86_TARBALL" "$ARM_TARBALL" | sort)
    check "release carries exactly the four assets" test "$names" = "$want" || return 1

    local a
    for a in SHA256SUMS install.sh "$X86_TARBALL" "$ARM_TARBALL"; do
        if ! curl -fsSL --retry 3 -o "$ASSETS/$a" "$BASE_URL/$a"; then
            check "download $BASE_URL/$a" false
            return 1
        fi
    done
    result "  pass  downloaded the four assets from $BASE_URL/"

    evidence "SHA256SUMS (published)" "$(cat "$ASSETS/SHA256SUMS")"
    (cd "$ASSETS" && sha256sum --strict -c SHA256SUMS) >"$WORK/sums.log" 2>&1
    local rc=$?
    evidence "sha256sum --strict -c SHA256SUMS" "$(cat "$WORK/sums.log")"
    check "sha256sum -c SHA256SUMS: both tarballs OK" \
        test "$rc:$(grep -c ': OK$' "$WORK/sums.log")" = "0:2" || ok=1

    actual=$(sha256sum "$ASSETS/$ARM_TARBALL" | awk '{print $1}')
    sums_line=$(awk -v n="$ARM_TARBALL" '$2 == n || $2 == "*" n {print $1}' "$ASSETS/SHA256SUMS")
    api_digest=$(jq -r --arg n "$ARM_TARBALL" '.assets[] | select(.name == $n) | .digest // empty' "$meta")
    evidence "linux-aarch64 tarball SHA-256" "computed:        $actual
SHA256SUMS line: ${sums_line:-<missing>}
release API:     ${api_digest:-<not reported>}
expected input:  ${EXPECT_SHA:-<not given>}"
    check "aarch64 tarball SHA-256 equals its SHA256SUMS line" test "$actual" = "$sums_line" || ok=1
    if [ -n "$api_digest" ]; then
        check "aarch64 tarball SHA-256 equals the release API digest" test "sha256:$actual" = "$api_digest" || ok=1
    else
        result "  note  release API reports no asset digest; not compared"
    fi
    if [ -n "$EXPECT_SHA" ]; then
        check "aarch64 tarball SHA-256 equals SNIP_EXPECT_AARCH64_SHA256" test "$actual" = "$EXPECT_SHA" || ok=1
    fi
    [ "$ok" -eq 0 ] || return 1

    # The tag's own install.sh, for verify-release-assets.sh check 7.
    if ! git fetch --quiet --no-tags --depth=1 "https://github.com/${REPO}.git" "refs/tags/${TAG}" 2>"$WORK/fetch.err" ||
        ! git show "FETCH_HEAD:scripts/install.sh" >"$WORK/tag-install.sh" 2>>"$WORK/fetch.err"; then
        check "fetch ${TAG}'s scripts/install.sh" false
        fail "$(cat "$WORK/fetch.err")"
        return 1
    fi
    peeled=$(git rev-parse 'FETCH_HEAD^{commit}')
    evidence "tag" "${TAG} -> commit ${peeled}"
    scripts/verify-release-assets.sh "$ASSETS" "$TAG" "$WORK/tag-install.sh" >"$WORK/verify.log" 2>&1
    rc=$?
    evidence "scripts/verify-release-assets.sh" "$(cat "$WORK/verify.log")"
    check "verify-release-assets.sh (set, sums, layout, --version, install.sh = tag's)" test "$rc" -eq 0 || return 1

    tar -xzf "$ASSETS/$ARM_TARBALL" -C "$WORK/x" || { check "extract $ARM_TARBALL" false; return 1; }

    # #58 step 1: install with the published installer, system-wide.
    # shellcheck disable=SC2024  # the log is this user's file; only install.sh needs root
    sudo sh "$ASSETS/install.sh" --version "$TAG" --prefix "$PREFIX" >"$WORK/install.log" 2>&1
    rc=$?
    evidence "sudo sh install.sh --version $TAG --prefix $PREFIX" "$(cat "$WORK/install.log")"
    check "published install.sh installs $TAG to $PREFIX/bin" test "$rc" -eq 0 || return 1
    check "installed sum-node is byte-identical to the verified tarball's" \
        cmp -s "$PREFIX/bin/sum-node" "$WORK/x/$ROOT_NAME/bin/sum-node" || ok=1
    check "installed e2e-helper is byte-identical to the verified tarball's" \
        cmp -s "$PREFIX/bin/e2e-helper" "$WORK/x/$ROOT_NAME/bin/e2e-helper" || ok=1
    [ "$ok" -eq 0 ]
}

# ── Step 2: file, static linking, --version ──────────────────────────────────

STEP2=FAIL
static_aarch64() {
    local f=$1 desc headers dynamic
    desc=$(file -b "$f") || return 1
    case "$desc" in *"ELF 64-bit LSB"*"ARM aarch64"*) ;; *) return 1 ;; esac
    case "$desc" in *"statically linked"* | *"static-pie linked"*) ;; *) return 1 ;; esac
    # Read first, then search: grep -q in a pipe can end readelf early.
    headers=$(readelf -lW "$f") || return 1
    dynamic=$(readelf -dW "$f" 2>&1)
    ! grep -q 'INTERP' <<<"$headers" && ! grep -q '(NEEDED)' <<<"$dynamic"
}
step2() {
    local b ok=0 out
    for b in sum-node e2e-helper; do
        evidence "file $PREFIX/bin/$b" "$(file "$PREFIX/bin/$b")"
        check "$b: static ELF 64-bit aarch64 (no interpreter, no DT_NEEDED)" \
            static_aarch64 "$PREFIX/bin/$b" || ok=1
    done
    out=$("$PREFIX/bin/sum-node" --version 2>&1)
    evidence "$PREFIX/bin/sum-node --version" "$out"
    check "sum-node --version prints 'sum-node $VERSION'" test "$out" = "sum-node $VERSION" || ok=1
    [ "$ok" -eq 0 ]
}

# ── Step 3: read-only smoke (#24 § 2.3) ──────────────────────────────────────

STEP3=FAIL
step3() {
    local log=$WORK/smoke.log rc dots=........... height missing=""
    env -u SNIP_SMOKE_KNOWN_ADDRESS -u SNIP_SMOKE_KNOWN_ROOT -u SNIP_SMOKE_KNOWN_TX \
        "$PREFIX/bin/e2e-helper" smoke --rpc-url "$RPC_URL" --require-v2 >"$log" 2>&1
    rc=$?
    evidence "e2e-helper smoke --rpc-url $RPC_URL --require-v2 (exit $rc)" "$(cat "$log")"
    local line
    for line in "smoke target: $RPC_URL" \
        "[1/2] chain_getChainParams $dots OK (chain_id=$EXPECT_CHAIN_ID, R=$EXPECT_R, v2_enabled_from_height=Some($EXPECT_V2_FROM), block_time_ms=$EXPECT_BLOCK_TIME_MS, finality_depth=$EXPECT_FINALITY_DEPTH)" \
        "V2 state: ENABLED_FROM_HEIGHT (v2_enabled_from_height=Some($EXPECT_V2_FROM) → enabled at height $EXPECT_V2_FROM)" \
        "smoke: ok"; do
        grep -Fxq -- "$line" "$log" || missing="${missing}missing line: $line"$'\n'
    done
    height=$(sed -n 's/^\[2\/2\] chain_getBlockHeight \.\{11\} OK (finalized height=\([0-9]*\), finality=finalized)$/\1/p' "$log")
    [ -n "$height" ] || missing="${missing}missing line: [2/2] chain_getBlockHeight $dots OK (finalized height=<N>, finality=finalized)"$'\n'
    [ "$(grep -c '^\[[0-9]*/2\] ' "$log")" -eq 2 ] || missing="${missing}expected exactly two checks"$'\n'
    if [ "$rc" -eq 0 ] && [ -z "$missing" ]; then
        result "  pass  read-only smoke: smoke: ok (finalized height=$height)"
        return 0
    fi
    result "  FAIL  read-only smoke (exit $rc)"
    fail "smoke: exit $rc"$'\n'"$missing"
    return 1
}

# ── Step 4: systemd start, hold, stop ────────────────────────────────────────

STEP4=FAIL
prop() { systemctl show -p "$1" --value "$UNIT"; }
non_root() {
    local uid
    uid=$(ps -o uid= -p "$1" 2>/dev/null | tr -d ' ')
    [ -n "$uid" ] && [ "$uid" != 0 ]
}
not_running() { ! sudo kill -0 "$1" 2>/dev/null; }
# has_lines <text> <fixed string>...: every string occurs in the text.
has_lines() {
    local text=$1 s
    shift
    for s in "$@"; do
        grep -Fq -- "$s" <<<"$text" || return 1
    done
}
journal_since() { sudo journalctl -a --no-pager -o short-iso -u "$UNIT" --since "@$1"; }

step4() {
    local unit_file=$WORK/$UNIT since pid0 pid t state ok=0 started stop_secs journal
    cat >"$unit_file" <<EOF
[Unit]
Description=SNIP sum-node ${TAG} acceptance (listen; no key; no peers)
Documentation=https://github.com/${REPO}/issues/58
After=network.target

[Service]
Type=exec
ExecStart=${PREFIX}/bin/sum-node --store-dir /var/lib/${STATE_NAME}/store --mdns off --outbound-allow 127.0.0.1 listen
Environment=NO_COLOR=1 RUST_LOG=info
DynamicUser=yes
StateDirectory=${STATE_NAME}
KillSignal=SIGINT
TimeoutStopSec=${STOP_TIMEOUT}
Restart=no
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
EOF
    evidence "/etc/systemd/system/$UNIT" "$(cat "$unit_file")"
    sudo install -m 0644 "$unit_file" "/etc/systemd/system/$UNIT" || { check "install the unit" false; return 1; }
    UNIT_INSTALLED=1
    sudo systemctl daemon-reload || { check "systemctl daemon-reload" false; return 1; }
    evidence "systemd-analyze verify (recorded, not a pass criterion)" \
        "$(sudo systemd-analyze verify "/etc/systemd/system/$UNIT" 2>&1 || true)"
    sudo systemctl enable "$UNIT" >/dev/null 2>&1
    check "systemctl enable: is-enabled = enabled" test "$(systemctl is-enabled "$UNIT" 2>&1)" = enabled || ok=1

    since=$(date +%s)
    sleep 1
    if ! sudo systemctl start "$UNIT"; then
        check "systemctl start $UNIT" false
        evidence "journal" "$(journal_since "$since")"
        return 1
    fi
    started=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    pid0=$(prop MainPID)
    result "  pass  systemctl start $UNIT (main PID $pid0, $started)"

    for ((t = 0; t < HOLD_SECS; t += 5)); do
        sleep 5
        state=$(systemctl is-active "$UNIT" 2>&1)
        [ "$state" = active ] || break
    done
    state=$(systemctl is-active "$UNIT" 2>&1)
    pid=$(prop MainPID)
    check "after ${HOLD_SECS}s: is-active = active" test "$state" = active || ok=1
    check "after ${HOLD_SECS}s: same main PID, no restart (NRestarts=0)" \
        test "$pid:$(prop NRestarts)" = "$pid0:0" || ok=1
    evidence "service process" "$(ps -o user=,uid=,pid=,etime=,args= -p "$pid0" 2>&1)"
    check "runs as a non-root dynamic user" non_root "$pid0" || ok=1
    evidence "sockets of the service process (recorded)" "$(sudo ss -tunap 2>/dev/null | grep "pid=$pid0," || echo '<none>')"
    evidence "state directory (recorded)" "$(sudo find "/var/lib/private/$STATE_NAME" -maxdepth 3 2>&1 | sort)"
    evidence "systemctl status (recorded)" "$(systemctl status --no-pager --lines=0 "$UNIT" 2>&1)"

    journal=$(journal_since "$since")
    local want
    for want in "profile=production (strict ACL, L1 required)" \
        "no --key-file provided" \
        "PoR/MarketSync workers not started" \
        "V2 dispatcher not initialized" \
        "SUM Node listening"; do
        check "journal has: $want" grep -Fq -- "$want" <<<"$journal" || ok=1
    done
    check "journal has no ERROR line and no panic" \
        test -z "$(grep -E 'ERROR|panicked' <<<"$journal")" || ok=1

    local t0=$SECONDS
    sudo systemctl stop "$UNIT"
    stop_secs=$((SECONDS - t0))
    journal=$(journal_since "$since")
    evidence "systemctl show after stop" "$(systemctl show -p ActiveState,SubState,Result,ExecMainCode,ExecMainStatus,MainPID "$UNIT")"
    check "stopped: ActiveState=inactive, Result=success" \
        test "$(prop ActiveState):$(prop Result)" = inactive:success || ok=1
    # ExecMainCode 1 = CLD_EXITED: the process exited by itself (on SIGINT),
    # it was not killed by a signal.
    check "main process exited with status 0 (ExecMainCode=1, ExecMainStatus=0)" \
        test "$(prop ExecMainCode):$(prop ExecMainStatus)" = 1:0 || ok=1
    check "stop took ${stop_secs}s, under the ${STOP_TIMEOUT}s stop timeout (no SIGKILL)" \
        test "$stop_secs" -lt "$STOP_TIMEOUT" || ok=1
    check "journal has the node's graceful shutdown (initiating graceful shutdown, shutting down swarm)" \
        has_lines "$journal" 'initiating graceful shutdown' 'shutting down swarm' || ok=1
    check "no process left (kill -0 $pid0 fails)" not_running "$pid0" || ok=1
    evidence "journalctl -u $UNIT (this run)" "$journal"
    [ "$ok" -eq 0 ]
}

# ── Run ──────────────────────────────────────────────────────────────────────

result "[1] install the published release"
step1 && STEP1=PASS
result "[2] file, static linking, --version"
if [ "$STEP1" = PASS ]; then step2 && STEP2=PASS; else result "  skipped (step 1 failed)"; fi
result "[3] read-only smoke"
if [ "$STEP1" = PASS ]; then step3 && STEP3=PASS; else result "  skipped (step 1 failed)"; fi
result "[4] systemd start / hold / stop"
if [ "$STEP1" = PASS ] && [ "$STEP2" = PASS ]; then step4 && STEP4=PASS; else result "  skipped (step 1 or 2 failed)"; fi

if [ "$FAILED" -eq 0 ] && [ "$STEP1$STEP2$STEP3$STEP4" = PASSPASSPASSPASS ]; then
    VERDICT=PASS
else
    VERDICT=FAIL
fi

os_name() {
    if command -v lsb_release >/dev/null 2>&1; then lsb_release -ds 2>/dev/null; else
        sed -n 's/^PRETTY_NAME="\{0,1\}\([^"]*\)"\{0,1\}$/\1/p' /etc/os-release
    fi
}

REPORT=$(
    cat <<EOF
=== SNIP #58 native arm64 systemd acceptance report ===

Release under test: ${TAG} (published assets; nothing built)
Host: GitHub-hosted native arm64 Linux VM${ImageOS:+ (runner image ${ImageOS} ${ImageVersion:-})}
  This is not robot hardware. Physical robot deployment testing is
  recorded separately and does not gate this acceptance.
OS: $(os_name)
Kernel: $(uname -sr)
Architecture: $(uname -m)
CPU: $(lscpu 2>/dev/null | sed -n 's/^Model name: *//p' | head -n 1)
Virtualization: $(systemd-detect-virt 2>/dev/null || echo none)
systemd: $(systemctl --version | head -n 1) (PID 1: $(ps -p 1 -o comm=))
Workflow commit: $(git rev-parse HEAD 2>&1)

=== Results ===

${RESULTS}
Step 1 install: ${STEP1}
Step 2 --version / file: ${STEP2}
Step 3 read-only smoke: ${STEP3}
Step 4 systemd start / stop: ${STEP4}

=== Failures ===

${FAILURES:-none}

=== Evidence ===

${EVIDENCE}=== Privacy confirmation ===

No private keys / seed files / mnemonic phrases were read or printed: yes
(the service runs without --key-file)

Verdict: ${VERDICT}
EOF
)
printf '%s\n' "$REPORT"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    # shellcheck disable=SC2016  # a Markdown code fence, not a command
    printf '```text\n%s\n```\n' "$REPORT" >>"$GITHUB_STEP_SUMMARY"
fi
[ "$VERDICT" = PASS ]
