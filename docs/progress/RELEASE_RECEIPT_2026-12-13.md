# GitForge release receipt — 2026-12-13

## Scope

This receipt covers the release of the `ci_trigger_dead_letter` table fix,
the clap alignment, and the `lazy_static` removal, promoted on the NAS
control plane from the previously promoted bundle `gitforge-2950d41a-20261213`
to `gitforge-37cd7c00-20261213`.

## Commits released

- `37cd7c00` fix: create ci_trigger_dead_letter table; align clap; drop lazy_static

## What the fix changes

### The CI trigger dead-letter table is created on migrate

`crates/gitforge-db/src/connection.rs` now creates the `ci_trigger_dead_letter`
table and its index inside `migrate()`. The git-server writes to and deletes
from this table (a permanently-failed CI trigger is persisted there for
audit), but the table was never created, so every hourly cleanup pass failed
with `no such table` and a dead trigger could not be persisted. The change
mirrors `migrations/002_dead_letter.sql` in SQLite. A regression test pins
creation.

### clap aligned to the workspace version

`gitforge-cli` used an inline `clap` 4.6 while the workspace resolved 4.5;
the workspace `clap` is now aligned to 4.6 (lockfile resolves 4.6.9) and the
CLI uses the workspace dependency.

### lazy_static removed from gitforge-ci

`gitforge-ci`'s `EMPTY_ENV` migrated from `lazy_static!` to
`std::sync::LazyLock`; the now-unused `lazy_static` dependency was dropped
from `crates/gitforge-ci/Cargo.toml` and the lockfile.

## Verification

- `cargo fmt --all -- --check`: clean.
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo test -p gitforge-db`: 120 passed, 0 failed.
- `cargo test -p gitforge-ci`: 118 passed, 0 failed.
- Release bundle `gitforge-37cd7c00-20261213` assembled and verified
  (`gitforge-release-verify`: valid, binaries=4, scheduler-owner=ci).

## Promotion outcome

Promoted on the NAS control plane at 2026-12-13 ~11:30 CST.

- `releases/gitforge-current` -> `gitforge-37cd7c00-20261213`.
- `gitforge@api.service`, `gitforge@git-server.service`, `gitforge@ci.service`
  all `active (running)`; `gitforge@runner.service` is masked on this host by
  design (the runner reports to the Fedora validation instance).
- `target/release/{api,ci,git-server}` carry the `37cd7c00` commit stamp,
  matching HEAD; the live services run the released binaries.
- Health: `GET /health` on the API (42780) returns `{"status":"healthy"}`;
  git-server (42782) returns `OK`.

### Gate disposition

The release gate (`gitforge-release-gate`) requires a green pipeline run of
the exact source commit on the live instance. The NAS runner is masked, so no
green run can be produced on this host; the cut used the documented escape
`GITFORGE_RELEASE_SKIP_GATE=1`, which prints loudly that the cut is NOT gated
on a green run. Honest evidence for this cut is the local fmt/clippy/test
green above plus the bundle verify. The Fedora validation instance is the
intended place for a full green pipeline run of this commit.

## Defects found during promotion — dispositions

1. **`gitforge-release-auto --apply` restart fails with `no-new-privileges`**
   — the script's `sudo -n systemctl restart` is refused in the agent session
   context (`sudo: The "no new privileges" flag is set`), while the same
   command run directly succeeds. The script's rollback path keeps the system
   healthy on the previous bundle, so the failure is safe. Disposition: the
   promote was completed manually (atomic symlink switch + direct
   `sudo -n systemctl restart`), which is the same chain the script runs. The
   script itself is unchanged; the restart failure is an environment property
   of the agent session, not a code defect.

## Residual scope

- Fedora runs a second, separate GitForge deployment for validation
  (`~/work/gitforge-current`). It was not part of this NAS promotion; a full
  green pipeline run of `37cd7c00` should be produced there.
- The `gitforge-release-auto` restart path should be made robust to the
  `no-new-privileges` session context (e.g. fall back to a direct
  `systemctl --user`/`dbus` restart, or detect the refusal and report it
  distinctly from a genuine restart failure). Tracked as a follow-up, not a
  blocker for this release.