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
#      number), and the rustc this checkout resolves is a stable release.
#   4. nothing sets a curve25519_dalek_backend cfg, a target-cpu or a target
#      feature: not .cargo/config*, not RUSTFLAGS in the environment, and not
#      the build paths below.
#   5. the build paths install only stable toolchains: every `toolchain:` and
#      `--default-toolchain` value is "stable" or a release number, and none
#      of them names nightly, beta or RUSTUP_TOOLCHAIN.
# Remove the exception, this script, its self-test and its make target once
# Cargo.lock holds no curve25519-dalek below 5.1.0.
#
# POSIX sh; needs awk, grep, sed and rustc.
# Run: scripts/check-curve25519-dalek-exception.sh
# CURVE_GUARD_ROOT=<dir> checks another tree (used by the self-test).
set -u
ROOT="${CURVE_GUARD_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}"
cd "$ROOT" || { echo "::error::RUSTSEC-2026-0620 guard: cannot enter $ROOT"; exit 1; }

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
.github/workflows/release-local-mirror-e2e.yml
Makefile
scripts/platform-validation.sh
scripts/local-mirror-e2e.sh"
# Tokens that would select or enable a vector backend, or force a CPU.
FLAG_TOKENS='curve25519_dalek_backend|target-cpu|target-feature|avx512'
# Tokens that would move a build off a stable toolchain.
TOOLCHAIN_TOKENS='(^|[^A-Za-z])(nightly|beta)([^A-Za-z]|$)|RUSTUP_TOOLCHAIN|rustup (default|override)'
# A stable toolchain name: the channel, or a release number.
STABLE_NAME='^(stable|[0-9]+\.[0-9]+(\.[0-9]+)?)$'

failures=0
fail() { echo "::error::$ADV guard: $1"; failures=$((failures + 1)); }
ok() { echo "ok - $1"; }

# The file without its comment lines (first non-blank character '#').
code_of() { grep -v '^[[:space:]]*#' "$1"; }

# Is the advisory listed as an ignore entry (a quoted string on its own line)?
ignored_in() { grep -Eq "^[[:space:]]*\"$ADV\",?[[:space:]]*(#.*)?\$" "$1" 2>/dev/null; }

# ver_ge A B: release version A >= B (numeric major.minor.patch).
ver_ge() { [ "$(printf '%s\n%s\n' "$2" "$1" | sort -t. -k1,1n -k2,2n -k3,3n | head -n1)" = "$2" ]; }

[ -f "$LOCK" ] || { echo "::error::$ADV guard: $LOCK missing in $ROOT"; exit 1; }

# (1) the exception is listed (and deny.toml agrees, if present).
if ignored_in "$AUDIT"; then
  ok "$ADV is ignored in $AUDIT"
else
  fail "$ADV is not ignored in $AUDIT; if the exception was removed, delete this guard and its make target"
fi
if [ -f "$DENY" ] && ! ignored_in "$DENY"; then
  fail "$DENY exists but does not list $ADV; keep it identical to $AUDIT"
fi

# (2) every copy is patched or the reviewed 4.1.3, and the reviewed copy exists.
copies="$(awk '
  function emit() { if (name == "curve25519-dalek") print version " " checksum }
  /^\[\[package\]\]$/ { emit(); name = ""; version = ""; checksum = ""; next }
  /^name = "/     { name = $0; sub(/^name = "/, "", name); sub(/"$/, "", name); next }
  /^version = "/  { version = $0; sub(/^version = "/, "", version); sub(/"$/, "", version); next }
  /^checksum = "/ { checksum = $0; sub(/^checksum = "/, "", checksum); sub(/"$/, "", checksum); next }
  END { emit() }
' "$LOCK")"
reviewed=0
for c in $(printf '%s\n' "$copies" | tr ' ' '@'); do
  v="${c%%@*}"; sum="${c#*@}"
  if [ "$v" = "$REVIEWED_VERSION" ] && [ "$sum" = "$REVIEWED_CHECKSUM" ]; then
    reviewed=1
    ok "curve25519-dalek $v in $LOCK is the reviewed copy (checksum pinned)"
  elif printf '%s' "$v" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' && ver_ge "$v" 5.1.0; then
    ok "curve25519-dalek $v in $LOCK is patched (>= 5.1.0)"
  else
    fail "curve25519-dalek $v ($sum) in $LOCK is neither patched (>= 5.1.0) nor the reviewed $REVIEWED_VERSION ($REVIEWED_CHECKSUM); re-review $ADV"
  fi
done
if [ "$reviewed" = 0 ]; then
  fail "the reviewed curve25519-dalek $REVIEWED_VERSION has left $LOCK; remove the $ADV exception, this guard and its make target"
fi

# (3) the stable channel, and a stable rustc.
channel="$(awk -F'"' '/^[[:space:]]*channel[[:space:]]*=/ {print $2; exit}' "$TOOLCHAIN_FILE" 2>/dev/null)"
if printf '%s' "$channel" | grep -Eq "$STABLE_NAME"; then
  ok "$TOOLCHAIN_FILE selects stable (\"$channel\")"
  if vv="$(rustc -vV 2>/dev/null)"; then
    release="$(printf '%s\n' "$vv" | sed -n 's/^release: //p')"
    first="$(printf '%s\n' "$vv" | head -n1)"
    if printf '%s' "$release" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' && ! printf '%s' "$first" | grep -Eq 'nightly|beta|dev'; then
      ok "rustc in use is a stable release ($first)"
    else
      fail "rustc in use is \"$first\" (release \"$release\"), not a stable release"
    fi
  else
    fail "cannot run rustc to confirm a stable toolchain"
  fi
else
  fail "$TOOLCHAIN_FILE channel is \"$channel\", not stable"
fi

# (4) no backend, CPU or target-feature override in cargo config or the environment.
for f in .cargo/config .cargo/config.toml; do
  [ -f "$f" ] || continue
  hits="$(code_of "$f" | grep -En "rustflags|$FLAG_TOKENS" || true)"
  if [ -z "$hits" ]; then
    ok "$f sets no rustflags, backend cfg, target-cpu or target feature"
  else
    fail "$f sets compiler flags: $(printf '%s' "$hits" | head -n3 | tr '\n' ' ')"
  fi
done
before=$failures
for var in RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS; do
  val="$(printenv "$var" 2>/dev/null || true)"
  if printf '%s' "$val" | grep -Eq "$FLAG_TOKENS"; then
    fail "$var in this environment sets a backend cfg, target-cpu or target feature: $val"
  fi
done
[ "$failures" = "$before" ] && ok "RUSTFLAGS in this environment set no backend cfg, target-cpu or target feature"

# (4, 5) the build paths: no flag override, stable toolchains only.
before=$failures
for f in $BUILD_PATHS; do
  if [ ! -f "$f" ]; then
    fail "build path $f is missing; re-review the list in this script"
    continue
  fi
  hits="$(code_of "$f" | grep -En "$FLAG_TOKENS" || true)"
  [ -z "$hits" ] || fail "$f sets a backend cfg, target-cpu or target feature: $(printf '%s' "$hits" | head -n3 | tr '\n' ' ')"
  hits="$(code_of "$f" | grep -En "$TOOLCHAIN_TOKENS" || true)"
  [ -z "$hits" ] || fail "$f names a non-stable toolchain: $(printf '%s' "$hits" | head -n3 | tr '\n' ' ')"
  for t in $(code_of "$f" | sed -n \
      -e 's/^[[:space:]]*toolchain:[[:space:]]*\([^[:space:]#]*\).*$/\1/p' \
      -e 's/.*--default-toolchain[[:space:]=]*\([^[:space:]]*\).*$/\1/p' | tr -d "\"'"); do
    printf '%s' "$t" | grep -Eq "$STABLE_NAME" || fail "$f installs toolchain \"$t\", not stable or a release number"
  done
done
[ "$failures" = "$before" ] && ok "the build paths set no backend cfg, target-cpu or target feature, and install only stable toolchains"

if [ "$failures" -ne 0 ]; then
  echo "$ADV guard: $failures check(s) failed"
  exit 1
fi
echo "$ADV guard: all checks passed"
