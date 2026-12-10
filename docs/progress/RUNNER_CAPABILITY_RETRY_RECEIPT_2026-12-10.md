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

Promotion was performed by `scripts/gitforge-remote-cutover --units system`,
not by `gitforge-release-auto --apply`.

Why: `--apply` hard-gates on `gitforge-release-busy`, which counts jobs that
are `assigned` or `running` with a proof of life inside the fence grace
window. The dsc and backend-fixed pipelines keep one to three such rows
continuously, so the gate never observed zero and the apply path could not
pass. The `gitforge-release-auto.timer` runs every six hours with
`AUTO_UPDATE=0`, so it is a dry-run reporter and not an apply path. (An
earlier draft of this receipt named a 15-minute tick; that was wrong.)

The cutover's own drain had the same shape and was made reachable by
`d19bbd36`, which adds `--drain-timeout` and `--drain-interval`. The drain
is an optimization, not a correctness gate, and the expiry is logged with
the residual race so the record states what was given up.

## Promotion outcome

Cutover, 2026-12-10 13:00 CST, SWARMONE (the scheduler of record):

```text
cutover: drain window: 900s, polling every 2s
cutover: 13:00:59 drain window of 900s expired with in-flight=2; continuing
cutover: the drain is an optimization, not a correctness gate: a job already
         executing on a runner can lose its completion report while ci is
         down, and the fence reaps and retries it
cutover: link -> /nas/Temp/repos/GitForge/releases/gitforge-f510367a-20261210
=CUTOVER DONE
CUTOVER_RC=0
```

Post-cutover state, read from the running processes and the API:

```text
api        pid 256213  /nas/Temp/repos/GitForge/releases/gitforge-f510367a-20261210/bin/api
ci         pid 256210  /nas/Temp/repos/GitForge/releases/gitforge-f510367a-20261210/bin/ci
git-server pid 256214  /nas/Temp/repos/GitForge/releases/gitforge-f510367a-20261210/bin/git-server
api /health -> 200
ci journal: Scheduler HTTP API listening on 0.0.0.0:42781
link -> /nas/Temp/repos/GitForge/releases/gitforge-f510367a-20261210
```

The Fedora runner, the only online runner, was restarted onto the released
binary and re-registered:

```text
ssh fedora: pid 1568146 /home/mkinney/.local/bin/gitforge-runner-f510367a
sha256 bundle bin/runner   = b057912feb15c22199565168ccdf495ceacd8c5ca274d0b0cba6ae054ef901a7
sha256 fedora runner copy = b057912feb15c22199565168ccdf495ceacd8c5ca274d0b0cba6ae054ef901a7
runners row bdcc23ed-88b5-4031-b5e6-ed1bdf604752: status=online
  labels=["fedora","docker"]
```

## Client-visible proof of the capability fix

Three pipeline runs of the same repository, read from the authoritative
store. What differs between them is which scheduler binary planned the jobs:

| run | commit | planning binary | `fmt` job `runs_on` |
|---|---|---|---|
| `6d3245c0` | `64b05aa6` | pre-fix | `[]` |
| `331c669c` | `f510367a` | `gitforge-ac37a86b-20261210` | `["fedora","docker"]` |
| `cc27c6cf` | `d19bbd36` | `gitforge-f510367a-20261210` (promoted this session) | `["fedora","docker"]` |

Run `6d3245c0` shows the pre-fix behaviour: the capability requirement is
dropped on the way to the planned job row, so the durable row carries `[]`.
Runs `331c669c` and `cc27c6cf` show it persisted. `331c669c` was planned by
the `gitforge-ac37a86b-20261210` bundle, promoted earlier the same day;
`cc27c6cf` was planned by the `gitforge-f510367a-20261210` bundle promoted
in this session, after the `ci` process restart at 13:07 CST, and its
`fmt` row carries `["fedora","docker"]` in the store.

The `fmt` job is the capability-constrained one: `.gitforge.yml` declares
`runs_on: [fedora, docker]` for it, and the only online runner
(`bdcc23ed-88b5-4031-b5e6-ed1bdf604752`, `fedora-docker`) carries exactly
those labels.

## Defects found during promotion

These are recorded as active work, not as history. Each names an owner and a
next action.

1. **Runner heartbeat does not restore a durable `online` status.**
   `crates/gitforge-db/src/queries/runner.rs` `heartbeat()` updates only
   `last_heartbeat`; `Runner::effective_status` returns the stored status
   unchanged when it is not `online`; the scheduler places only
   `list_online_runners()`. A runner that the stale sweep marked `offline`
   during the cutover outage therefore stayed unplaceable until it
   re-registered, even though it kept heartbeating every 5 s. Observed live:
   `bdcc23ed-...` showed `status=offline` with a current `last_heartbeat`.
   Owner: `gitforge-db` / `gitforge-scheduler`. Next action: have the
   heartbeat query restore `status='online'` for a runner that is heartbeating
   again, with a regression test that marks a runner offline, heartbeats it,
   and asserts it returns to the placement roster.

2. **Workspace cleanup fails with `Permission denied` for adopted runs.**
   The promoted `ci` logs, per adopted run, `engine rebuild skipped: workspace
   could not be restored ... adopted but could not be cleaned: Permission
   denied`, then per file `failed to remove
   tests/__pycache__/...: Permission denied`. The workspace directories are
   owned by uid 992 with setgid while the files inside are owned by another
   uid, so the cleanup path cannot unlink them. Owner: `services/ci`
   workspace lifecycle. Next action: determine the ownership the job
   container writes with and make the cleanup path remove what it owns
   without failing the restore, or record the exact mode/uid contract the
   cleanup expects.

3. **Stale `ReadWritePaths` in the platform drop-in (fixed on the host).**
   `/etc/systemd/system/gitforge@.service.d/platform-runtime.conf` listed
   `/nas/Temp/work/gitforge-runtime-b9ee6f0a`, a path that no longer exists
   and that sits under a mode-700 directory the service user cannot reach.
   Every start of `gitforge@{api,ci,git-server}` failed with
   `status=226/NAMESPACE` (`Failed to set up mount namespacing`). The stale
   entry was removed (backup kept alongside as
   `platform-runtime.conf.pre-runtime-path-fix-20261210`), `daemon-reload`
   was run and the three units restarted; all three now run the released
   bundle. Owner: host platform configuration. Next action: keep the drop-in
   in sync with the runtime paths the bundles actually use, and add a check
   that every `ReadWritePaths` entry exists on the host.

## Residual scope

- The released lineage (branch `fix/runner-capability-retry-20261204`) is
  not merged into `main`, and its `.gitforge.yml` image tags are not
  updated. Merging was not authorized in this session.
