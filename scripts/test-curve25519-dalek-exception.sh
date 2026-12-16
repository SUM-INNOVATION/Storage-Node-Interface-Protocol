#!/bin/sh
# Self-test for scripts/check-curve25519-dalek-exception.sh: the guard must pass
# on this tree and fail on each premise of the RUSTSEC-2026-0620 exception
# broken in a copy. No network; needs awk, grep, sed, rustc (stable) and mktemp.
set -u
HERE="$(cd "$(dirname "$0")/.." && pwd)"
GUARD="$HERE/scripts/check-curve25519-dalek-exception.sh"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/curve-guard.XXXXXX")" || exit 1
trap 'rm -rf "$WORK"' EXIT INT TERM
FILES="Cargo.lock rust-toolchain.toml .cargo/audit.toml
.github/workflows/ci.yml
.github/workflows/release.yml
.github/workflows/aarch64-musl.yml
.github/workflows/platform-validation.yml
.github/workflows/reassignment-refetch-e2e.yml
.github/workflows/release-local-mirror-e2e.yml
Makefile
scripts/platform-validation.sh
scripts/local-mirror-e2e.sh"
failures=0
n=0

# A fresh copy of the files the guard reads.
fresh() {
  rm -rf "$WORK/t"; mkdir -p "$WORK/t"
  for f in $FILES; do
    mkdir -p "$WORK/t/$(dirname "$f")"
    cp "$HERE/$f" "$WORK/t/$f"
  done
}

# In-place edit with sed, portable across GNU and BSD sed.
edit() { f="$WORK/t/$1"; shift; sed "$@" "$f" > "$f.new" && mv "$f.new" "$f"; }

# expect pass|fail "<case>" "<text the guard must print>" [VAR=value ...]:
# run the guard on the copy; a failing case must fail for the stated reason.
expect() {
  want="$1"; name="$2"; why="$3"; shift 3
  n=$((n + 1))
  if env "$@" CURVE_GUARD_ROOT="$WORK/t" sh "$GUARD" > "$WORK/out" 2>&1; then got=pass; else got=fail; fi
  if [ "$got" = "$want" ] && grep -Fq -- "$why" "$WORK/out"; then
    echo "ok $n - $name ($got)"
  else
    echo "not ok $n - $name: expected $want with \"$why\", got $got"; sed 's/^/    /' "$WORK/out"
    failures=$((failures + 1))
  fi
}

fresh
expect pass "this tree as it is" "guard: all checks passed"

fresh; edit .cargo/audit.toml -e '/"RUSTSEC-2026-0620"/d'
expect fail "the exception is removed from .cargo/audit.toml" "is not ignored in .cargo/audit.toml"

fresh; printf '[advisories]\nignore = []\n' > "$WORK/t/deny.toml"
expect fail "a deny.toml that does not list the exception" "deny.toml exists but does not list"

fresh; edit Cargo.lock -e 's/97fb8b7c4503de7d6ae7b42ab72a5a59857b4c937ec27a3d4539dba95b5ab2be/0000000000000000000000000000000000000000000000000000000000000000/'
expect fail "the 4.1.3 copy has another checksum" "curve25519-dalek 4.1.3 (0000000000000000"

fresh; edit Cargo.lock -e '/^name = "curve25519-dalek"$/{n;s/^version = "5\.1\.0"$/version = "5.0.0"/;}'
expect fail "the libp2p copy is 5.0.0 (unpatched, not reviewed)" "curve25519-dalek 5.0.0 ("

fresh; edit Cargo.lock -e '/^name = "curve25519-dalek"$/{n;s/^version = "4\.1\.3"$/version = "5.1.1"/;}'
expect fail "no reviewed 4.1.3 copy is left" "has left Cargo.lock"

fresh; edit rust-toolchain.toml -e 's/^channel *= *"stable"/channel    = "nightly"/'
expect fail "rust-toolchain.toml selects nightly" "channel is \"nightly\", not stable"

fresh; edit .github/workflows/release.yml -e 's/toolchain: stable/toolchain: nightly/'
expect fail "release.yml installs nightly" "release.yml installs toolchain \"nightly\""

fresh; edit .github/workflows/aarch64-musl.yml -e 's/--default-toolchain stable/--default-toolchain beta/'
expect fail "aarch64-musl.yml installs beta" "aarch64-musl.yml installs toolchain \"beta\""

fresh; mkdir -p "$WORK/t/.cargo"; printf '[build]\nrustflags = ["-C", "target-cpu=native"]\n' > "$WORK/t/.cargo/config.toml"
expect fail ".cargo/config.toml sets target-cpu=native" ".cargo/config.toml sets compiler flags"

fresh
expect fail "RUSTFLAGS sets an AVX-512 target feature" "RUSTFLAGS in this environment sets" RUSTFLAGS="-C target-feature=+avx512ifma,+avx512vl"

fresh; rm "$WORK/t/.github/workflows/release.yml"
expect fail "a build path is missing" "build path .github/workflows/release.yml is missing"

if [ "$failures" -ne 0 ]; then
  echo "curve25519-dalek exception guard self-test: $failures of $n case(s) failed"
  exit 1
fi
echo "curve25519-dalek exception guard self-test: all $n cases passed"
