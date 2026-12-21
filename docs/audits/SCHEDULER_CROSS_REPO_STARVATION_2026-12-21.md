# Cross-repository starvation in the fair queue (2026-12-21)

## Symptom

The `dsc` repository's GitForge pipeline run `728ff00d-cbe7-4ddd-9c50-a934cb9e26f6`
sat non-terminal for more than nine hours. Every node leg had passed
(`lint-node`, `typecheck`, `build`, `test-node`, `docs`); `lint-rust` was
stuck in `queued` with `deferred_reason = resource_class_conflict`, and the
seven legs behind it never started.

The store showed the cause plainly: 47 aged `aegis` rows queued for
`FireCraft`, one queued row for `dsc`, and two for `gitforge`. The
`FireCraft` rows were created the previous day; `dsc`'s row was created that
morning.

## Why waiting was not a plan

Two independent facts made "wait for the backlog" unbounded:

1. The queue's aging override ranked ahead of every other fairness key, so
   the aged `FireCraft` rows always took the head of the queue.
2. Each of those rows held the runner's exclusive `cargo-build` resource
   class while it ran, so `dsc`'s job could not be admitted even when its
   repository was running nothing at all — and `dsc`'s later legs would be
   fresh rather than aged, so they would lose to the same backlog.

## Fix 1 — repository load outranks aging (`ad45cb21`)

`crates/gitforge-scheduler/src/queue.rs`: the fair ordering became
priority, then the repository with fewer *running* jobs, then aging, then
FIFO, then insertion order. The aging guarantee is preserved where it was
aimed — within one repository an aged job still outranks a fresh one
(#338).

Regression tests:

- `test_fair_peek_prefers_the_less_busy_repository_over_an_aged_backlog`
- `test_fair_peek_ages_within_one_repository`

The first test fails against the pre-fix ordering and passes with the fix;
it was run against both to prove it discriminates.

## Fix 2 — round-robin between repositories (`418f4aa9`)

Fix 1 alone was not sufficient. It only separates repositories while their
running loads differ. The runner goes idle between jobs, and at that instant
*both* repositories are running zero jobs, so the ordering fell through to
FIFO — and the repository holding the older backlog took the freed exclusive
resource again, job after job, while the repository that had not been served
at all waited through every gap. The starvation survived the fix.

The scheduler now records when each repository was last handed a job
(`SchedulerState::repo_last_served`) and uses it as the round-robin between
repositories: with equal running load, the repository served least recently
goes first. Within one repository the key is identical for every job, so
aging still decides there.

Regression tests:

- `test_fair_peek_prefers_the_repository_served_least_recently`
- `test_fair_peek_ages_within_one_repository_under_the_service_key`
- `test_fair_peek_rotates_between_repositories`

## Evidence

- `cargo test -p gitforge-scheduler` → **191 passed, 0 failed** (188 before
  the two fixes; 3 new tests with fix 2).
- `cargo clippy -p gitforge-scheduler --all-targets -- -D warnings` → clean.
- `cargo fmt --all -- --check` → clean.
- Release build of `api`, `ci`, `git-server`, `runner` stamped
  `commit=418f4aa97efaf1dc1015007b40a5bc223586430d dirty=false`,
  toolchain `rustc 1.100.0 (0ef1bc386 2026-11-09)`.
- Bundle `releases/gitforge-418f4aa9-20261221` assembled and verified
  (`release verify: valid bundle … source=418f4aa9… binaries=4`).
- Promoted and restarted by the platform's own chain
  (`scripts/gitforge-release-auto --apply`): "cutover complete and healthy:
  gitforge-418f4aa9-20261221 is live".
- Client-visible effect: `dsc`'s `lint-rust` was admitted at
  `2026-12-21T11:22:52Z` — the first free slot after the new scheduler went
  live — and the run proceeded past the point where it had been stuck for
  nine hours.

## Release-gate deviation (recorded, not hidden)

Both cuts were assembled with `GITFORGE_RELEASE_SKIP_GATE=1`, which the
platform's own `scripts/gitforge-release-gate` prints as:

> release gate: SKIPPED via GITFORGE_RELEASE_SKIP_GATE=1; this cut is NOT
> gated on a green run

The reason is self-referential: the cut could not be gated on a green
platform run for the fixed commit because the defect being fixed is what
starves the lane the run would execute in. The gate exists to keep an
ungated cut from being mistaken for a gated one — this receipt records the
deviation explicitly so the audit trail is honest. The compensating evidence
is the crate-level test suite, clippy, fmt, and the client-visible effect
above.

## Residual scope

- The `gitforge` repository's own two queued `clippy` jobs were waiting in
  the same lane; they are served by the same round-robin now.
- `gitforge-server`'s `tempfile` dependency is reported as unused by
  `cargo build --release` (manifest warning, pre-existing and unrelated to
  this fix). It is not a clippy failure and was not touched here.
- The exclusive `cargo-build` class still serializes Rust work per runner by
  design. Cross-repository fairness now decides *who* gets the class; it
  does not make the class concurrent.
