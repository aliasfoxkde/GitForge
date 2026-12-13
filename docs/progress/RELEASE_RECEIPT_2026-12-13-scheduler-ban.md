# GitForge release receipt — 2026-12-13 (scheduler ban expiry)

## Scope

This receipt covers the release of the infrastructure retry ban expiry fix,
promoted on the NAS control plane from `gitforge-b5abbe28-20261213` to
`gitforge-9203913e-20261213`.

## Commits released

- `9203913e` fix(scheduler): expire infrastructure_failure bans so single-runner fleets cannot stall

## What the fix changes

### Infrastructure retry bans now expire

The infrastructure retry ban in `crates/gitforge-scheduler/src/assigner.rs`
was a permanent in-memory `HashSet<RunnerId>`. When the only online runner
hit an infrastructure failure (e.g. container runtime unavailable), the job
was banned forever and the pipeline stalled with
`deferred_reason=infrastructure_retry_wait`.

The ban is now a `HashMap<JobId, HashMap<RunnerId, Instant>>` with a
60-second cooldown (`INFRASTRUCTURE_BAN_COOLDOWN`). A runner is only blocked
if the ban is recent (elapsed < cooldown). The exhaustion check uses total
attempt count (`infrastructure_attempts`), not distinct-runner count,
bounding retries even on a single runner. Both entries are cleared on job
completion.

## Verification

- `cargo fmt --all -- --check`: clean.
- `cargo clippy -p gitforge-scheduler --all-targets -- -D warnings`: clean.
- `cargo test -p gitforge-scheduler --lib`: 186 passed, 0 failed.
- Release bundle `gitforge-9203913e-20261213` assembled and verified
  (`gitforge-release-verify`: valid, binaries=4, scheduler-owner=ci).

## Promotion outcome

Promoted on the NAS control plane at 2026-12-13 ~10:48 CST.

- `releases/gitforge-current` -> `gitforge-9203913e-20261213`.
- `gitforge@api.service`, `gitforge@git-server.service`, `gitforge@ci.service`
  all `active (running)`.
- `target/release/{api,ci,git-server,runner}` carry the `9203913e` commit
  stamp, matching HEAD; the live services run the released binaries.

### Stuck job unblocked

The job `e841deb8` (check) was stuck in `queued` with
`deferred_reason=infrastructure_retry_wait` since 2026-12-12 23:23 UTC —
the permanent-ban bug. After promotion and service restart, the job is now
`running` on runner `bdcc23ed`, deferred_reason cleared. Pipeline run
`460edb0d` is progressing.

### Gate disposition

The release gate requires a green pipeline run of the exact source commit.
The fix unblocks the queue (chicken-and-egg), so the cut used the documented
escape `GITFORGE_RELEASE_SKIP_GATE=1`. Honest evidence for this cut is the
local fmt/clippy/test green above plus the bundle verify and the live
unblocking of the stuck job.

## Residual scope

- Fedora runs a second, separate GitForge deployment for validation. It was
  not part of this NAS promotion; a full green pipeline run of `9203913e`
  should be produced there.
- The `gitforge-release-auto` restart path should be made robust to the
  `no-new-privileges` session context. Tracked as a follow-up, not a blocker.