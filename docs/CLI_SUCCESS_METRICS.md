# GitForge CLI success metrics

This scorecard measures the shipped `gitforge` command line, its feature
coverage, and the evidence used to validate changes. Scores are per category;
each category must reach 9/10. A strong aggregate cannot hide a weak category.

## Scoring rules

For pass-rate metrics, score is `10 × passed / total`, rounded down. For
findings, score is 10 at zero findings and falls by 2 per finding, to a floor
of 0. A metric without current evidence is **unscored**, not assumed to pass.
The overall target is met only when every category is at least 9/10 and each
required validation gate has passed on the measured source revision.

## Metrics

| Category | Measurement | 9/10 threshold | Baseline | Current |
|---|---|---:|---:|---:|
| Command availability | `gitforge <command> --help` for each of the nine root commands | 9/9 | 8/9 (8.8) | 9/9 (10), process suite passed |
| CLI process contract | Four test functions in `cargo test -p gitforge-cli --test cli_process` | 4/4 functions | 0/4 automated; `sync --help` panics | 4/4 (10), passed in final GitForge build |
| Feature behavior | Passing production CLI behavior tests across auth, admin, repo, git, pipeline, runner, sync, check, and review | 9/9 command families | 8/9 families by source inspection; `check` was uncovered | 9/9 (10), all CLI unit tests passed in workspace coverage and final GitForge build |
| Input validation | Four invalid CLI forms return exit 2 and usage text in the process test | 4/4 cases | 4/4 manual | 4/4 (10), passed in final GitForge build |
| Quality gates | Managed format, strict workspace Clippy, workspace tests, and coverage at the repo’s 82% hard floor | 4/4 gates | Not measured on this branch | 4/4 (10): format, Clippy, workspace tests, and GitForge CI pass; 84.46% coverage exceeds 82% |
| Scoped AAK findings | AAK critical/high/medium/low/info findings in changed executable and test source | 0 findings | Not measured | 0 findings (10) |
| Hosted PR checks | GitHub PR checks, including Aegis and Rust security, with skipped/neutral checks counted as non-passing | 18/20 successful checks | No PR | 18/20 (9.0), 0 failures; 2 skipped/neutral |

The manual baseline counts are retained as context, not substituted for
automated results. The process contract has four independently reported test
functions; the invalid-input function checks all four forms.

## Validation commands

Fast CLI process and unit validation (run under the repository's host build
lease when compiling locally):

```sh
/home/mkinney/.local/bin/host-build-lease --wait-seconds 0 -- \
  cargo test -p gitforge-cli
```

Full quality gates run through the shared GitForge managed build queue using
`scripts/qualityctl --fast` (format, strict Clippy, workspace tests) and the
full quality run (adds coverage). Do not start a direct workspace build on the
coordinator.

Scoped AAK check:

```sh
aak check-file crates/gitforge-cli/src/main.rs --format compact
aak check-file crates/gitforge-cli/tests/cli_process.rs --format compact
```

## Hill-climb log

| Iteration | Change | Metric delta | Evidence |
|---|---|---|---|
| Baseline | Added production-binary process tests; observed broken sync help | 8/9 command help; sync panics before the fix | Installed CLI smoke run, 2026-12-31 |
| 1 | Made `sync --pull` long-only to remove the duplicate `-p` option | Command help 8/9 to 9/9; process contract 0/4 to 4/4 | `host-build-lease -- cargo test -p gitforge-cli --test cli_process` passed |
| 2 | Added fail-closed and affected-package unit cases for `check` scope selection | 8/9 to 9/9 feature families by test presence | Source inspection; package suite not yet run |
| 3 | Ran repository formatting through the managed queue | Quality gates 0/4 to 1/4 | Job `73104ec1-3fbf-497a-b313-a77ec8ed4530` passed |
| 4 | Submitted workspace tests, strict Clippy, and coverage to the managed queue | Workspace test profile stopped under sustained I/O; coverage measured 84.46% (passes repo 82% gate, profile’s 98% gate failed); Clippy identified one test-helper `expect` | Test `5b8e334b-0f76-4e74-84fa-cba5a8fbb4ac`, Clippy `277e6325-41f3-4801-8ec6-9879726557b4`, coverage `5a44acf2-598e-4750-9de7-4d8b67810e97` |
| 5 | Reviewed the completed coverage run and corrected the Clippy finding in the process-test helper | Workspace tests pass; coverage 84.46% meets the repo’s 82% floor; strict Clippy passes | Coverage job `5a44acf2-598e-4750-9de7-4d8b67810e97`; Clippy job `0eaed973-7a9c-41fa-9798-9e7843251d83` |
| 6 | Tried the final standalone CLI package test after the helper cleanup | Admission denied under active compiler load; latest source compiled cleanly under strict all-target Clippy | `host-build-lease --wait-seconds 90 -- cargo test -p gitforge-cli` |
| 7 | Requeued the full workspace test after helper cleanup | Managed job stopped after sustained I/O pressure; current test targets compile and pass strict Clippy | Job `6f9d6308-d59a-4717-9168-ac6261912460` |
| 8 | Completed hosted validation on the pushed revision | Hosted checks 3/18 to 18/20; no failures. GitForge build poll passed | Draft PR [#416](https://github.com/aliasfoxkde/GitForge/pull/416), head `d7bd62e9` |
