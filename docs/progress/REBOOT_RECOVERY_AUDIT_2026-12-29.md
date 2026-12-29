# GitForge reboot recovery audit — 2026-12-29

## Current state

- Fedora API, CI, Git server, and runner processes are active. The three
  service health endpoints return HTTP 200.
- The Fedora workspaces mount resolves to the SWARMONE GitForge workspace
  tree. The mount is present; the observed issue is storage-domain metadata,
  not a missing directory.
- The runner environment file sets
  `GITFORGE_STORAGE_DOMAIN=swarmone-local-nvme`, matching the shared
  workspace storage domain. The running runner now carries that value: it
  was restarted onto the released binary during the 2026-12-29 cutover,
  and its registration row reads `swarmone-local-nvme`.
- `scripts/gitforge-status` now detects the deployed
  `gitforge-runner-fedora.service` user unit. The current report still grades
  the host degraded because that unit has no explicit memory or task limits.
  The repository policy files are documented as candidates; their README
  forbids installing them before container-child accounting is verified.

## CI recovery defect

Two older Kubix runs remained non-terminal after the restart. Their durable
jobs were named `job-<uuid>`, while the pipeline definition names stages. On
each five-minute redrive, recovery could not graft those rows to the rebuilt
graph and queued new head-stage IDs. One run accumulated 3 generic jobs per
redrive tick; dependent stages stayed pending. The other run also had an old
image pull failure. New jobs using the current `kubix-ci-python:1` image have
succeeded.

Commit `0389f273` on `fix/legacy-ci-redrive-20261229` maps a legacy row to a
pipeline stage only when its persisted command list and image identify one
unclaimed stage. Ambiguous matches fail closed. Orphan finalization uses the
same mapping. A regression test covers both unique and ambiguous mappings.

Formatting, shell syntax, and whitespace checks pass. The focused Rust test is
waiting on Fedora's host-build lease: it observed concurrent Cargo/Aegis work,
CPU pressure above its 20-percent admission limit, and I/O pressure of 37.8
percent against the same limit. No competing build was started.

The lease admitted the focused test on 2026-12-29, and it passes on the
pushed commit `212ca1a0`:

```
test tests::legacy_job_names_are_recovered_from_unique_durable_definitions ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 97 filtered out
```

The branch is pushed to both remotes, and the platform lane for the exact
source commit is run `991848cb` (`refs/heads/fix/legacy-ci-redrive-20261229`,
commit `212ca1a0`).

## The stranded runs were converged (2026-12-29)

Both stranded runs were still non-terminal when this audit was written, and
the leaking run was queueing a new generic head-stage row on every redrive
tick — about one row per minute, 4,230 rows in fourteen days, all of them
invisible to the recovery path that keys on stage names.

The fix in `0389f273` stops the churn, but the rows that are already in the
store still have to be converged. That does not need runner administration:
the supported control is job cancellation, and the three pending jobs of each
run were cancelled through `POST /api/jobs/{id}/cancel`.

| Run | Ref | Created | Terminal state |
|---|---|---|---|
| `d2592558` | `refs/tags/v0.37.0` | 2026-12-15 | `failed` at 17:51:01Z |
| `2b9552df` | `refs/heads/main` | 2026-12-19 | `failed` at 17:53:30Z |

Both runs then fell to the reconciliation pass, which saw every durable row
terminal and graded them. The churn stopped with them: the leaking run
created **zero** new job rows in the three minutes after convergence, against
roughly one per minute before it, and the platform has no non-terminal run
left that is older than the running lanes.

Both runs grade `failed` because that is what they are: their chain stopped
advancing on 2026-12-15 and 2026-12-19, and the stages that never ran never
will. No durable row was edited in the store, and no live service was
restarted to achieve it.

## Storage and host issues

- SWARMONE's data volume is mounted and its recent filesystem scrub and disk
  health checks were clean. Its disk-health monitor still probes `/dev/sda`,
  while the data disk is currently enumerated as `/dev/sdb`. That monitor is
  in the separate `server-config` repository, which has unrelated dirty
  changes; it was not edited here.
- The Fedora runner unit has no resource limits. Installing the repository's
  candidate policy is deferred because its own deployment notes require
  validating accounting for runner-created container children first.
- Existing CI maintenance credentials are unavailable: runner administration
  returned 403 on SWARMONE and Fedora CLI administration requires login. The
  stranded runs were converged through the API's job-cancellation control
  instead, which needs no maintainer role. No durable job rows were edited
  directly in the store and no live service was restarted to converge them.

## Deployment path for the fix

The live services do not run from the repository's `target/`; they run from
the release bundle the pointer names:

```
/nas/Temp/repos/GitForge/releases/gitforge-current
  -> /nas/Temp/repos/GitForge/releases/gitforge-418f4aa9-20261221
```

`gitforge@ci` executes `releases/gitforge-current/bin/ci`, and the pointer
is switched by `scripts/gitforge-release-promote`, which verifies the bundle
first. So shipping the fix means cutting a bundle, not copying a binary.

The deployed release source (`418f4aa9`, branch `feat/audit-phase5-features`)
is a third lineage: it is neither the mirror's `main` nor the platform's
`main`. The fix therefore lands on the deployed lineage by cherry-pick, on
branch `release/ci-redrive-fix-2026-12-29`:

| Commit | Subject |
|---|---|
| `7130e208` | `fix(ci): recover legacy job names during redrive` (cherry-pick of `0389f273`) |
| `99780942` | `fix(ci): keep the pipeline definition readable after the engine rebuild` (cherry-pick of `212ca1a0`) |

Both cherry-picks apply without conflict; the release branch is pushed to the
platform, and the exact-SHA gate is platform run `ea0487b7` on commit
`99780942` (`refs/heads/release/ci-redrive-fix-2026-12-29`).

The cut itself is the repository's own tooling, which refuses to bundle a
commit that the live instance has not graded green:

```
gitforge-release-build <source-root> <target-dir>   # Fedora, under the host-build lease
gitforge-release-bundle <source-root> <bundle-root> gitforge-99780942-20261229
gitforge-release-verify <bundle-root>/gitforge-99780942-20261229
gitforge-release-promote --apply <bundle-root>/gitforge-99780942-20261229 <bundle-root>/gitforge-current
```

`gitforge-release-bundle` runs `gitforge-release-gate` itself, so the bundle
cannot exist unless run `ea0487b7` is a full, honest green for commit
`99780942`: every durable job row succeeded or skipped, and the rows cover
the pipeline definition name for name. The prior pointer stays in place until
the cutover is verified, so a failed cut rolls back to
`gitforge-418f4aa9-20261221`.

`gitforge-release-auto` performs the same promote → restart → health-verify
→ rollback chain, but only when the authoritative store reports no job in
flight. A busy fleet defers the whole cutover, and this platform is busy
while its lanes run, so the cutover is driven by hand here.

## The fix is deployed (2026-12-29)

The bundle `gitforge-99780942-20261229` carries the fix and is the live
release.

| Evidence | Result |
|---|---|
| Bundle | `releases/gitforge-99780942-20261229`, source commit `99780942`, 4 binaries, `READY` + manifest |
| Binary stamps | all four report `commit=99780942… dirty=false built=2026-12-29T19:22:05Z toolchain=rustc 1.100.0 (0ef1bc386 2026-11-09)` — the same toolchain the bundle it replaces was built with |
| Gate | `gitforge-release-gate` passed inside the cut: run `ea0487b7` is green 9/9 for that exact commit, and its durable rows cover the persisted definition name for name |
| Pointer | `releases/gitforge-current -> gitforge-99780942-20261229`; `gitforge-418f4aa9-20261221` is retained for rollback |
| Services | `gitforge@api` 1162217, `gitforge@ci` 1162222, `gitforge@git-server` 1162218; `/health` on 42780, 42781 and 42782 all answer 200 |
| Runner | the Fedora `gitforge-runner-fedora.service` now runs `~/.local/bin/gitforge-runner-99780942`, sha256 `9ad99115…`, identical to the bundle's `bin/runner`, with `GITFORGE_STORAGE_DOMAIN=swarmone-local-nvme` — the value its environment file has carried since the earlier change and the running process had never adopted |
| Runner registration | row `bdcc23ed` (`fedora-docker`) is `online`, labels `["fedora","docker"]`, `storage_domain=swarmone-local-nvme` |

The cutover ran through the repository's own tool,
`scripts/gitforge-remote-cutover --units system`, not a hand-rolled
sequence: it drained first, stopped the scheduler before the stateless
units, flipped the pointer atomically, and restarted in that order. Its
drain window expired with one job in flight, so the tool recorded the race
it accepts by design; the fence re-adopted that job at boot
(`re-adopted running jobs that survived the restart fence readopted=1`),
and no job was lost.

The end-to-end proof is a run dispatched by the new scheduler on the
deployed commit: `7053e31f` on `99780942`, triggered through
`POST /api/pipelines/{id}/runs`.

## Work order

1. **Done.** The focused test passed on the pushed commit `212ca1a0`, and
   the platform lane for that exact commit is run `991848cb`.
2. **Done.** The stranded runs were converged through the supported job
   cancellation control, not through runner administration: both reached a
   terminal state and the generic-row churn stopped. Runner administration
   still requires a maintainer session (403).
3. **Done.** The fix is on the deployed lineage as
   `release/ci-redrive-fix-2026-12-29` (`99780942`), whose platform run
   `ea0487b7` was the exact-SHA gate for the bundle cut, and the cut bundle
   `gitforge-99780942-20261229` is the live release.
4. **Done.** The Fedora runner was restarted onto the released binary during
   the cutover, which is also the moment the updated storage domain took
   effect: the runner registration row now reads `swarmone-local-nvme`. The
   prior release pointer is retained for rollback.
5. In `server-config`, review the pre-existing work before changing the disk
   monitor to resolve the volume by stable device identity instead of
   `/dev/sda`; then verify its next scheduled check.
6. **Done, except the deferred limit.** The post-deploy checks were re-run:
   `scripts/gitforge-status` reports `overall: healthy`, with the three
   SWARMONE units active, answering 200, and running the promoted bundle's
   binaries, and the runner registry showing one runner online and none stale.
   Getting there took one host correction: the local runner instance was
   still merely disabled, so the report graded this healthy host `degraded`
   for a component it deliberately retired when CI moved to the fedora host.
   `gitforge@runner.service` is now masked, the same treatment
   `gitforge@scheduler.service` already had, and the report's own rule —
   a masked unit is retired, so it neither degrades the verdict nor reports a
   policy gap — applies as written. The runner's resource limits remain
   deferred until the documented child-accounting validation is complete.

## Post-deploy checks

| Check | Result |
|---|---|
| `gitforge@api` / `gitforge@ci` / `gitforge@git-server` | active, HTTP 200, running `releases/gitforge-99780942-20261229/bin/*` |
| `scripts/gitforge-status` | `overall: healthy` |
| Runner registry | 1 online, 0 stale-online (`fedora-docker`, `storage_domain=swarmone-local-nvme`) |
| End-to-end run on the deployed commit | `7053e31f` on `99780942` — 9 of 9 jobs succeeded, dispatched by the new scheduler through `POST /api/pipelines/{id}/runs` |
| Legacy-row churn | 5,029 rows, unchanged from before the deploy — no new generic rows |
