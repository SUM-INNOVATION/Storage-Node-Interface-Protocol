#!/bin/sh
# Guard for the scoped RustSec exception in .cargo/audit.toml:
#   RUSTSEC-2026-0620  curve25519-dalek 4.1.3
#   "Scalar Multiplication Arithmetic Bug in AVX-512 Backend" (x86_64;
#   patched >= 5.1.0; no fixed 4.x release).
#
# For 4.0.0-4.1.3 the advisory says the AVX-512 backend is used only when the
# crate is compiled with nightly, and lists "compile on stable" as the
# workaround: src/backend/mod.rs declares that backend under cfg(nightly),
# which build.rs emits only when rustc reports the nightly channel. Every
# build here uses a stable toolchain, so the affected code is not compiled.
# The other copy in Cargo.lock, curve25519-dalek 5.1.0 (under libp2p), is
# patched.
#
# The exception is sound only while ALL of the following hold; this script
# fails when any of them stops holding:
#   1. .cargo/audit.toml lists the exception (and deny.toml too, if one is
#      added).
#   2. every curve25519-dalek in Cargo.lock is either >= 5.1.0 or the reviewed
#      4.1.3 (checksum pinned), and the reviewed copy is still there.
#   3. rust-toolchain.toml selects the stable channel ("stable" or a release
#      number), and the rustc on PATH is a stable release.
#   4. cargo compiles with that rustc: no RUSTC, CARGO_BUILD_RUSTC or rustc
#      wrapper is set in the environment, no cargo configuration file cargo
#      reads for this tree (.cargo/config[.toml] here and in every parent
#      directory, and in CARGO_HOME) sets build.rustc or a rustc wrapper, and
#      no build path names one.
#   5. nothing sets a curve25519_dalek_backend cfg, a target-cpu or a target
#      feature: not those cargo configuration files, not RUSTFLAGS or
#      CARGO_TARGET_<triple>_RUSTFLAGS in the environment, and not the build
#      paths below.
#   6. the build paths install only stable toolchains: every `toolchain:` and
#      `--default-toolchain` value is "stable" or a release number, and none
#      of them names nightly, beta or RUSTUP_TOOLCHAIN.
# Both release builds run it before compiling: `make release-check` (linux
# x86_64) and the aarch64-musl lane.
# Remove the exception, this script, its self-test, its make target and its
# step in aarch64-musl.yml once Cargo.lock holds no curve25519-dalek below
# 5.1.0.
#
# Fail closed: every external command's exit status is checked, so an error
# or a crashed child fails the guard instead of reading as "nothing found".
# POSIX sh (also BusyBox); needs awk, env, grep, rm, sed, tr and rustc.
# Run: scripts/check-curve25519-dalek-exception.sh
# CURVE_GUARD_ROOT=<dir> checks another tree (used by the self-test).
set -u
ROOT="${CURVE_GUARD_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}"
cd "$ROOT" || { echo "::error::RUSTSEC-2026-0620 guard: cannot enter $ROOT"; exit 1; }
ROOT="$(pwd)"

ADV=RUSTSEC-2026-0620
LOCK=Cargo.lock
AUDIT=.cargo/audit.toml
DENY=deny.toml
TOOLCHAIN_FILE=rust-toolchain.toml
REVIEWED_VERSION=4.1.3
REVIEWED_CHECKSUM=97fb8b7c4503de7d6ae7b42ab72a5a59857b4c937ec27a3d4539dba95b5ab2be
BUILD_PATHS=".github/workflows/ci.yml
.github/workflows/release.yml
.github/workflows/aarch64-musl.yml
.github/workflows/platform-validation.yml
.github/workflows/reassignment-refetch-e2e.yml
.github/workflows/offline-publication-e2e.yml
.github/workflows/release-local-mirror-e2e.yml
.github/workflows/route-cut-e2e.yml
Makefile
scripts/platform-validation.sh
scripts/local-mirror-e2e.sh
scripts/acceptance/route-cut.sh"
# Tokens that would select or enable a vector backend, or force a CPU.
FLAG_TOKENS='curve25519_dalek_backend|target-cpu|target-feature|avx512'
# Tokens that would move a build off a stable toolchain.
TOOLCHAIN_TOKENS='(^|[^A-Za-z])(nightly|beta)([^A-Za-z]|$)|RUSTUP_TOOLCHAIN|rustup (default|override)'
# Tokens that would make cargo compile with another compiler.
COMPILER_TOKENS='(^|[^A-Za-z0-9_])(RUSTC|RUSTC_WRAPPER|RUSTC_WORKSPACE_WRAPPER|CARGO_BUILD_RUSTC|CARGO_BUILD_RUSTC_WRAPPER|CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER)[[:space:]]*[:=]|build\.rustc|--config'
# The compiler keys of a cargo configuration file ([build] or dotted).
CONFIG_COMPILER_KEYS='^[[:space:]]*(build\.)?(rustc|rustc-wrapper|rustc-workspace-wrapper)[[:space:]]*='
# A stable toolchain name: the channel, or a release number.
STABLE_NAME='^(stable|[0-9]+\.[0-9]+(\.[0-9]+)?)$'

failures=0
fail() { echo "::error::$ADV guard: $1"; failures=$((failures + 1)); }
ok() { echo "ok - $1"; }
TMP="${TMPDIR:-/tmp}/curve-guard.$$"
trap 'rm -f "$TMP".*' EXIT
trap 'exit 1' INT TERM
NL='
'

# Fail closed. Every external command below runs as a simple command (no
# pipelines, no `|| true`) and its exit status is checked: a command that
# errors, or a child that crashes before it runs, fails the guard instead of
# reading as "nothing found". Loops read temporary files in the current
# shell, so no failure is counted in a subshell and lost.

# code_to <file> <out>: <file> without its comment lines (first non-blank
# character '#') into <out>. Fails the guard on any grep error.
code_to() {
  grep -v '^[[:space:]]*#' "$1" > "$2"; s=$?
  [ "$s" -le 1 ] && return 0
  fail "reading $1 failed (grep status $s)"; return 1
}

# scan <ERE> <file>: 0, with the matching code lines in SCAN, if the ERE
# matches a code line of <file>; 1 if none does; 2 after failing the guard
# on any error.
scan() {
  SCAN=""
  code_to "$2" "$TMP.code" || return 2
  SCAN="$(grep -En -- "$1" "$TMP.code")"; s=$?
  case $s in 0|1) return "$s" ;; esac
  fail "grep failed (status $s) scanning $2"; return 2
}

# re <ERE> <string>: 0 if the string matches, 1 if not, 2 after failing the
# guard on any error.
re() {
  printf '%s\n' "$2" > "$TMP.str" || { fail "cannot write $TMP.str"; return 2; }
  grep -Eq -- "$1" "$TMP.str"; s=$?
  case $s in 0|1) return "$s" ;; esac
  fail "grep failed (status $s) matching \"$2\""; return 2
}

# The first three lines of $1, joined by spaces.
first3() {
  printf '%s\n' "$1" > "$TMP.hits"
  _o=""; _i=0
  while IFS= read -r _l && [ "$_i" -lt 3 ]; do _o="$_o$_l "; _i=$((_i + 1)); done < "$TMP.hits"
  printf '%s' "${_o% }"
}

# Is the advisory listed as an ignore entry (a quoted string on its own line)?
# A grep error counts as "not listed", which fails the guard.
ignored_in() { [ -f "$1" ] && grep -Eq "^[[:space:]]*\"$ADV\",?[[:space:]]*(#.*)?\$" "$1"; }

# The value of the environment variable named $1 (no external command; $1 is
# a fixed name or matched [A-Za-z0-9_]+ below).
envval() { eval "val=\${$1-}"; }

# ver_ge A B: release version A >= B (numeric major.minor.patch).
ver_ge() {
  awk -v a="$1" -v b="$2" 'BEGIN {
    split(a, x, "."); split(b, y, ".")
    for (i = 1; i <= 3; i++) { if (x[i] + 0 > y[i] + 0) exit 0; if (x[i] + 0 < y[i] + 0) exit 1 }
    exit 0 }'
}

# Every cargo configuration file cargo reads for a build in this tree, into
# $TMP.cfglist: .cargo/config and .cargo/config.toml here and in each parent
# directory, then in CARGO_HOME (default $HOME/.cargo). No external command.
cargo_config_files() {
  : > "$TMP.cfglist" || return 1
  d="$ROOT"
  while :; do
    for f in "$d/.cargo/config" "$d/.cargo/config.toml"; do
      [ -f "$f" ] && printf '%s\n' "$f" >> "$TMP.cfglist"
    done
    [ "$d" = / ] && break
    d="${d%/*}"; [ -n "$d" ] || d=/
  done
  h="${CARGO_HOME:-${HOME:-/nonexistent}/.cargo}"
  for f in "$h/config" "$h/config.toml"; do
    [ -f "$f" ] && printf '%s\n' "$f" >> "$TMP.cfglist"
  done
  return 0
}

[ -f "$LOCK" ] || { echo "::error::$ADV guard: $LOCK missing in $ROOT"; exit 1; }

# (1) the exception is listed (and deny.toml agrees, if present).
if ignored_in "$AUDIT"; then
  ok "$ADV is ignored in $AUDIT"
else
  fail "$ADV is not ignored in $AUDIT; if the exception was removed, delete this guard, its make target and its aarch64-musl.yml step"
fi
if [ -f "$DENY" ] && ! ignored_in "$DENY"; then
  fail "$DENY exists but does not list $ADV; keep it identical to $AUDIT"
fi

# (2) every copy is patched or the reviewed 4.1.3, and the reviewed copy exists.
awk '
  function emit() { if (name == "curve25519-dalek") print version " " checksum }
  /^\[\[package\]\]$/ { emit(); name = ""; version = ""; checksum = ""; next }
  /^name = "/     { name = $0; sub(/^name = "/, "", name); sub(/"$/, "", name); next }
  /^version = "/  { version = $0; sub(/^version = "/, "", version); sub(/"$/, "", version); next }
  /^checksum = "/ { checksum = $0; sub(/^checksum = "/, "", checksum); sub(/"$/, "", checksum); next }
  END { emit() }
' "$LOCK" > "$TMP.copies"
s=$?; [ "$s" -eq 0 ] || fail "reading $LOCK failed (awk status $s)"
reviewed=0
while read -r v sum; do
  if [ "$v" = "$REVIEWED_VERSION" ] && [ "$sum" = "$REVIEWED_CHECKSUM" ]; then
    reviewed=1
    ok "curve25519-dalek $v in $LOCK is the reviewed copy (checksum pinned)"
  else
    re '^[0-9]+\.[0-9]+\.[0-9]+$' "$v"; rv=$?
    if [ "$rv" -eq 0 ] && ver_ge "$v" 5.1.0; then
      ok "curve25519-dalek $v in $LOCK is patched (>= 5.1.0)"
    else
      fail "curve25519-dalek $v ($sum) in $LOCK is neither patched (>= 5.1.0) nor the reviewed $REVIEWED_VERSION ($REVIEWED_CHECKSUM); re-review $ADV"
    fi
  fi
done < "$TMP.copies"
if [ "$reviewed" = 0 ]; then
  fail "the reviewed curve25519-dalek $REVIEWED_VERSION has left $LOCK; remove the $ADV exception, this guard, its make target and its aarch64-musl.yml step"
fi

# (3) the stable channel, and a stable rustc on PATH.
channel="$(awk -F'"' '/^[[:space:]]*channel[[:space:]]*=/ {print $2; exit}' "$TOOLCHAIN_FILE" 2>/dev/null)"
re "$STABLE_NAME" "$channel"; rv=$?
if [ "$rv" -eq 0 ]; then
  ok "$TOOLCHAIN_FILE selects stable (\"$channel\")"
  if vv="$(rustc -vV 2>/dev/null)"; then
    first="${vv%%"$NL"*}"
    release=""
    printf '%s\n' "$vv" > "$TMP.rustc"
    while IFS= read -r l; do
      case $l in "release: "*) release="${l#release: }" ;; esac
    done < "$TMP.rustc"
    re '^[0-9]+\.[0-9]+\.[0-9]+$' "$release"; r1=$?
    re 'nightly|beta|dev' "$first"; r2=$?
    if [ "$r1" -eq 0 ] && [ "$r2" -eq 1 ]; then
      ok "rustc on PATH is a stable release ($first)"
    else
      fail "rustc on PATH is \"$first\" (release \"$release\"), not a stable release"
    fi
  else
    fail "cannot run rustc to confirm a stable toolchain"
  fi
elif [ "$rv" -eq 1 ]; then
  fail "$TOOLCHAIN_FILE channel is \"$channel\", not stable"
fi

# (4) cargo compiles with that rustc: no compiler override in the environment.
before=$failures
for var in RUSTC CARGO_BUILD_RUSTC RUSTC_WRAPPER CARGO_BUILD_RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER; do
  envval "$var"
  [ -z "$val" ] || fail "$var is set ($val); cargo would compile with it instead of the rustc checked above"
done
[ "$failures" = "$before" ] && ok "no RUSTC, CARGO_BUILD_RUSTC or rustc wrapper is set in this environment"

# (4, 5) every cargo configuration file cargo reads for this tree.
before=$failures
cargo_config_files || fail "cannot list the cargo configuration files"
configs=""
while IFS= read -r f; do
  [ -n "$f" ] || continue
  configs="$configs$f "
  if scan "$CONFIG_COMPILER_KEYS" "$f"; then fail "$f sets the compiler cargo uses: $(first3 "$SCAN")"; fi
  if scan "rustflags|$FLAG_TOKENS" "$f"; then fail "$f sets compiler flags: $(first3 "$SCAN")"; fi
done < "$TMP.cfglist"
if [ -z "$configs" ]; then
  ok "no cargo configuration file applies to this tree"
elif [ "$failures" = "$before" ]; then
  ok "the cargo configuration files for this tree (${configs% }) set no compiler, rustc wrapper, rustflags, backend cfg, target-cpu or target feature"
fi

# (5) no backend, CPU or target-feature flag in the environment.
before=$failures
env > "$TMP.env"; s=$?
[ "$s" -eq 0 ] || fail "cannot list the environment (env status $s)"
sed -n 's/^\(CARGO_TARGET_[A-Za-z0-9_]*_RUSTFLAGS\)=.*/\1/p' "$TMP.env" > "$TMP.vars"; s=$?
[ "$s" -eq 0 ] || fail "cannot read the environment list (sed status $s)"
for var in RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS; do printf '%s\n' "$var" >> "$TMP.vars"; done
while read -r var; do
  case $var in *[!A-Za-z0-9_]*|'') continue ;; esac
  envval "$var"
  if re "$FLAG_TOKENS" "$val"; then fail "$var in this environment sets a backend cfg, target-cpu or target feature: $val"; fi
done < "$TMP.vars"
[ "$failures" = "$before" ] && ok "RUSTFLAGS in this environment set no backend cfg, target-cpu or target feature"

# (4, 5, 6) the build paths: no compiler override, no flag override, stable toolchains only.
before=$failures
for f in $BUILD_PATHS; do
  if [ ! -f "$f" ]; then
    fail "build path $f is missing; re-review the list in this script"
    continue
  fi
  if scan "$COMPILER_TOKENS" "$f"; then fail "$f names a compiler override: $(first3 "$SCAN")"; fi
  if scan "$FLAG_TOKENS" "$f"; then fail "$f sets a backend cfg, target-cpu or target feature: $(first3 "$SCAN")"; fi
  if scan "$TOOLCHAIN_TOKENS" "$f"; then fail "$f names a non-stable toolchain: $(first3 "$SCAN")"; fi
  code_to "$f" "$TMP.code" || continue
  sed -n \
      -e 's/^[[:space:]]*toolchain:[[:space:]]*\([^[:space:]#]*\).*$/\1/p' \
      -e 's/.*--default-toolchain[[:space:]=]*\([^[:space:]]*\).*$/\1/p' "$TMP.code" > "$TMP.tc"; s=$?
  if [ "$s" -ne 0 ]; then fail "reading the toolchains of $f failed (sed status $s)"; continue; fi
  tr -d "\"'" < "$TMP.tc" > "$TMP.tc2"; s=$?
  if [ "$s" -ne 0 ]; then fail "reading the toolchains of $f failed (tr status $s)"; continue; fi
  while read -r t; do
    re "$STABLE_NAME" "$t"
    [ "$?" -eq 1 ] && fail "$f installs toolchain \"$t\", not stable or a release number"
  done < "$TMP.tc2"
done
[ "$failures" = "$before" ] && ok "the build paths name no compiler override, set no backend cfg, target-cpu or target feature, and install only stable toolchains"

if [ "$failures" -ne 0 ]; then
  echo "$ADV guard: $failures check(s) failed"
  exit 1
fi
echo "$ADV guard: all checks passed"
