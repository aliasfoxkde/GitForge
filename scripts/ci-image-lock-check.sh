#!/usr/bin/env bash
# ci-image-lock-check.sh — fail fast when the CI image was not built from
# this checkout's lockfiles.
#
# The pipeline's cargo jobs run offline behind CARGO_NET_OFFLINE=true, so the
# crate registry the jobs use is the one baked into the image. When the
# committed lockfiles change, that baked cache no longer matches and every
# cargo job dies in seconds with "candidate versions found which didn't
# match" — a symptom that names neither the image nor the lockfile.
#
# This check closes that gap in the pipeline itself: the image carries the
# digests of the lockfiles it was built from (baked by
# infrastructure/docker/ci-rust.Dockerfile), and this script compares them
# with the lockfiles of the commit under test. A mismatch is reported once,
# with the digests and the rebuild command, instead of as N confusing cargo
# failures.
#
# Usage: bash scripts/ci-image-lock-check.sh [checkout-root]
# Exit codes: 0 = the image matches (or predates the control), 1 = stale
# image, 2 = the script itself is broken.
set -euo pipefail

DIGEST_FILE="${CI_LOCK_DIGESTS_FILE:-/usr/local/share/ci-lock-digests}"
ROOT="${1:-.}"

if [[ ! -d "$ROOT" ]]; then
    echo "ci-image-lock-check: no such checkout root: $ROOT" >&2
    exit 2
fi

# An image built before this control carries no digests. There is nothing to
# compare, so the check reports that it cannot verify and lets the job run —
# the cargo jobs remain the authoritative signal for such an image.
if [[ ! -f "$DIGEST_FILE" ]]; then
    echo "ci-image-lock-check: no baked lock digests at $DIGEST_FILE;" \
         "the image predates this control, skipping the comparison"
    exit 0
fi

status=0
while read -r want path; do
    [[ -z "${want:-}" || -z "${path:-}" ]] && continue
    case "$path" in
        /*) echo "ci-image-lock-check: unexpected absolute path in $DIGEST_FILE: $path" >&2
           exit 2 ;;
    esac
    file="$ROOT/$path"
    if [[ ! -f "$file" ]]; then
        echo "ci-image-lock-check: MISSING $path — the checkout has no such lockfile"
        status=1
        continue
    fi
    have=$(sha256sum "$file" | cut -d' ' -f1)
    if [[ "$have" != "$want" ]]; then
        echo "ci-image-lock-check: STALE IMAGE for $path"
        echo "  image built from: $want"
        echo "  this checkout has: $have"
        status=1
    fi
done < "$DIGEST_FILE"

if [[ "$status" -ne 0 ]]; then
    echo "ci-image-lock-check: the CI image does not match this commit's lockfiles."
    echo "  Rebuild it from this commit and bump the image tag:"
    echo "    bash scripts/ci-image-build.sh <new-tag>"
    exit 1
fi

echo "ci-image-lock-check: the image's baked lock digests match this checkout"
exit 0
