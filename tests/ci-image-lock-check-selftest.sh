#!/usr/bin/env bash
# ci-image-lock-check-selftest.sh — assert the contract of
# scripts/ci-image-lock-check.sh.
#
# The failure class this control exists for: the CI image is built from one
# commit's lockfiles and the pipeline runs it against a commit whose
# lockfiles differ, so every cargo job dies in seconds with "candidate
# versions found which didn't match". The check must report that once, with
# the digests, before the cargo jobs start.
#
# Cases:
#   - the image's digests match the checkout  -> pass
#   - a digest differs                         -> fail, naming the lockfile
#   - the image predates the control (no baked digests) -> pass, no comparison
#   - the checkout has no such lockfile        -> fail, naming the lockfile
#   - a broken digest file (absolute path)     -> fail with the usage exit code
#
# Usage: bash tests/ci-image-lock-check-selftest.sh
# Exits non-zero if any assertion fails. Requires only bash + sha256sum.
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
CHECK="$SCRIPT_DIR/../scripts/ci-image-lock-check.sh"
WORK=$(mktemp -d)
trap 'find "$WORK" -depth -delete 2>/dev/null || true' EXIT

pass=0
fail=0

assert_status() {
    local name="$1" expected="$2" actual="$3"
    if [[ "$expected" == "$actual" ]]; then
        pass=$((pass + 1))
    else
        echo "FAIL $name: expected exit $expected, got $actual"
        fail=$((fail + 1))
    fi
}

assert_contains() {
    local name="$1" haystack="$2" needle="$3"
    if [[ "$haystack" == *"$needle"* ]]; then
        pass=$((pass + 1))
    else
        echo "FAIL $name: expected output to contain [$needle]"
        echo "  got: $haystack"
        fail=$((fail + 1))
    fi
}

# A checkout with one lockfile, and a digest file describing an image.
make_case() {
    local dir="$1" content="$2"
    mkdir -p "$dir/fuzz"
    printf '%s' "$content" > "$dir/Cargo.lock"
    printf 'fuzz-lock\n' > "$dir/fuzz/Cargo.lock"
    mkdir -p "$dir/digests"
    sha256sum "$dir/Cargo.lock" "$dir/fuzz/Cargo.lock" \
        | sed "s|$dir/||" > "$dir/digests/current"
}

run_check() {
    local checkout="$1" digests="$2"
    set +e
    OUT=$(CI_LOCK_DIGESTS_FILE="$digests" bash "$CHECK" "$checkout" 2>&1)
    STATUS=$?
    set -e
}

# --- case 1: the image matches the checkout -------------------------------
c="$WORK/match"
make_case "$c" "root-lock
"
run_check "$c" "$c/digests/current"
assert_status "match" 0 "$STATUS"
assert_contains "match" "$OUT" "match this checkout"

# --- case 2: the image was built from another lockfile --------------------
c="$WORK/stale"
make_case "$c" "root-lock
"
printf '%064d  Cargo.lock\n' 0 > "$c/digests/current"
printf '%s  fuzz/Cargo.lock\n' "$(sha256sum "$c/fuzz/Cargo.lock" | cut -d' ' -f1)" \
    >> "$c/digests/current"
run_check "$c" "$c/digests/current"
assert_status "stale" 1 "$STATUS"
assert_contains "stale" "$OUT" "STALE IMAGE"
assert_contains "stale" "$OUT" "Cargo.lock"

# --- case 3: the image predates the control -------------------------------
c="$WORK/no-digests"
make_case "$c" "root-lock
"
run_check "$c" "$WORK/absent-digests"
assert_status "no-digests" 0 "$STATUS"
assert_contains "no-digests" "$OUT" "predates this control"

# --- case 4: the checkout has no such lockfile ----------------------------
c="$WORK/missing-lock"
make_case "$c" "root-lock
"
printf '%s  Cargo.lock\n' "$(sha256sum "$c/Cargo.lock" | cut -d' ' -f1)" \
    > "$c/digests/current"
printf '%s  fuzz/Cargo.lock\n' "$(sha256sum "$c/fuzz/Cargo.lock" | cut -d' ' -f1)" \
    >> "$c/digests/current"
mv "$c/fuzz/Cargo.lock" "$c/fuzz/Cargo.lock.hidden"
run_check "$c" "$c/digests/current"
assert_status "missing-lock" 1 "$STATUS"
assert_contains "missing-lock" "$OUT" "MISSING fuzz/Cargo.lock"

# --- case 5: a broken digest file ----------------------------------------
c="$WORK/broken"
make_case "$c" "root-lock
"
printf '%s  /etc/passwd\n' "$(sha256sum "$c/Cargo.lock" | cut -d' ' -f1)" \
    > "$c/digests/current"
run_check "$c" "$c/digests/current"
assert_status "broken" 2 "$STATUS"

echo "ci-image-lock-check-selftest: $pass passed, $fail failed"
[[ "$fail" -eq 0 ]]
