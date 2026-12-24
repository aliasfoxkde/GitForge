# Mirror reconciliation receipt — 2026-12-23

**What:** the GitHub mirror's `main` and the GitForge platform's `main` were
reconciled. The platform's `main` was fast-forwarded to the release line
`80713898` (the CodeQL language fix and the trigger-ref fixes), and the
mirror's `main` was merged with the platform's line in a merge commit
`3771ad1a`, followed by the bridge fix `eef96c91`.

## Why the two lines had diverged

| Line | Tip before | Unique to it |
|---|---|---|
| Platform `main` (GitForge, SWARMONE `192.168.1.201`) | `b5abbe28` | The release line's 7 commits: the CodeQL language fix, the trigger-ref fixes, the bridge redesign |
| Mirror `main` (GitHub `aliasfoxkde/GitForge`) | `4c6f1c54` | Four commits the platform never received: the audit remediation (#379), the infrastructure-failure ban expiry (#389), the Phase 1-2 optimizations (#400), the CodeQL budget (#403) and the lane re-resolution (#404) |

The content difference was small (21 files): the mirror holds the newer
feature work (read/write pools, `ref_versions`, the CAS crate, the
infrastructure ban cooldown) and the platform holds the newer bridge.

## How the conflicts were resolved

- **Rust sources → the mirror side.** The mirror's feature work is the
  newer one; taking it keeps the read/write pools, `ref_versions`, the CAS
  crate and the ban cooldown.
- **`.github/workflows/gitforge-ci.yml` → the platform side**, because the
  platform carries the bridge this reconciliation is for: the publish job
  that pushes the head commit to the platform under a `mirror/...` ref, the
  per-run API token, and a trigger that names a ref the platform actually
  has.
- **`.github/workflows/codeql.yml` → the mirror side**, which already has
  the rust-only language matrix and the 75-minute job budget.

## Defects found and fixed while reconciling

1. **The publish job pushed an incomplete history.** It fetched the head
   commit with `--depth=1` and the job has no checkout step, so the head
   commit's parents were missing locally. The platform refused the push as
   a non-fast-forward even though the published commit was a descendant of
   the tip it already held — the mirror's and the platform's `main` are
   different lineages, so the ancestry of a merge commit is exactly what
   the platform lacks. The job now creates the repository if it is absent,
   deepens a shallow clone, and fetches the head branch's full history.
2. **A published head that is not a descendant of the previous one could
   never be replaced.** The push now carries `--force-with-lease` pinned to
   the tip the job just read. The `mirror/...` namespace belongs to this
   job and to nothing else, so replacing its tip cannot clobber an
   authoritative branch.
3. **The poll job could hang for the whole deadline on a 404.** The lane
   fix (#404) re-resolves a run whose id the by-id endpoint does not know,
   by commit and by the runs listing. It is carried onto the platform's
   poll job, which resolves runs by commit.

## Verification

- `actionlint` clean on the merged workflow; the file parses as YAML.
- `cargo metadata --locked --no-deps` succeeds on the merged tree: the
  lockfile satisfies the merged manifests.
- The merge commit's tree differs from the mirror's `main` by exactly three
  files: the two workflows and one `Cargo.lock` line.
- The platform's `main` and the mirror's workflow file are byte-identical
  after the fix.

**Not verified here:** the platform's own pipeline for the merged commit.
The bridge publishes the head commit and the platform's push trigger
creates the run; the run's outcome is read from the platform's own store,
not from this document.
