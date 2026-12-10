# GitForge runner-capability retry release receipt — 2026-12-10

## Scope

This receipt covers the release of the runner-capability retry fix on
branch `fix/runner-capability-retry-20261204`, from the previously promoted
bundle `gitforge-ac37a86b-20261210` to `gitforge-f510367a-20261210`.

## Commits released

- `f27f93fa` fix(ci): carry the job's capability requirement into the dispatch plan
- `ac37a86b` style(tests): apply rustfmt to the capability regression test
- `64b3067d` fix(ci): keep the capability requirement on the planned job row
- `03d44d80` fix(db): arm the commit fault on every pooled connection
- `f510367a` fix(runner): make the sandbox timeout test exercise the deadline

## What the fix changes

`services/ci/src/main.rs` now carries the job's `runs_on` capability
requirement into the dispatch plan and keeps it on the durable planned job
row. Before the fix, the requirement was dropped on the way to
`planned_job_row()`, so the persisted row lost the capability the scheduler
later evaluates, and a job whose labels no runner matched could be retried
forever against a runner that could never satisfy it. With the requirement
persisted, `crates/gitforge-scheduler/src/assigner.rs` can classify the
mismatch as `DeferredReason::CapabilityMismatch` and the row's
`deferred_reason` records `capability_mismatch` instead of a silent retry
loop.

Two pre-existing test defects were found while validating the fix and are
fixed in the same release:

- `crates/gitforge-db/tests/integration.rs` (`03d44d80`) armed the injected
  COMMIT fault on only one pooled connection, so the test could pass
  vacuously when the transaction landed on a different connection. It now
  holds every pooled connection and arms the fault on each.
- `crates/gitforge-runner/src/executor.rs` (`f510367a`) used a 5 s job
  deadline that also served as the sandbox-acquisition budget. On a slow
  host the acquisition consumed the whole budget and the job failed with
  `failed to create sandbox: acquisition timed out`, which does not contain
  the substring `timeout` the assertion looked for. The test now uses a
  deadline comfortably longer than any acquisition and asserts
  `result.timed_out` directly.

## Build

Built on the Fedora host (heavy builds do not run on SWARMONE) from a
disposable clone of the branch:

```text
http://192.168.1.201:42782/mkinney/gitforge.git
branch fix/runner-capability-retry-20261204
HEAD f510367a566e151c067bb1786af62bbfcc744b36
```

Command:

```text
bash scripts/gitforge-release-build ~/work/gf-src-03d44d80 ~/work/gf-rel-target-f510367a
```

Result: exit 0. The four installed binaries (`api`, `ci`, `git-server`,
`runner`) carry the build stamps:

```text
commit=f510367a566e151c067bb1786af62bbfcc744b36 dirty=false
built=2026-12-10T16:45:24Z toolchain=rustc 1.99.1 (58cf8f9c3 2026-10-13)
```

Each build used a dedicated target directory. Two builds sharing one target
directory overwrite each other's source-root binaries, and the release then
ships a binary stamped with the wrong commit.

## CI evidence

Pipeline run `331c669c` on commit `f510367a` succeeded 9/9:
`clippy`, `coverage`, `detect-changes`, `docker-integration`, `fmt`, `fuzz`,
`lint`, `release-contract`, `test`.

## Release gate and bundle

Cut on SWARMONE, because `gitforge-release-gate` reads the authoritative
store at `/var/lib/gitforge/gitforge.db`, a path that does not exist on
Fedora.

```text
gitforge-release-preflight  -> PASSED
gitforge-release-gate       -> PASSED (run 331c669c green, 9/9 jobs satisfied
                               covering the persisted definition)
gitforge-release-bundle     -> /nas/Temp/repos/GitForge/releases/gitforge-f510367a-20261210
gitforge-release-verify     -> valid bundle=gitforge-f510367a-20261210
                               source=f510367a binaries=4 scheduler-owner=ci
```

The bundle contains 12 files with `READY`, `MANIFEST.sha256` and
`RELEASE_METADATA.txt`.

## Promotion

Promotion is performed by `gitforge-release-auto --apply`, which promotes
the bundle, restarts `gitforge@api`, `gitforge@git-server`, `gitforge@ci`
and `gitforge@runner`, health-verifies the API, and rolls back on failure.
The cutover is gated on the authoritative in-flight job count from
`gitforge-release-busy`; while other repositories have jobs running, the
pass defers cleanly and the systemd timer
`gitforge-release-auto.timer` retries on its next 15-minute tick.

Promotion state at the time of writing is recorded in the promotion
section below.

## Residual scope

- The released lineage (branch `fix/runner-capability-retry-20261204`) is
  not merged into `main`, and its `.gitforge.yml` image tags are not
  updated. Merging was not authorized in this session.
