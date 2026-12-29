# Receipt — the stale CI image and the Docker API version (2026-12-29)

Two failure classes made the platform's own pipeline red for reasons that
were not code defects. Both are now fixed by a tool, not by a procedure:
the class that was mechanical became a check, and the class that was a
version negotiation became one shared helper.

## 1. A stale CI image is reported before the cargo jobs start

**Symptom.** The cargo jobs run offline against the crates.io registry baked
into the `dsc-ci-rust:<tag>` image. When the committed lockfiles move, the
baked cache stops matching and every cargo job dies within seconds with
"candidate versions found which didn't match" — a message that names neither
the image nor the lockfile. The class recurred across tags 16, 18, 19, 20
and 28.

**Control (a tool, not a runbook step).**

| Piece | Where | What it does |
|---|---|---|
| Baked lock digests | `infrastructure/docker/ci-rust.Dockerfile` | the image records `sha256sum Cargo.lock fuzz/Cargo.lock` in `/usr/local/share/ci-lock-digests`; `ENV CI_LOCK_DIGESTS_FILE` points at it |
| The check | `scripts/ci-image-lock-check.sh` | the first step of the `detect-changes` job compares the image's digests with the checkout's and reports a stale image **once**, with both digests and the rebuild command, before any cargo job starts |
| The repair | `scripts/ci-image-build.sh <tag>` | one command: rebuilds the image from the current commit's lockfiles and rewrites every `image: dsc-ci-rust:<n>` field in `.gitforge.yml` |
| The contract | `tests/ci-image-lock-check-selftest.sh` | 10 assertions over the check's behaviour |

**Evidence.** Run `9f94563e`, job `detect-changes`: "ci-image-lock-check: the
image's baked lock digests match this checkout". Images 28 and 29 exist on
the runner host (Fedora); the image store lives on Fedora because the
runner's 60-second sandbox-acquisition cap rules out a build at run time.

## 2. The Docker API version is negotiated, not demanded

**Symptom.** The cargo-group bump (#407) raised `bollard` to 0.22.0, whose
`API_DEFAULT_VERSION` is `ClientVersion { 1, 57 }`. The runner's daemon
speaks at most API 1.55, so every docker-backed operation failed with

```
Docker responded with status code 400: client version 1.57 is too new.
Maximum supported API version is 1.55
```

One dependency bump therefore took down every docker-backed operation at
once, on a host whose daemon is older than the client library.

**Fix.** `crates/gitforge-sandbox/src/docker.rs` gains one shared helper,
`connect_docker(socket, client_timeout)`, which connects and then asks the
daemon which API version it speaks (`Docker::negotiate_version()`). Both
callers use it: `DockerSandbox::connect_required()` and
`DockerContainerSource::connect_with_timeout()` in
`crates/gitforge-sandbox/src/reconciler.rs`. The same build now works against
old and new daemons.

**Regression.** `executor::tests::test_real_docker_job_timeout_reaps_sandbox`
— the test that failed on every affected run.

**Evidence.**

| Evidence | Result |
|---|---|
| Fedora compile check — `cargo check -p gitforge-sandbox -p gitforge-runner` (lease wrapper) | `Finished dev profile`, exit 0 |
| Platform run `19acc4df` on `334abd96` (`ci/image-lock-digest`) | 9 of 9 jobs succeeded, including `docker-integration` |
| Platform run `0f3a622c` on `334abd96` (`mirror/pr-411`) — the tree that became `main` | `docker-integration` **succeeded** |
| Platform run `10ec4d44` on `b02b95a8` (`mirror/main`, before the fix) | `docker-integration` **failed** with the exact 1.57 error above — the discriminating contrast |
| GitHub PR #411 | merged 2026-12-29T16:53:03Z → `41d6aeca` (rebase merge) |

## 3. A formatting defect the `fmt` lane caught

The negotiation commit `5a6131de` hand-edited three call sites and merged
the signature line of `cpu_quota_micros` into its first body line. The
`fmt` lane failed the branch run `e13001ed` on exactly those three diffs.
`334abd96` applies `cargo fmt --all`; the lane went green on the next run.
The lane is the control that worked — nothing was weakened to make it pass.

## Open item — the platform's `main` is behind the mirror's `main`

The platform's `main` (`gitforge-ci`, tip `3fb35701`, 2026-12-23) does not
contain twelve merged pull requests that the mirror's `main` has, including
#407 (the cargo-group bump that caused the failure above) and #410 (the
image bump to tag 28). The two lines share history only up to `adac699a`
(2026-11-24).

The fix therefore lives on the mirror's line, and the platform validates it
through the `mirror/...` refs the bridge publishes — which is how the
`docker-integration` evidence above was produced.

Merging the two lines is a **separate campaign**, not a side effect of this
work: the merge conflicts in 18 files across the platform's core crates,
`Cargo.lock`, `fuzz/Cargo.lock` and the CI workflows, and it needs its own
receipt in the shape of `docs/progress/MIRROR_RECONCILIATION_2026-12-23.md`
(same conflict-resolution rules: Rust sources from the mirror side, the
bridge workflow from the platform side, `codeql.yml` from the mirror side),
its own platform pipeline run, and a fast-forward of both remotes from the
single merge commit.

- **Owner:** the platform maintainer.
- **Next action:** cut `reconcile/main-<date>` from the mirror's `main`,
  merge the platform's `main` into it, resolve by the 2026-12-23 rules,
  validate on the platform pipeline, then push the merge commit to both
  remotes (it fast-forwards both).
- **Status:** open. Nothing in this receipt depends on it.

## Commits

| SHA | Subject |
|---|---|
| `9858b2a9` | `ci(lane): detect a stale CI image before the cargo jobs start` |
| `0a55146a` | `ci(lane): build image tag 29 and point the pipeline at it` |
| `acde544d` | `docs(ci): record the current pipeline chain and the image rebuild path` |
| `5a6131de` | `fix(sandbox): negotiate the Docker API version instead of demanding the newest` |
| `334abd96` | `style(sandbox): apply rustfmt to the API-version negotiation change` |
| `41d6aeca` | the rebase merge of PR #411 into the mirror's `main` |
