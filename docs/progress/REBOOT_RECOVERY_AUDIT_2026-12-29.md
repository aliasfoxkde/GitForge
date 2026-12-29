# GitForge reboot recovery audit — 2026-12-29

## Current state

- Fedora API, CI, Git server, and runner processes are active. The three
  service health endpoints return HTTP 200.
- The Fedora workspaces mount resolves to the SWARMONE GitForge workspace
  tree. The mount is present; the observed issue is storage-domain metadata,
  not a missing directory.
- The runner environment file now sets
  `GITFORGE_STORAGE_DOMAIN=swarmone-local-nvme`, matching the shared
  workspace storage domain. The running process still has its old environment;
  apply the change only at the next safe, drained runner start.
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
percent against the same limit. No competing build was started. The commit has
not been pushed or deployed.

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
  returned 403 on SWARMONE and Fedora CLI administration requires login. No
  durable job rows were edited directly and no live service was restarted.

## Work order

1. Let Fedora's host-build lease admit the focused test, then run the CI lane
   for the exact source commit and the security checks on the authoritative
   platform branch.
2. Obtain a maintainer session and use the supported runner/CI controls to
   drain the runner and converge the stranded historical runs. Verify the
   generic-row count stops growing and every run reaches a terminal state.
3. Reconcile this mirror-based branch with the deployed GitForge release line.
   The feature branch is rebased on the current `origin/main`, but the
   deployed release source is on a divergent history. Do not promote this
   commit until the exact-SHA gate and release checks pass.
4. During the drained release restart, apply the updated Fedora runner storage
   domain and verify it in the runner registration. Keep the prior release
   pointer for rollback.
5. In `server-config`, review the pre-existing work before changing the disk
   monitor to resolve the volume by stable device identity instead of
   `/dev/sda`; then verify its next scheduled check.
6. Re-run health, systemd, runner-registration, storage-mount, and CI
   completion checks. Install runner resource limits only after the documented
   child-accounting validation is complete.
