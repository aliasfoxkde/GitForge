# GitForge Runbook

**Last Updated**: 2026-08-29

## Overview

GitForge is a self-hosted Git platform with event-driven CI/CD capabilities. This runbook covers running and managing GitForge services.

## Architecture

```
┌─────────────────────────────────────────────────────────┐
│                    GitForge Services                      │
├─────────────┬─────────────┬─────────────┬───────────────┤
│  git-server │     ci     │   runner    │      api      │
│ (42022/42782)│ (42781)   │  (Dynamic)  │  (Port 42780) │
└─────────────┴─────────────┴─────────────┴───────────────┘
```

## Prerequisites

- Rust 1.80+ toolchain
- Docker (for runner sandbox execution)
- 4GB RAM minimum
- 20GB disk space

## Building

```bash
# Build all services
cargo build --workspace

# Build release binaries
cargo build --release --workspace
```

## Running Services

The NAS installation runs the GitForge control plane. The installer leaves
`gitforge@runner.service` disabled and masked by default; CI execution belongs
on the remote runner fleet. Only set `GITFORGE_ENABLE_LOCAL_RUNNER=1` for an
intentional local-executor deployment after checking host capacity and the
storage-admission policy. This opt-in must not be used to bypass a runner
pause/drain or an active-job lease.

### 1. API Gateway

The API gateway exposes the REST API for frontend integration.

```bash
# Development
cargo run -p api

# Production (configure through environment; the binary does not parse CLI
# host/port flags)
JWT_SECRET=your-secret PORT=42780 ./target/release/api
```

**Environment Variables:**
- `JWT_SECRET` - Secret for JWT token signing (required)
- `PORT` - API listen port (default: `42780`)
- `DATABASE_URL` - SQLite database URL (e.g. `sqlite:/data/gitforge.db?mode=rwc`)
- `GITFORGE_CI_TRIGGER_URL` - CI trigger endpoint used by Git-server after a successful push. Must equal the pinned loopback endpoint `http://127.0.0.1:42781/pipelines/trigger` (validated at startup; non-loopback origins are refused by design). If unset/empty, the trigger client is disabled.
- `GITFORGE_CI_TRIGGER_TOKEN` - bearer token matching CI's `GITFORGE_TRIGGER_TOKEN`

**Endpoints:**
- `GET /health` - Health check (public)
- `GET /metrics` - Prometheus metrics (public)
- `GET /swagger-ui` - API documentation (public)
- `POST /api/repos` - Create repository (auth required)
- `GET /api/repos` - List repositories (auth required)
- `GET /api/pipelines` - List pipelines (auth required)
- `GET /api/pipeline-runs` - List pipeline runs (auth required)
- `GET /api/jobs/:id` - Get job status (auth required)
- `GET /api/runners` - List runners (auth required)
- `POST /api/runners/{id}/pause` and `/resume` - Durable runner admission control (admin/maintainer)

### 2. Git Server

The Git server handles Git protocol over SSH and HTTP.

```bash
# Development
cargo run -p git-server

# Production
./target/release/git-server
```

**Ports:**
- SSH: 42022
- HTTP: 42782

**Git over SSH:** the server runs an in-process SSH transport (russh) that
requires public-key authentication against a per-user key registry. On
first boot it generates an ed25519 host key at `GITFORGE_SSH_HOST_KEY`
(default `$HOME/.ssh/gitforge_host_ed25519`) and publishes the public half
as `<path>.pub` for `known_hosts` pinning. In compose the key lives on the
`ssh-data` volume, so it survives restarts.

A client key must be registered to an account before it can connect
(`POST /api/ssh-keys` with `name` and the OpenSSH `public_key` line; the
transport matches the presented key's `SHA256:` fingerprint against the
registry and rejects everything else). List your keys with
`GET /api/ssh-keys` and remove one with `DELETE /api/ssh-keys/{id}`.

```bash
# Register a key, then clone over SSH after pinning the host key
curl -X POST http://localhost:42780/api/ssh-keys \
  -H "Authorization: Bearer $JWT" -H 'Content-Type: application/json' \
  -d '{"name":"laptop","public_key":"ssh-ed25519 AAAA... you@host"}'
git clone "ssh://gitforge@localhost:42022/<owner>/<repo>.git"
```

### 3. CI Orchestrator (includes Scheduler)

The CI orchestrator manages pipeline execution and job scheduling. The scheduler HTTP API runs within this service on port 42781.

```bash
# Development
cargo run -p ci

# Production
./target/release/ci
```

**Responsibilities:**
- Subscribes to push events from event bus
- Triggers pipeline execution
- Hosts scheduler HTTP API on port 42781
- Assigns jobs to runners

Each workspace-prep git command (adopt checkout, clean, clone, checkout)
runs under a wall-clock budget; a hung child is killed and the run is
graded `failed` with the cause recorded on the run row (visible as
`error` in the run's API/CLI output).

| Variable | Required | Default | Description |
|----------|----------|---------|-------------|
| `GITFORGE_WORKSPACE_PREP_TIMEOUT_SECS` | No | `300` | Per-command budget for workspace prep. Raise it on hosts that legitimately clone multi-gigabyte repositories; `0`/invalid values fall back to the default. |
| `GITFORGE_IO_FULL_AVG10_LIMIT_PCT` | No | `25` | Scheduler and runner defer storage-heavy work when local `/proc/pressure/io` full `avg10` exceeds this percentage. Missing/malformed PSI fails closed. |
| `GITFORGE_CPU_SOME_AVG10_LIMIT_PCT` | No | `80` | Runner defers storage-heavy work when local `/proc/pressure/cpu` some `avg10` exceeds this percentage. Missing/malformed PSI fails closed. |
| `GITFORGE_STORAGE_DOMAIN` | No | Hostname | Stable identity for the backing storage used by this runner. Set the same value on runners that share a storage device or network filesystem; separate hosts with independent storage should use distinct values. |

Storage-sensitive runner assignments acquire the host lease at
`/run/lock/codex-host-storage.lock` before the runner claims them, then check
local I/O/CPU PSI and active build processes. Missing PSI or an unreadable
process probe defers the assignment. The backend-fixed manager uses the same
host-local `flock` file while its heavy/normal child is alive. Provision it as
`root:www-data` mode `0660` with the canonical backend-fixed
`systemd/tmpfiles.d/codex-host-storage.conf`; the GitForge runner unit needs
the `www-data` supplementary group and write access to that file. If pressure
is high or the lease is busy, the runner returns the assignment to the queue
poll. If the file is unavailable, it refuses to start the job.

Failed runs carry their cause in the `error` field of
`GET /api/v1/ci/pipeline-runs/{id}`, and a run that ends `failed` or
`cancelled` sweeps its never-dispatched (`pending`/`queued`) job rows to
`cancelled`, so no zombie rows outlive a terminal run.

### 4. Runner Agent

#### Pausing a runner

Use `gitforge runner --pause <runner-id>` to stop new assignments. The API
requeues jobs that have not started and prevents durable assignment/start
transitions while paused. Jobs already running are left in place. Check the
reported `running_jobs` count and wait for the runner's own job/container
inventory to reach zero before maintenance; the pause response alone is not
proof that containers drained. Use `gitforge runner --resume <runner-id>` to
restore scheduling after maintenance.

**Pause enforcement limitation:** Pause is enforced scheduler-side only.
The runner binary has no pause awareness — it continues fetching and
executing jobs if the scheduler is unreachable. The `~/.config/gitforge/runner.paused`
file mentioned in some docs is a host-side convention, not read by the runner.
For maintenance that requires guaranteed job cessation, stop the runner
service directly (`systemctl stop gitforge@runner`).

The runner agent executes jobs in Docker containers.

```bash
# Development — GITFORGE_SCHEDULER_URL is required
GITFORGE_SCHEDULER_URL=http://localhost:42781 cargo run -p runner

# Production
GITFORGE_SCHEDULER_URL=http://ci:42781 \
GITFORGE_RUNNER_NAME=prod-runner-01 \
GITFORGE_RUNNER_CAPACITY=4 \
GITFORGE_SCHEDULER_TOKEN=<token> \
./target/release/runner
```

**Environment Variables:**

| Variable | Required | Default | Description |
|----------|----------|---------|-------------|
| `GITFORGE_SCHEDULER_URL` | **Yes** | — | Scheduler HTTP endpoint (e.g. `http://localhost:42781`). Startup fails without this. |
| `GITFORGE_RUNNER_NAME` | Recommended | `runner` | Stable unique identity; restarts refresh this row instead of creating another one |
| `GITFORGE_RUNNER_CAPACITY` | No | `2` | Maximum concurrent jobs |
| `GITFORGE_SANDBOX_CPU_CORES` | No | `1` | Per-job CPU core ceiling; capped to the host's available parallelism. Capacity times this value is the runner's maximum aggregate sandbox CPU allocation. |
| `GITFORGE_SANDBOX_MEMORY_MB` | No | `4096` | Per-job memory ceiling. Keep this multiplied by runner capacity within the host's memory budget, leaving room for GitForge and the OS. |
| `GITFORGE_HEARTBEAT_INTERVAL` | No | `30` | Heartbeat interval in seconds |
| `GITFORGE_JOB_HEARTBEAT_INTERVAL` | No | `15` | Per-job lease-heartbeat interval in seconds (#243): sent while a job runs to renew its fence grace |
| `GITFORGE_FETCH_INTERVAL` | No | `5` | Job-poll interval in seconds |
| `GITFORGE_SCHEDULER_TOKEN` | No | _(none)_ | Bearer token for scheduler API authentication |
| `GITFORGE_RUNNER_REGISTRATION_TOKEN` | No | _(none)_ | Bearer token presented to the scheduler's runner-registration surface (`POST /runners` on the CI/scheduler port, and `POST /api/runners` on the gateway). Falls back to `GITFORGE_SCHEDULER_TOKEN` when unset. Registration is fail-closed: with no token configured on the scheduler, every registration is refused (503) |
| `GITFORGE_REGISTER_ATTEMPTS` | No | `6` | Registration attempts before giving up when the scheduler is unreachable |
| `GITFORGE_REGISTER_BACKOFF_SECS` | No | `1` | Initial registration retry delay; doubles per attempt up to 30s |
| `GITFORGE_CACHE_ROOT` | No | `~/.cache/gitforge` | Host root for job cache mounts (compiled cargo artifacts). Used when a job declares a `cache:` block: the runner bind-mounts `<root>/cargo/<image>` at the job's `mount_path` inside the container. Falls back to `/var/cache/gitforge` when `$HOME` is unset. A mount that cannot be prepared fails the job: the runner reports it as an infrastructure failure, so the reason reaches the job's own result instead of a log line. |

> **Startup behavior**: If `GITFORGE_SCHEDULER_URL` is missing or empty, the runner exits immediately
> with a clear error message. Invalid values for numeric variables (non-integer) also cause a fast
> failure. Safe defaults apply to all optional variables when they are unset. When the scheduler is
> merely unreachable or answering 503, registration retries up to `GITFORGE_REGISTER_ATTEMPTS`
> times with exponential backoff before the fail-closed exit; credential rejections (401/403) are
> never retried.

Runner names are durable identities. Set a distinct name for every concurrently
running runner (for example, `remote-podman-runner-01`); leaving the default
`runner` name on multiple instances makes them contend for one registry row.
Historical stale rows are retained for audit and can be retired through the
authenticated runner-retirement operation after confirming that they own no
active jobs.

## Release Cycling

Releases are bundle-cut, not tag-cut: a release is a directory under
`releases/` plus the `releases/gitforge-current` symlink the systemd drop-in
pins. The full cycle is mechanical:

```bash
# 1. Gate: refuse to cut unless the live instance graded the exact
#    source commit with a full, honest pipeline run (job rows must cover
#    the persisted definition, name for name).
scripts/gitforge-release-gate <40-hex-source-commit>

# 2. Build the release binaries from the checkout and install them into the
#    source root. Every binary is stamped with the commit it was built from;
#    one that does not report that commit is never installed.
scripts/gitforge-release-build /nas/Temp/repos/GitForge

# 3. Bundle: preflight + provenance check + MANIFEST.sha256 + READY.
GITFORGE_SOURCE_COMMIT=<sha> \
  scripts/gitforge-release-bundle /nas/Temp/repos/GitForge \
  /nas/Temp/repos/GitForge/releases gitforge-<shortsha>-<YYYYMMDD>

# 4. Promote + restart, drain-gated and rollback-ready:
./scripts/gitforge-release-auto            # dry-run: prints the plan
./scripts/gitforge-release-auto --apply    # or AUTO_UPDATE=1
```

`gitforge-release-auto` refuses to run twice concurrently (flock on
`releases/.auto-update.lock`), defers while the authoritative store reports a
job in flight, flips `gitforge-current` atomically, restarts the `gitforge@*`
units, and leaves the previous bundle in place for instant rollback
(re-point the symlink and restart). Verify after cutover: `systemctl` unit
states, `/health` on :42780/:42781/:42782, and `scripts/gitforge-status` with
`GITFORGE_RELEASE_ROOT=/nas/Temp/repos/GitForge/releases/gitforge-current`
(the default path reports false drift on this instance).

The busy signal is read from the authoritative store by
`scripts/gitforge-release-busy` — never from the runner's container names. A
job counts as in flight when its row is `assigned` or `running` AND its proof
of life is still inside the fence grace window
(`GITFORGE_JOB_FENCE_GRACE_SECS`, default 300s — the scheduler's own
default, read from the same knob). Queued and pending rows are queued work
and do not block. Two properties follow from that definition:

  - the gate cannot be wedged by a stale row. A `running` row whose runner
    died is fenced by the scheduler itself once its proof of life ages past
    the grace window; counting it as busy would defer every cutover until
    someone intervened by hand.
  - the container names cannot be the signal. The runner keeps a warm pool of
    containers that have no job row at all, so counting them is permanently
    non-zero (GF-16, 2026-11-06): every cutover was deferred forever, and
    the channel reported that as an ordinary "deferred", which reads like
    normal operation.

If the store cannot be read, the pass refuses the cutover (exit 1) rather
than guessing. An unreadable store is a failure to surface, not a clean
deferral — a silently unreadable store stalls the channel with no signal.

Known boot behavior: the ci unit runs migrations, then the startup workspace
sweep, then spawns the event consumer. Triggers published while the consumer
is down or busy are durable and land once it drains — a `202` with a null
`pipeline_run_id` means queued, not lost; re-query before re-triggering.

Every release binary carries the commit it was built from, and the release
chain proves it. The build stamps the commit into the binaries
(`crates/gitforge-common/build.rs`, surfaced as `--version` on each service);
`gitforge-release-build` refuses to install a binary that does not report the
checkout's commit; `gitforge-release-preflight` and `gitforge-release-verify`
refuse a bundle whose binaries disagree with the `source_commit` the bundle
claims. The claim is therefore carried by the binaries themselves rather than
by whoever assembled the bundle.

This check exists because the release binaries live in gitignored paths at the
root of the source root: a bundle assembled from stale leftovers passed every
other gate — they were present, they were executable, and the checksum
manifest was computed from whatever was copied — while stamping a commit they
were never built from (GF-14, 2026-11-05). The build must therefore run in a
git checkout; a build from a source copy sets `GITFORGE_BUILD_COMMIT` (and
`GITFORGE_BUILD_DIRTY`) explicitly, and the same check applies.

Bundle cuts are atomic as of 2026-10-10: `gitforge-release-bundle` assembles
under `releases/.incomplete-<release-id>/` and renames into place only once
`READY` exists, so a half-cut bundle can never sit at the final name (and a
failed attempt's staging tree is cleared by the next run of the same
release id). The `.incomplete-` prefix is dot-hidden and never matches the
release-auto candidate glob.

### Cutover on the fedora instance (user units)

The fedora host runs a second, standalone GitForge instance under
**user-level** systemd (`gitforge-{api,ci,git-server,runner}.service`),
pinned to the promoted bundle through the `~/work/gitforge-current` symlink.
It is the validation/audit instance: release cutoffs and coverage probes run
there, isolated from the NAS control plane. Cut overs are drain-gated the
same way the NAS promote is, via the parametrized script:

```bash
# Run ON the fedora host ("remote" refers to the instance, not the login site).
scripts/gitforge-remote-cutover --units user \
    --db    ~/work/gitforge-audit-20260822/audit.db \
    --bundle ~/work/validation/releases/gitforge-<shortsha>-<YYYYMMDD> \
    --link  ~/work/gitforge-current          # add --dry-run to inspect first
```

The script polls the job table until nothing is `assigned`/`running` (a
pending-only backlog does not block), using the same reader as the NAS
promote — so a row left behind by a dead runner does not hold the drain
either, and the sqlite3 CLI is no longer required on the target host
(the python3 sqlite3 fallback serves it), stops the scheduler units first
(`ci`, then `runner`, then `api`/`git-server`), flips the symlink with
`mv -T`, restarts stateless before schedulers, and prints the boot-adoption
journal lines. Units that are not installed — or masked (retired) — on the
host are reported and skipped. For system-level template-unit hosts
(the NAS), pass `--units system`; the script then drives
`gitforge@{api,ci,git-server,runner}.service` through `sudo -n systemctl`.

Fedora operational notes:

- Non-interactive ssh has no session bus: `systemctl --user` fails silently
  unless `XDG_RUNTIME_DIR` is set (the cutover script exports
  `/run/user/$(id -u)` itself when missing).
- `systemctl --user list-unit-files` needs the `.service` suffix or a glob —
  a bare unit name matches nothing.
- Ad-hoc docker probes that bind-mount host directories must pass
  `--security-opt label=disable`: SELinux labels `user_tmp_t` dirs as
  unwritable from confined containers, which presents as `Permission
  denied` on writes the modes clearly allow. The runner's own job
  workspaces already handle their labeling.
- **Cut over the full service set together — never migrate the shared DB
  under a running peer.** sqlx caches per-statement column metadata at
  prepare time; when one service `ALTER TABLE`s the shared SQLite DB while
  another still holds prepared `SELECT *` statements, SQLite's
  auto-reprepare pairs a new column count with the stale metadata and the
  peer panics (`SqliteRow::current`: `index out of bounds: the len is 16
  but the index is 16`; ledger F40, 2026-10-10). `Restart=on-failure`
  bounds the damage to one aborted process, but the drain-gated
  stop-everything-then-start-together sequence avoids the window entirely.

### Two-instance topology (as of 2026-10-10)

- **NAS (control plane).** System-level template units
  `gitforge@{api,ci,git-server}.service` + the repo-of-record, the API
  gateway (:42780), the scheduler (:42781), and git serving (:42782). The
  NAS `gitforge@runner.service` unit is masked to prevent future starts. A
  systemd mask does not stop a process that was already running; verify the
  unit's `MainPID`, runner-owned containers, and durable in-flight jobs before
  calling local execution retired. `gitforge-release-auto` and
  `gitforge-status` skip masked units instead of failing the promote (the
  pre-fix behavior made every release roll back forever).

  **Audit snapshot — 2026-11-18:** this host violated that retirement
  assumption. `gitforge@runner.service` was masked but still active with PID
  3652512, running the 2026-11-12 release binary since Nov 12. Its journal
  shows it accepted jobs `31fbcd4d-1216-4f65-a6d4-a8f78ce6524e` and
  `a18e9131-9bb1-4054-a457-04230ecc0b45` concurrently and created their Docker
  containers on the NAS worktree. The runner also accepted the release job
  `b18a5439-29a1-42bf-a1e6-799ea91229ee`, which was still active at the time
  of inspection. Therefore this NAS runner was not retired at that time.
  Drain it through the durable pause/control-plane path and verify zero active
  jobs and owned containers before any operator stop or release action; do not
  infer retirement from `UnitFileState=masked`.
  The authoritative scheduler database is `/var/lib/gitforge/gitforge.db`,
  selected by `/etc/gitforge/database.env` (the ignored `/nas/.../data/gitforge.db`
  file is stale and must not be used for runtime conclusions). A read-only
  query on 2026-11-18 found `swarmone-docker` online with a fresh heartbeat,
  while `fedora-docker` was offline (last heartbeat 2026-11-12) and
  `t5500-docker` was offline (last heartbeat 2026-10-11). Thus the local runner
  was the only online executor in the authoritative store at that observation.
  The live `runners` table also lacked the candidate `storage_domain` and
  `paused` columns, confirming the November 17 scheduler schema changes had
  not been applied to the production database. Restore and validate at least
  one intended remote executor before draining the local runner; the running
  local process is carrying CI work.
- **Execution fleet.** Remote docker runners register into the NAS
  scheduler: `fedora-docker` on 192.168.1.202 and `t5500-docker`, so jobs
  dispatch off-host while pushes, runs, and logs stay on the NAS instance.
  A fresh `online` runner row with a stale heartbeat is the stale-registry
  defect class F26 — `gitforge-status` reports stale-online counts and
  degrades the verdict.
- **Fleet pause policy.** Only ONE runner is active at a time until the
  lease-supersede race (409 reassign loop, 2026-10-03) is retired by the
  newest-SHA-wins supersede (2026-11-03) plus lease-lifecycle repair.
  `fedora-docker` is kept paused on its host via
  `~/.config/gitforge/runner.paused` (the cron guard honors the flag);
  resume by removing that file. Pausing the second runner before starting
  work on it is mandatory, not optional.
- **Fedora standalone instance.** The user-unit instance above for release
  validation; cut over with `scripts/gitforge-remote-cutover --units user`.

## Docker Compose

Before `docker compose up`, set the required deployment variables in `.env`
(see `.env.example`):

| Variable | Why it is required |
|----------|--------------------|
| `GITFORGE_SCHEDULER_TOKEN` | Shared scheduler/trigger credential; scheduler auth is fail-closed without it |
| `GITFORGE_RUNNER_REGISTRATION_TOKEN` | Credential for the scheduler's runner-registration surface (`POST /runners`, and `POST /api/runners` on the gateway); registration is fail-closed without it |
| `DOCKER_GID` | Host group id of `/var/run/docker.sock` (`stat -c %g /var/run/docker.sock`) so the non-root runner can use the mounted socket |
| `GITFORGE_WORKSPACE_HOST_DIR` | Host directory (create it first) where CI checks out run workspaces; bind-mounted at the same absolute path in ci and runner because the runner passes workspace paths to the host Docker daemon as bind sources |

```bash
# Start all services
docker-compose up -d

# Check health
curl http://localhost:42780/health
curl http://localhost:42781/health  # CI/Scheduler

# Read-only Fedora service and endpoint report (user-level systemd)
./scripts/gitforge-status
./scripts/gitforge-status --json

# View logs
docker-compose logs -f
```

## Health Checks

```bash
# Check API health
curl http://localhost:42780/health

# Expected response:
# {"status":"healthy","timestamp":"2026-07-14T12:00:00Z","database":"connected"}
```

## Troubleshooting

### Service Won't Start

1. Check ports aren't already in use:
   ```bash
   lsof -i :42780  # API
   lsof -i :42022  # Git SSH
   lsof -i :42782  # Git HTTP
   ```

2. Check logs for errors:
   ```bash
   RUST_LOG=debug cargo run -p api
   ```

### Jobs Not Being Scheduled

1. Verify CI orchestrator is running
2. Check scheduler has runners registered:
   ```bash
   curl -H "Authorization: Bearer $TOKEN" http://localhost:42780/api/runners
   ```
3. Check CI logs for queue processing

### Runner Not Picking Up Jobs

1. Verify runner is registered. The runner list is served by the API gateway;
   the scheduler on 42781 only exposes `POST /runners` (registration and
   heartbeat), so query the gateway:
   ```bash
   curl -H "Authorization: Bearer $TOKEN" http://localhost:42780/api/runners
   ```
2. Check runner logs for heartbeat errors
3. Verify runner can reach scheduler

### Safely Submit or Cancel a Job

Use the operator credential for control-plane actions. Always supply a stable
idempotency key when submitting so retries cannot duplicate work:

```bash
curl -X POST http://localhost:42781/jobs \
  -H "Authorization: Bearer $GITFORGE_SCHEDULER_OPERATOR_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"pipeline_run_id":"<run-id>","repo_id":"<repo-id>","commands":["cargo test"],"working_dir":null,"idempotency_key":"<attempt-id>"}'

curl -X POST http://localhost:42781/jobs/<job-id>/cancel \
  -H "Authorization: Bearer $GITFORGE_SCHEDULER_OPERATOR_TOKEN"
```

Do not use the operator credential in runners. The shared token remains only
as a backward-compatible migration fallback.

### Database Locked

The database is SQLite (`DATABASE_URL`, e.g.
`sqlite:/data/gitforge.db?mode=rwc`); there is no PostgreSQL backend. SQLite
serializes writers, so bursts of concurrent writes surface as
`database is locked`. Keep the write path short and add runners gradually —
the scheduler queue absorbs bursts better than extra direct writers.

## Development

### Running Tests

```bash
# Run all tests
cargo test --workspace

# Run specific crate tests
cargo test -p gitforge-ci

# Run with output
RUST_LOG=debug cargo test -p gitforge-events
```

### Code Quality

```bash
# Lint
cargo fmt --check
cargo clippy --workspace -- -D warnings

# Format
cargo fmt
```

## Configuration

Services are configured exclusively through environment variables; there is no
config file. The `gitforge` CLI keeps its own client configuration (server URL
and auth token), which it writes after `gitforge auth --login`.

### Environment Variables

| Variable | Service | Default | Description |
|----------|---------|---------|-------------|
| `JWT_SECRET` | api | - | JWT signing secret (required) |
| `DATABASE_URL` | api | sqlite:/data/gitforge.db | Database URL |
| `GITFORGE_RUNNER_NAME` | runner | runner | Stable unique runner identifier; distinct for concurrent instances |
| `GITFORGE_SCHEDULER_URL` | runner | — | Scheduler endpoint (required) |
| `GITFORGE_RUNNER_CAPACITY` | runner | 2 | Max concurrent jobs |
| `GITFORGE_HEARTBEAT_INTERVAL` | runner | 30 | Heartbeat interval in seconds |
| `GITFORGE_JOB_HEARTBEAT_INTERVAL` | runner | 15 | Per-job lease-heartbeat interval in seconds (#243) |
| `GITFORGE_FETCH_INTERVAL` | runner | 5 | Job-poll interval in seconds |
| `GITFORGE_SCHEDULER_TOKEN` | runner | _(none)_ | Bearer token for scheduler API. Required in compose: the scheduler rejects runner/operator requests when unset |
| `GITFORGE_RUNNER_REGISTRATION_TOKEN` | api, ci, runner | _(none)_ | Bearer token for runner registration at the scheduler (`POST /runners`) and the gateway (`POST /api/runners`). Required in compose: registration is refused when unset. The runner falls back to `GITFORGE_SCHEDULER_TOKEN` when it is unset locally |
| `GITFORGE_RUNNER_STANDALONE` | runner | `deny` | `deny` exits the runner when scheduler registration fails; `allow` falls back to standalone execution |
| `GITFORGE_REGISTER_ATTEMPTS` | runner | `6` | Registration attempts against an unreachable scheduler before giving up |
| `GITFORGE_REGISTER_BACKOFF_SECS` | runner | `1` | Initial registration backoff; doubles per failed attempt up to a 30s cap. Auth rejections (401/403) are never retried |
| `SSH_PORT` | git-server | 42022 | SSH port |
| `HTTP_PORT` | git-server | 42782 | HTTP port |
| `GITFORGE_SSH_HOST_KEY` | git-server | `$HOME/.ssh/gitforge_host_ed25519` | ed25519 host key path; generated on first boot, persisted on the `ssh-data` volume, published as `.pub` for `known_hosts` pinning |

**SSH key registry:** git-over-SSH accepts only public keys registered to
an account through `POST /api/ssh-keys` (JWT required). Authentication
matches the presented key's OpenSSH fingerprint; unregistered keys are
rejected and the connection fails with `Permission denied (publickey)`.
If the registry is unreachable, connections are refused rather than
allowed through.

## Logging

Services use `tracing` for structured logging.

```bash
# Set log level
RUST_LOG=debug cargo run -p api
```

`RUST_LOG` is a `tracing` `EnvFilter` directive, not a format switch: it
selects which targets and levels are emitted (`info`, `debug`,
`gitforge_ci=trace`, and so on). Services default to `info` and always emit
structured `tracing` events.

## Metrics

Prometheus metrics available at `/metrics` on both the API (:42780) and the
scheduler (:42781); the scheduler's endpoint carries the fuller set (job,
lane, and dispatch counters).

- `gitforge_http_requests_total` - HTTP request count by method and path
- `gitforge_job_duration_seconds` - Job execution duration
- `gitforge_runners_online` - Number of online runners (scheduler side;
  refreshed from durable rows every 30s — before 2026-11-03 this gauge
  never moved off zero)
- `gitforge_pipeline_runs_total` - Pipeline runs by status
- `gitforge_artifact_size_bytes` - Artifact sizes

## Backup

```bash
# Backup database
docker-compose cp api:/data/gitforge.db ./backup/

# Backup artifacts
docker-compose cp api:/data/artifacts ./backup/
```

## Scaling Runners

```bash
# Scale horizontally
docker-compose up -d --scale runner=3
```

## Security Checklist

- [ ] Change JWT secret from default
- [ ] Configure CORS origins
- [ ] Restrict access to the SQLite database file (there is no network database)
- [ ] Set up TLS reverse proxy
- [ ] Configure firewall rules
- [ ] Front the API with a rate-limiting proxy (no rate limiter is built into the API)
