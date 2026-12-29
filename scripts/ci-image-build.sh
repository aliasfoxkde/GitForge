#!/usr/bin/env bash
# ci-image-build.sh — rebuild the pipeline's Rust CI image from this
# checkout's lockfiles and point .gitforge.yml at the new tag.
#
# The pipeline's cargo jobs run offline behind CARGO_NET_OFFLINE=true, so the
# crate registry they use is the one baked into the image. When the committed
# lockfiles change, the baked cache no longer matches and every cargo job
# fails in seconds with "candidate versions found which didn't match". The
# repair is to rebuild the image from the new lockfiles and bump the tag that
# .gitforge.yml names.
#
# This script performs that repair in one command, so the procedure does not
# drift from the tool: it takes the tag to build, builds the image from the
# current commit's lockfiles, and rewrites every `image: dsc-ci-rust:<n>`
# field in .gitforge.yml to the new tag. The baked lock digests make a
# mismatched image detectable by scripts/ci-image-lock-check.sh instead of by
# a wall of cargo errors.
#
# The image must exist on the host the runner uses — the runner's sandbox
# acquisition cap rules out building or pulling at run time. The image store
# lives on the build host (Fedora), so the build runs there; the rewritten
# .gitforge.yml is a single file and can be copied back from that host.
#
# Usage:
#   bash scripts/ci-image-build.sh <tag> [--rewrite-only]
#
#   --rewrite-only   do not build; only rewrite the image fields in
#                    .gitforge.yml to <tag>. Used when the image was built
#                    on another host and only the definition is updated here.
#
# Exit codes: 0 = image built and .gitforge.yml rewritten, non-zero on a
# build failure or a failed rewrite.
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
IMAGE_PREFIX="dsc-ci-rust"
DOCKERFILE="infrastructure/docker/ci-rust.Dockerfile"

usage() {
    echo "usage: bash scripts/ci-image-build.sh <tag> [--rewrite-only]" >&2
    exit 2
}

tag=""
rewrite_only=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --rewrite-only) rewrite_only=1; shift ;;
        -h|--help) usage ;;
        -*) echo "unknown option: $1" >&2; usage ;;
        *)
            [[ -z "$tag" ]] || usage
            tag="$1"
            shift
            ;;
    esac
done

[[ -n "$tag" ]] || usage
[[ "$tag" =~ ^[0-9]+$ ]] || {
    echo "the tag must be a number (the image name is $IMAGE_PREFIX:<tag>)" >&2
    exit 2
}

cd "$ROOT"
image="$IMAGE_PREFIX:$tag"

if [[ "$rewrite_only" -eq 0 ]]; then
    # The context is the manifest-and-source files only: the Dockerfile COPYs
    # these paths, and including target/ would make the build context
    # enormous. `fuzz` must be in the list — the Dockerfile COPYs it, and a
    # context without it fails with "COPY fuzz/ fuzz/: not found".
    ctx=$(mktemp -d)
    trap 'find "$ctx" -depth -delete 2>/dev/null || true' EXIT

    git archive HEAD Cargo.toml Cargo.lock crates services fuzz | tar -x -C "$ctx"
    # The Dockerfile is taken from the working tree, so an uncommitted tooling
    # change rides along; everything else is archived from HEAD.
    cp "$DOCKERFILE" "$ctx/ci-rust.Dockerfile"

    docker build --security-opt label=disable \
        -f "$ctx/ci-rust.Dockerfile" -t "$image" "$ctx"
fi

# Point the pipeline at the new tag. Every cargo job names the same image, so
# one rewrite covers the whole definition.
before=$(grep -c "image: $IMAGE_PREFIX:" .gitforge.yml || true)
sed -i -E "s|image: $IMAGE_PREFIX:[0-9]+|image: $image|g" .gitforge.yml
after=$(grep -c "image: $image" .gitforge.yml || true)

if [[ "$before" -eq 0 ]]; then
    echo "ci-image-build: .gitforge.yml named no $IMAGE_PREFIX image; nothing to rewrite" >&2
    exit 1
fi
if [[ "$after" -ne "$before" ]]; then
    echo "ci-image-build: rewrote $after of $before image fields" >&2
    exit 1
fi

echo "ci-image-build: $image is built and $after image fields in .gitforge.yml now name it"
echo "next: commit .gitforge.yml, push, and let the pipeline validate the new tag"
