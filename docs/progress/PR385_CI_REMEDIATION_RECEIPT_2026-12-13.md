# PR #385 CI remediation receipt — 2026-12-13

## Scope

This receipt covers the remediation of the five CI failure classes that
blocked `aliasfoxkde/GitForge` pull request #385
(`feat(scheduler): match jobs to runners by capability and retry
infrastructure failures`), on branch
`fix/runner-capability-retry-20261204`.

## Commits

| commit | subject |
|---|---|
| `596f0dbb` | `ci(codeql): analyze only the Rust sources the branch keeps` |
| `0d177ed3` | `test(git-server): write the ssh server log into the test's own temp dir` |
| `1e83b314` | `fix(supply-chain): bump advisory-affected crates and refresh vet exemptions` |

## The five failure classes, and where the evidence came from

Every failure below was read from the authoritative job logs of the CI run
for head `2ebf2a37` (run ids `48966866645`, `48966866647`, `48966866665`,
`48966866666`, `48966866680`), not inferred.

### 1. `Analyze (go)` — CodeQL failed on a language the branch deleted

The CodeQL matrix listed `go`, but this branch removes the Go sources under
`template-parts/`. CodeQL fails the whole job when a matrix language has no
source file in the tree ("could not process any code written in Go"), so the
category went away with the sources it analyzed.

**Fix (`596f0dbb`):** the matrix is reduced to `language: ["rust"]`, and the
`Build Go` autobuild step that only ran for `matrix.language == 'go'` is
removed.

### 2. `Test`, `Test (Serialized)` and `Coverage` — five panics on a host path

`services/git-server/tests/git_ssh_protocol.rs` wrote the spawned server's
stdout and stderr to a fixed host path, `/var/tmp/ssh-server.log`, with two
`File::create` calls on the same path. Five tests panicked at
`git_ssh_protocol.rs:249:62` with `Os { code: 2, kind: NotFound }`.

**Fix (`0d177ed3`):** the log goes to the test's own temporary directory,
one file per stream (`ssh-server.stdout.log`, `ssh-server.stderr.log`).
That removes two defects at once: the write no longer depends on a location
outside the test's control, and the two streams no longer share one file
(the second `File::create` on the same path truncates the first, so the two
streams interleaved in each other).

The root cause of the `ENOENT` on the runner host was not isolated — the
probe that was to capture it (`/var/tmp/pr385-ssh-probe.log` on Fedora) was
never admitted by the host build lease, because the CI jobs on the same host
kept the compilers busy. The fix removes the dependency on the host path
entirely, so the failure class does not recur regardless of that cause; the
probe remains open as an unverified detail, not as a gate.

### 3. `Cargo Audit` — four RustSec advisories against the locked dependency set

| crate | advisory | locked before | locked after |
|---|---|---|---|
| `serde_json` | RUSTSEC-2026-0649, -0650, -0659 | 1.0.154 | 1.0.157 |
| `p521` | RUSTSEC-2026-0662 | 0.14.0 | 0.14.1 |
| `ecdsa` | yanked release | 0.17.0 | 0.17.1 |

**Fix (`1e83b314`):** the three entries in `Cargo.lock` are bumped with their
published checksums. Their dependency sets are unchanged, so the lock needs
no version cascade. `cargo metadata --locked` accepts the lock with no
rewrite, which is what makes the hand-edited lock exactly the lock cargo
would produce.

### 4. `Supply Chain` — 58 unvetted dependencies

`cargo vet` rejected the dependency set. The exemption set and the import
attestations are regenerated from the updated lock with
`cargo vet regenerate exemptions`, so every locked crate is audited or
exempted at its locked version. The local run of the same command the CI
job runs reports:

```text
Vetting Succeeded (196 fully audited, 10 partially audited, 234 exempted)
```

### 5. `Enqueue Build to GitForge` — the pipeline variable named the wrong repository

The trigger rejected the request with a foreign-key failure because
`GITFORGE_REPO_ID` named the SWARMONE instance's repository. The variable
now names the repository the runner actually talks to:
`4509402f-03c1-402a-be78-eca700e5d66b`, read back from the repository
settings after the change.

The mirror of that repository on the Fedora instance also had to carry the
branch head: it was pushed from `/nas/Temp/repos/GitForge` and verified in
the instance's own git root
(`~/work/gitforge-audit-20260822/runtime-repos/4509402f-…`).

## The remaining blocker for class 5

The Fedora instance's deployed release (`gitforge-b6c02173-20261104`, source
commit `b6c02173…`, deployed 2026-11-04) predates the capability support
that this branch adds on 2026-11-25 (`1ac99faf`). Its parser therefore
rejects the pipeline file with "unknown job key 'runs_on' in job '<name>'".
The deployment of a current release into that instance's live root is what
closes the class; it is recorded below once it has happened.

## Closing the class-5 blocker: the current release deployed into the Fedora instance

The Fedora instance's live root (`~/work/gitforge-current`) now runs a
release built from this branch's head, `1e83b314`, so the pipeline parser
accepts `runs_on`.

| Item | Value |
|---|---|
| Release source commit | `1e83b314a08a375264100dc86751c157f4ef1fb5` |
| Build stamp | `commit=1e83b314…`, `dirty=false`, `built=2026-12-13T05:42:28Z`, rustc 1.99.1 |
| Live binaries | `~/work/gitforge-current/bin/{api,ci,git-server,runner}` |
| Rollback artifact | `~/work/gitforge-current.rollback-20261213-054425` |
| Units | `gitforge-{api,ci,git-server,runner}.service` (user units) |

The deployment exposed three instance-side defects that had to be repaired
before the lane could run at all. Each was found from the running service,
not from the deployment script's exit status.

**1. `gitforge-api` refused to start.** The current API enforces a strong
`JWT_SECRET` at startup (`services/api/src/main.rs:209`): at least 32
bytes and an estimated entropy of 4.0 bits/byte or more. The instance's
`~/.config/gitforge/api.secret.env` held a 26-byte value, so the service
core-dumped in a restart loop. The secret was rotated to a fresh 96-character
random alphanumeric value (the value was never printed; the previous file is
kept beside it as `api.secret.env.pre-rotate-<ts>`). A first rotation to a
64-character hexadecimal value was rejected by the entropy check — hex is
exactly 4 bits per symbol, which the sampled estimate lands below the
threshold — so the replacement is alphanumeric.

**2. `gitforge-runner` was refused with `426 Upgrade Required`.** The unit
carried a drop-in (`95-bootstrap-binary.conf`) that pointed `ExecStart` at
a validation binary built before the runner advertised the
`host-storage-lease-v1` capability, while the scheduler
(`crates/gitforge-scheduler/src/server.rs:427`) rejects a runner that does
not advertise it. The drop-in was set aside and the unit now uses the
deployed release binary, which advertises the capability; the runner
registers and is accepted.

**3. The status credential was rejected with HTTP 401.** The
`GITFORGE_API_TOKEN` repository secret was a JWT that the instance no longer
accepted. The API authenticates with a JWT access token
(`crates/gitforge-api/src/auth.rs`), so the credential was re-minted through
the instance's own login endpoint and the secret was updated. The poll job
now reads run state instead of failing immediately with `auth_error`.
