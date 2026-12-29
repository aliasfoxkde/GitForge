# Pre-warmed Rust CI image for the local GitForge pipeline (gitforge-ci).
#
# The pipeline's jobs run offline behind CARGO_NET_OFFLINE=true (crates.io
# transfers from this network stall mid-run), so the crate registry for the
# committed Cargo.lock is baked in and jobs start compiling immediately.
# When the lockfile changes (e.g. an audited-dependency bump) the cache no
# longer matches and every cargo job fails in seconds with "candidate
# versions found which didn't match" — that is the signal to rebuild and
# bump the tag.
#
# Rebuild (from a clean checkout of the commit whose Cargo.lock you want
# baked; the manifest-and-source-only context keeps the 30GB+ target/
# directory out of the build):
#
#   tmp=$(mktemp -d)
#   git archive HEAD Cargo.toml Cargo.lock crates services fuzz \
#       | tar -x -C "$tmp"
#   cp infrastructure/docker/ci-rust.Dockerfile "$tmp"/
#   docker build -f ci-rust.Dockerfile -t dsc-ci-rust:N "$tmp"
#
# `fuzz` must be in the archive list — the Dockerfile COPYs it, and a
# context without it fails with "COPY fuzz/ fuzz/: not found". The `cp`
# is deliberate: it takes the WORKING-TREE Dockerfile, so uncommitted
# tooling changes ride along; everything else is archived from HEAD.
#
# Then update the `image:` fields in .gitforge.yml to the new tag. The image
# is shared with the dsc pipeline's toolchain naming, hence the dsc-ci-rust
# prefix; the cache content is GitForge's workspace.
#
# Size guard: originally because the daemon's vfs storage driver copied the
# image's full layer stack on every `docker create`, under the runner's hard
# 60-second sandbox-acquisition cap. Storage has since moved to overlay2
# (creation is fast now); the ~2.5GB cap stays as disk hygiene on a shared
# NAS volume.
FROM rust:1-slim-bookworm

# openssl-sys needs pkg-config + libssl headers; git is a test dependency
# (ssh/https protocol suites drive a real git client) and openssh-client
# supplies ssh-keygen, which the hermetic git_ssh_protocol suite spawns.
# python3 runs the route-docs drift gate; python3-yaml backs the strict
# config/ledger validators (Amortyx-Stack's scripts-check.sh hard-fails
# without it even in non-strict mode) and python3-pyflakes gives the
# Python lint name-level checks instead of compile-only; g++ compiles
# libFuzzer's vendored C++ runtime when the fuzz job builds its targets;
# shellcheck is the lint job's gate over the shell surfaces (scripts +
# systemd units).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        pkg-config libssl-dev curl ca-certificates git openssh-client \
        python3 python3-yaml python3-pyflakes g++ shellcheck \
    && rm -rf /var/lib/apt/lists/*

# Slim images ship the minimal rustup profile; the pipeline needs both linters.
RUN rustup component add rustfmt clippy

# Coverage gate: llvm-tools supplies llvm-profdata/llvm-cov and
# cargo-llvm-cov drives them; both are baked so the pipeline's coverage
# job stays inside the offline contract. Network use is build-time only.
RUN rustup component add llvm-tools-preview \
    && cargo install cargo-llvm-cov --locked

# Fuzz gate: cargo-fuzz targets build with nightly and -Zbuild-std (needs
# the rust-src component) and libfuzzer-sys links its vendored libFuzzer
# via cc (needs g++ above). All baked here so the offline fuzz job can
# build its targets in the container.
RUN rustup toolchain install nightly --profile minimal --component rust-src \
    && cargo +nightly install cargo-fuzz --locked

# Toolchain contract (F25): the toolchain is frozen at image build time.
# Jobs run with no egress — `rustup toolchain install` inside a job stalls
# on the download and dies mid-run, which is exactly how run 6d5bac16
# failed. The runner now refuses such steps at preflight, so the only way
# to change the toolchain is to change it HERE, rebuild, and bump the tag:
#
#   RUN rustup toolchain install 1.95 --profile minimal
#   ENV RUSTUP_TOOLCHAIN=1.95
#
# Remember the rust-toolchain.toml files in job workspaces override
# RUSTUP_TOOLCHAIN and will trigger a silent download; pin them to the
# baked version.

# Warm the crate registry from the committed lockfile so runtime jobs never
# hit crates.io. Must come before the offline flag: this is the one step
# that is allowed to use the network.
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
COPY services/ services/
RUN cargo fetch --locked

# The fuzz harness is a separate workspace with its own lockfile; its
# dependency tree (libfuzzer-sys) is not in the main lockfile, so it gets
# its own warm cache before the offline flag lands.
COPY fuzz/ fuzz/
RUN cd fuzz && cargo fetch --locked

# The digests of the lockfiles this image was built from are baked in, so a
# job can tell in one second whether the image it runs matches the commit
# under test. scripts/ci-image-lock-check.sh compares them with the
# checkout's lockfiles and reports a stale image once, with the rebuild
# command, instead of letting every cargo job die with "candidate versions
# found which didn't match".
RUN sha256sum Cargo.lock fuzz/Cargo.lock > /usr/local/share/ci-lock-digests
ENV CI_LOCK_DIGESTS_FILE=/usr/local/share/ci-lock-digests

# Once the cache is warm, any crate that escapes it means the image is stale
# relative to Cargo.lock — fail the job in seconds with a clear message
# instead of hanging on a stalled download for minutes.
ENV CARGO_NET_OFFLINE=true \
    CARGO_TERM_COLOR=always
