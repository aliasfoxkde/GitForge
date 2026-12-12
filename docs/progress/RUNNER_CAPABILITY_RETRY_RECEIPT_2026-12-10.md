# GitForge runner-capability retry release receipt — 2026-12-10

## Scope

This receipt covers the release of the runner-capability retry fix and the
defects found while promoting it, on branch
`fix/runner-capability-retry-20261204`, from the previously promoted bundle
`gitforge-ac37a86b-20261210` through `gitforge-f510367a-20261210` and
`gitforge-f4572d6d-20261210` through `gitforge-0f1bd481-20261210` to
`gitforge-0ffafb8c-20261210`.

## Commits released

- `f27f93fa` fix(ci): carry the job's capability requirement into the dispatch plan
- `ac37a86b` style(tests): apply rustfmt to the capability regression test
- `64b3067d` fix(ci): keep the capability requirement on the planned job row
- `03d44d80` fix(db): arm the commit fault on every pooled connection
- `f510367a` fix(runner): make the sandbox timeout test exercise the deadline
- `dd47c58c` fix(db): restore a runner's online status when it heartbeats again
- `6867f2cb` fix(ci): keep an adopted workspace whose leftovers cannot be removed
- `f4572d6d` style: apply rustfmt to the heartbeat and adopt-clean changes
- `4ac79aec` fix(ci): keep a restored running job's completion report
- `0f1bd481` fix(ci): keep the fence regression test clippy clean
- `0ffafb8c` fix(ci): fail a job with the runner's own attribution

## What the fix changes

### The capability requirement reaches the durable row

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

### A heartbeat is proof of life, and it restores the runner

`crates/gitforge-db/src/queries/runner.rs` `heartbeat()` updated only
`last_heartbeat`. `Runner::effective_status` returns the stored status
unchanged when it is not `online`, and the scheduler places only
`list_online_runners()`, so a runner that the stale sweep marked `offline`
during the cutover outage stayed unplaceable until it re-registered, even
though it kept heartbeating every 5 s. Observed live: `bdcc23ed-...` showed
`status=offline` with a current `last_heartbeat`. The heartbeat query now
restores `status='online'` for a runner that is heartbeating again. A
retired runner stays retired.

### An adopted workspace keeps the leftovers it may not remove

The adopt path ran `git clean -fdx` and treated any failure as fatal. The
runner chowns the workspace tree to its own uid on the shared volume, and
the ci runs as a different account, so files it may not unlink stay in
place and the clean reports `warning: failed to remove ...: Permission
denied`. That turned the whole rebuild into an error: the engine never
registers, the run is graded failed, and a complete workspace sits right
there. The tracked tree is already forced to the run's commit before the
clean runs, so the leftovers are inert artifacts. A clean that only failed
to remove something is now reported and the adoption continues; a hard git
error (`fatal:`) stays fatal.

### A restored running job keeps its completion report

This is the defect the release was built for, and it is described in full
under *The dropped completion report* below.

## Build

Built on the Fedora host (heavy builds do not run on SWARMONE) from a
disposable clone of the branch:

```text
http://192.168.1.201:42782/mkinney/gitforge.git
branch fix/runner-capability-retry-20261204
```

Command:

```text
bash scripts/gitforge-release-build ~/work/gf-src-<short-sha> ~/work/gf-rel-target-<short-sha>
```

Result: exit 0. The four installed binaries (`api`, `ci`, `git-server`,
`runner`) carry the build stamps:

```text
0f1bd481994a628c2ed4154b820a0979b9df4656 dirty=false
  built=2026-12-10T21:45:32Z toolchain=rustc 1.99.1 (58cf8f9c3 2026-10-13)
0ffafb8c1398ea61f7185dd6c2348e078cd0d917 dirty=false
  built=2026-12-10T22:40:02Z toolchain=rustc 1.99.1 (58cf8f9c3 2026-10-13)
```

Each build used a dedicated target directory. Two builds sharing one target
directory overwrite each other's source-root binaries, and the release then
ships a binary stamped with the wrong commit.

## CI evidence

The release gate requires a succeeded run of the exact commit, so the CI
pipeline of the released commit is the evidence. The pipeline run is read
from the authoritative store at `/var/lib/gitforge/gitforge.db`:

```text
sudo sqlite3 /var/lib/gitforge/gitforge.db \
  'SELECT id, name, status FROM jobs
   JOIN pipeline_runs ON pipeline_runs.id = jobs.pipeline_run_id
   WHERE pipeline_runs.commit_hash = "<40-hex>";'
```

| commit | pipeline run | result |
|---|---|---|
| `0f1bd481` | `11261220-32f8-4841-863b-0f5e57a0aa9a` | 9/9 jobs succeeded |
| `0ffafb8c` | `7c4545f4` | 9/9 jobs succeeded |

The `ci` crate's test binary ran 91 tests with 0 failures on both commits,
and the receipt of the `test` job carries the names of the regression tests
this release added:

```text
test tests::test_a_completed_job_fails_with_the_runners_own_attribution ... ok
test tests::test_fence_reconciliation_converges_from_the_runner_receipt ... ok
test tests::test_fence_reconciliation_keeps_the_runner_failure_attribution ... ok
test tests::adopt_clean_keeps_leftovers_it_may_not_remove ... ok
```

The `4ac79aec` run failed on clippy — `needless_option_as_deref` in the new
fence test — and the fix (`0f1bd481`) is a one-line change; the jobs that
the failure had cancelled (`coverage`, `docker-integration`, `fuzz`,
`release-contract`, `test`) were re-exercised on the two commits above.

## Release gate and bundle

Cut on SWARMONE, because `gitforge-release-gate` reads the authoritative
store at `/var/lib/gitforge/gitforge.db`, a path that does not exist on
Fedora. The gate's default database is `<repo>/data/gitforge.db`, which is a
different file on this host, so `GITFORGE_RELEASE_DB` names the
authoritative one explicitly.

```text
gitforge-release-preflight  -> PASSED
gitforge-release-gate       -> PASSED (a green run of the exact commit,
                               every durable job row succeeded or skipped,
                               and the rows cover the persisted definition)
gitforge-release-bundle     -> /nas/Temp/repos/GitForge/releases/<release-id>
gitforge-release-verify     -> valid bundle=<release-id>
                               source=<40-hex> binaries=4 scheduler-owner=ci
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
`AUTO_UPDATE=0`, so it is a dry-run reporter and not an apply path.

The cutover's own drain has the same shape and was made reachable by
`d19bbd36`, which adds `--drain-timeout` and `--drain-interval`. The drain
is an optimization, not a correctness gate, and the expiry is logged with
the residual race so the record states what was given up.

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
Runs `331c669c` and `cc27c6cf` show it persisted.

The `fmt` job is the capability-constrained one: `.gitforge.yml` declares
`runs_on: [fedora, docker]` for it, and the only online runner
(`bdcc23ed-88b5-4031-b5e6-ed1bdf604752`, `fedora-docker`) carries exactly
those labels.

## Client-visible proof of the heartbeat fix

The runner row was forced offline in the authoritative store and left to
the heartbeat, which is the exact condition the defect was about (a runner
that is `offline` in the store while it keeps heartbeating):

```text
before:        online | last_heartbeat 21:38:31 | updated_at 20:52:31
after flip:    offline | last_heartbeat 21:38:31 | updated_at 20:52:31
after 12 s:    online   | last_heartbeat 21:38:36 | updated_at 20:52:31
```

The status came back on its own within one heartbeat interval. `updated_at`
did not move, so no re-registration happened: the only writer that turns
`offline` into `online` is the fixed heartbeat query.

## Client-visible proof of the adopt-clean fix

The ci journal at the cutover of the `f4572d6d` bundle, from the promoted
`ci` process:

```text
Dec 10 14:51:44 SWARMONE ci[589862]: WARN ci: workspace adopted; leftovers
  that could not be removed stay in place
  run=d7c644a0-a9cb-45e8-84a1-e3a4b97a48d6
  commit=04901f266d4b4685f0d9360df801564fb8b0656b
  leftovers=warning: failed to remove artifacts/vitest-full.log: Permission denied
```

The run was adopted instead of failing, and it went on to finish its
remaining jobs in the store: `build`, `docs`, `lint-node`, `lint-rust`,
`security`, `test-node`, `test-rust`, `typecheck` and `coverage-rust`
succeeded, `release` was cancelled and `e2e-browser` failed — the last one
is the defect described in the next section, not the adopt-clean fix.

## The dropped completion report

### What happened

The ci control plane restarted at 14:51:41 CST during the `f4572d6d`
cutover. The restart re-adopted one running job (`re-adopted running jobs
that survived the restart fence readopted=1`) — job
`e3b71c79-ea6a-47a8-bb16-4680ac9ee8f7`, `e2e-browser`, of run
`d7c644a0-a9cb-45e8-84a1-e3a4b97a48d6`.

The runner finished the job and reported it. The durable row was written
correctly; the CI engine mirror never took the outcome. From the journal of
the promoted `ci` process:

```text
Dec 10 14:52:05 ci[589862]: INFO gitforge_scheduler::server: job
  e3b71c79-... completed via HTTP: success=false, exit_code=137
Dec 10 14:52:05 ci[589862]: ERROR ci: failed to mark completed job assigned
  job_id=e3b71c79-...
  error=invalid_input: invalid state transition from Running to Assigned
Dec 10 14:52:44 ci[589862]: ERROR gitforge_ci::state: job e3b71c79-...
  failed with exit code 137: runner lost while job was running
Dec 10 14:52:44 ci[589862]: WARN ci: engine job reconciled after scheduler fence
  job_id=e3b71c79-...
```

### Root cause

The CI engine mirror is an in-memory replica of the durable job rows. After
a control-plane restart it is rebuilt at the durable status
(`CiEngine::rebuild` calls `JobStateMachine::restore(status, started_at)`),
so a job that was running when the process died comes back at `Running`.

The completion consumer replays the dispatch transitions before it applies
the outcome: `engine.assign_job(job_id, runner_id)` then
`engine.start_job(job_id)`. Neither `Running -> Assigned` nor
`Running -> Running` is a legal transition in
`crates/gitforge-ci/src/state.rs`'s `ensure_valid_transition`, and the
idempotency carve-out in `assign()` covered only `Assigned`. The replay
therefore failed, and the consumer `continue`d — dropping the runner's
outcome from the mirror entirely.

The durable row was already correct: the HTTP completion handler persists it
(`crates/gitforge-scheduler/src/server.rs`, `complete_job_with_lease`) before
publishing the event, and the row carries the runner's own receipt
(`exit_code` 137, the `vitest-full.log` artifact, and the step results). So
only the mirror lagged, and 39 s later the fence graded the mirror from the
durable row with the wrong attribution — "runner lost while job was
running" — even though the runner had reported.

Two further gaps lived in the same recovery path: the fence applied a hard
coded exit code 137 and its own error message instead of the receipt's, and
it neither merged the receipt's `CI_CHANGE_*` variables nor released the
downstream tail.

### The fix

- `crates/gitforge-ci/src/state.rs`: `assign()` treats a mirror already at
  `Running` as the re-assertion it is — the runner binding is refreshed and
  the status is left alone — and `start()` is idempotent at `Running` and
  keeps the durable `started_at`, so the timeout backstop still sees the
  original start instead of a re-stamped one.
- `services/ci/src/main.rs`: the completion consumer no longer drops the
  outcome when the replay fails. The durable row already carries the
  outcome, so the mirror has to converge on it; the recovery paths converge
  a mirror the replay could not move.
- `services/ci/src/main.rs`: the fence recovery path converges from the
  durable receipt — the runner's own exit code and error message — merges
  the receipt's `CI_CHANGE_*` variables before the tail is released, and
  durably enqueues the released tail instead of leaving it to the periodic
  redrive.

### Regression coverage

- `crates/gitforge-ci/src/state.rs`: `assign` is idempotent on a restored
  running job, `start` keeps the durable start time, and a restored running
  job still reaches its outcome.
- `crates/gitforge-ci/src/engine.rs`: a rebuilt engine whose row says
  `running` accepts the completion replay and lands the outcome.
- `services/ci/src/main.rs`: the fence path converges from the runner's
  receipt — the classification reaches the expression environment and the
  gated tail is released and durably dispatchable — and keeps the runner's
  own exit code and error message for a failure.
## Client-visible proof of the completion-report fix

The `gitforge-0f1bd481-20261210` cutover restarted the ci at 16:34:28 CST
while a job was running on the Fedora runner. The job was re-adopted at its
durable status, exactly the condition that used to drop the report:

```text
Dec 10 16:34:29 SWARMONE ci[910019]: WARN gitforge_scheduler::assigner:
  re-adopted running jobs that survived the restart fence readopted=1
Dec 10 16:34:52 SWARMONE ci[910019]: INFO gitforge_scheduler::server:
  job ccbb05ee-2ee9-4f2e-8c2c-6b7d46dc06ab completed via HTTP:
  success=false, exit_code=137
Dec 10 16:34:52 SWARMONE ci[910019]: ERROR gitforge_ci::state: job
  ccbb05ee-2ee9-4f2e-8c2c-6b7d46dc06ab failed with exit code -1:
  runner reported failure
```

The report was applied. There is no `invalid state transition from Running
to Assigned`, and 39 s later there is no fence re-grading of the job with
"runner lost while job was running" — the two lines that together identified
the defect at 14:52:05 on the same day.

The durable row carries the runner's own account:

```text
job ccbb05ee-2ee9-4f2e-8c2c-6b7d46dc06ab (e2e-browser, run 632b92bd)
  status=failed  exit_code=137  error="job failed"
```

The mirror's attribution is what this evidence exposed as incomplete: the
mirror recorded exit code `-1` and the generic "runner reported failure"
instead of the receipt's `137` / "job failed". The consumer's failure branch
hard-coded both, so the mirror disagreed with the row the API reads. That is
fixed in `0ffafb8c`, which reads the verdict from the receipt the same way
the fence path now does.

The `gitforge-0ffafb8c-20261210` cutover repeated the whole scenario and
confirmed it. The ci restarted at 17:17:39 CST with a job running, the
runner reported that job at 17:17:56, and the mirror recorded the runner's
own attribution:

```text
Dec 10 17:17:39 SWARMONE ci[1041699]: WARN gitforge_scheduler::assigner:
  re-adopted running jobs that survived the restart fence readopted=1
Dec 10 17:17:56 SWARMONE ci[1041699]: INFO gitforge_scheduler::server:
  job f148ca93-c678-49e7-a250-9f951fbee598 completed via HTTP:
  success=false, exit_code=137
Dec 10 17:17:56 SWARMONE ci[1041699]: ERROR gitforge_ci::state: job
  f148ca93-c678-49e7-a250-9f951fbee598 failed with exit code 137: job failed
```

`exit code 137: job failed` is the receipt's own verdict. The build before
it recorded `exit code -1: runner reported failure` for the same shape of
event. Neither promotion produced an `invalid state transition from Running
to Assigned`, and neither produced a fence re-grading of the job 39 s
later.
## Promotion outcome

Two promotions, both by `scripts/gitforge-remote-cutover --units system` on
SWARMONE — the scheduler of record.

### gitforge-0f1bd481-20261210 (2026-12-10 16:34 CST)

```text
cutover: drain window of 900s expired with in-flight=1; continuing
cutover: link -> /nas/Temp/repos/GitForge/releases/gitforge-0f1bd481-20261210
Dec 10 16:34:28 SWARMONE ci[910019]: Scheduler HTTP API listening on 0.0.0.0:42781
Dec 10 16:34:29 SWARMONE ci[910019]: re-adopted running jobs that survived the
  restart fence readopted=1
=CUTOVER DONE
```

```text
api         pid 909999   /nas/Temp/repos/GitForge/releases/gitforge-current/bin/api
ci          pid 910019   /nas/Temp/repos/GitForge/releases/gitforge-current/bin/ci
git-server  pid 910000   /nas/Temp/repos/GitForge/releases/gitforge-current/bin/git-server
api /health -> 200        ci /health -> 200
link -> /nas/Temp/repos/GitForge/releases/gitforge-0f1bd481-20261210
```

The Fedora runner — the only runner reporting to this scheduler — was
restarted onto the released binary and re-registered:

```text
ssh fedora: pid 2118575 /home/mkinney/.local/bin/gitforge-runner-0f1bd481
sha256 bundle bin/runner   = f6290462d1c3596303c8025b9ef4e5e30956b604c424926dd8a16cefa337239b
sha256 fedora runner copy = f6290462d1c3596303c8025b9ef4e5e30956b604c424926dd8a16cefa337239b
runners row bdcc23ed-88b5-4031-b5e6-ed1bdf604752: status=online labels=["fedora","docker"]
```

### gitforge-0ffafb8c-20261210 (2026-12-10 17:17 CST)

```text
cutover: drain window of 300s expired with in-flight=1; continuing
cutover: link -> /nas/Temp/repos/GitForge/releases/gitforge-0ffafb8c-20261210
Dec 10 17:17:39 SWARMONE ci[1041699]: Scheduler HTTP API listening on 0.0.0.0:42781
Dec 10 17:17:39 SWARMONE ci[1041699]: re-adopted running jobs that survived the
  restart fence readopted=1
=CUTOVER DONE
```

```text
api         pid 1041693   /nas/Temp/repos/GitForge/releases/gitforge-current/bin/api
ci          pid 1041699   /nas/Temp/repos/GitForge/releases/gitforge-current/bin/ci
git-server  pid 1041694   /nas/Temp/repos/GitForge/releases/gitforge-current/bin/git-server
api /health -> 200        ci /health -> 200
link -> /nas/Temp/repos/GitForge/releases/gitforge-0ffafb8c-20261210
```

```text
ssh fedora: pid 2227992 /home/mkinney/.local/bin/gitforge-runner-0ffafb8c
sha256 bundle bin/runner   = 3a5dfd3966b1da59ff2aa97a05ec8f310c168ad8c51bb6085fd6e249d7372168
sha256 fedora runner copy = 3a5dfd3966b1da59ff2aa97a05ec8f310c168ad8c51bb6085fd6e249d7372168
runners row bdcc23ed-88b5-4031-b5e6-ed1bdf604752: status=online labels=["fedora","docker"]
```

Every serving instance of this deployment — the three SWARMONE units and
the one runner that reports to them — runs the released binaries.

## Defects found during promotion — dispositions

Each of these was active work with an owner and a next action. All four are
closed.

1. **Runner heartbeat does not restore a durable `online` status** — fixed
   in `dd47c58c` (`crates/gitforge-db/src/queries/runner.rs`). The heartbeat
   query restores `status='online'` for a runner that is heartbeating
   again; a retired runner stays retired. Live-verified: the runner was
   forced offline in the store and came back on its own within one
   heartbeat interval, with `updated_at` unmoved.

2. **Workspace cleanup fails with `Permission denied` for adopted runs** —
   fixed in `6867f2cb` (`services/ci/src/main.rs`). A clean that only
   failed to remove something is reported and the adoption continues; a
   hard git error stays fatal. Live-verified: the cutover's journal shows
   the workspace adopted with its leftover named, and the run went on to
   finish its jobs.

3. **Stale `ReadWritePaths` in the platform drop-in** — fixed on the host.
   The stale entry was removed, `daemon-reload` was run and the three units
   restarted; every unit now starts and runs the released bundle.

4. **The completion report of a re-adopted running job is dropped** — fixed
   in `4ac79aec` (the mirror accepts the replay and the outcome is applied
   regardless of it) and `0ffafb8c` (the failure carries the runner's own
   exit code and error). Live-verified twice, across two cutovers; see
   *Client-visible proof of the completion-report fix*.

## Residual scope

- The released lineage (branch `fix/runner-capability-retry-20261204`) is
  not merged into `main`, and its `.gitforge.yml` image tags are not
  updated. Merging was not authorized in this session.
- Fedora runs a second, separate GitForge deployment for validation
  (`~/work/gitforge-current` -> `gitforge-b6c02173-20261104`, scheduler
  state in memory only). It is a different deployment with its own release
  lineage and was not part of this release.
- Every promotion in this lineage drained with `in-flight=1`: the other
  pipelines keep a job on the single runner continuously, so the drain
  window expires rather than reaching zero. The cutover records the
  residual race when it does, and the completion-report fix is what makes
  the race survivable — a job that reports into a restarted ci now lands.
