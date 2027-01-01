# Contributing

This is a mirror repository. Work here through normal pull requests; you do not
need access to the upstream Tealstreet monorepo.

## Quick Start

Install the small workflow tools once:

```bash
brew install just gh
gh auth login
```

Start a branch from the latest `master`:

```bash
just start feat/my-change
```

Run checks before opening a PR:

```bash
just check
```

Push and open the PR:

```bash
just pr
```

After the PR is merged:

```bash
just done feat/my-change
```

## Plain Git Workflow

```bash
git switch master
git pull --ff-only origin master
git switch -c feat/my-change

yarn typecheck
yarn lint
yarn test

git push -u origin HEAD
gh pr create --fill

git switch master
git pull --ff-only origin master
git branch -d feat/my-change
```

## Testing budgets

Root `yarn test` runs every workspace's suite once, through `test-ci` or else
`test-unit`, with a shared Vitest duration reporter. Four workspaces have both tasks
for the same suite; running both put `safe-cex`'s 848 test files on the runner
twice at the same time. Any individual default-run Vitest test over
**120 s** fails the run, including synchronous tests that cannot be interrupted by a
Vitest timeout. CI uploads each test's name and duration in the `test-durations`
artifact (`.cache/test-durations/` locally). This is a completed-test duration
gate, so it does not interrupt an infinite loop. The workflow guard rejects any
other test command in a workspace's `test-ci` or `test-unit`.

CI runs every `node --test` file through `scripts/node-test.mjs`, which keeps the
spec output and adds a reporter that fails the run on any leaf test over the same
**120 s** (`.github/scripts/node-test-duration-reporter.mjs`). It times completed
tests, like the Vitest reporter. `.github/tests/test-duration.test.cjs` rejects a
bare `node --test` in the mirror's workflows and package scripts; NX's own tests,
run from `nx-integration.yml` inside the NX checkout, keep NX's budget.

Every pre-merge CI `cargo test` runs through `sdk-rs/harness/run-all-checks.mjs`, which
caps each Rust test at the same **120 s** (`sdk-rs/harness/test-time-cap.mjs`).
Stable libtest reports no per-test durations, so the cap reads libtest's own
progress lines: its 60 s "has been running" warning on threaded runs and the
`test NAME ... ` start line on `--test-threads=1` runs. A test still running at
120 s is killed with its command, which fails; one that finishes over 120 s fails
too. Either way the log names the test binary, the test and its duration. A stopped
run also prints `INCOMPLETE RUN` with every test that gave no result and those that
had already failed, so it cannot be read as a whole run. Keep
libtest's default output: `-q`, `--quiet`, `--format` and `--nocapture` hide the
progress lines, and the workflow guard in `test-time-cap.test.mjs` rejects them.
Lower a slow Rust test's default case count behind a `*_RUNS` env var, or mark it
`#[ignore = "<reason and how to run it>"]` and run it explicitly.

Property tests should default to at most about **60 s per test on CI**, leaving
headroom for runner load. Measure against a recent master **SDK checks** job,
keep every assertion, and move full sweeps behind a descriptive `*_RUNS` env var.
Beside a lowered default, document the old run count, measured CI time and reason.
Use `nice` and `--maxWorkers=2` for scoped local measurements.

A longer full sweep must opt out per test, with an explicit reason and its
specific env var; setting an unrelated env var never exempts a test:

```ts
it(
  'checks generated books',
  {
    meta: {
      testBudget: {
        runsEnv: 'BOOK_CHECK_RUNS',
        reason: 'Exhaustive book enumeration for an explicit full sweep.',
      },
    },
  },
  () => {
    const runs = Number(process.env.BOOK_CHECK_RUNS ?? 100);
    // Generate books and keep all correctness and coverage assertions.
  },
);
```

Declare `testBudget` in the test options, not by assigning `task.meta` inside
the body: `it.each` passes no test context, so the body form throws there.

Default-run tests must not assert wall-clock time: a loaded CI runner can make
a 300 ms call take several times longer. Put performance bounds behind an
opt-in env var (for example, `DRAG_FRAME_TIMING=1` in script-api-core's
enforced-risk tests, which Turbo forwards to test tasks) or assert work done, such as call or iteration counts.

Only a positive integer value of that test's env var activates the exception.
The reporter prints `FULL SWEEP`, its reason and duration, and records the
exception in the artifact. Turbo forwards `*_RUNS` and `*_SEED`; test tasks
always execute so the duration gate measures the current runner. For example:

```bash
R6_FLOOR_RUNS=1000 yarn test --filter=@tealstreet/script-api-core
```

To test single Rust packages in minutes, push a throwaway branch with one extra workflow that triggers on that branch and runs `cargo test --locked -p <package>`, one matrix job per package.
Keep that workflow out of every PR, push each new try to a new branch name, and delete the branches afterwards.

## Licensing

This repository is MIT-licensed (see `LICENSE`). By opening a pull request you
agree that your contribution is licensed under the same terms. Vendored code
under `thirdparty/` keeps its upstream licence; see `THIRD_PARTY_NOTICES.md`.

## Secrets

Never commit API keys, secrets, private keys or session tokens, including in
test fixtures and comments. CI scans every new commit and fails the PR on a
match. Report a vulnerability as described in `SECURITY.md`, not in an issue.

## Rules

- Do not commit directly to `master`.
- Do not add release or publish automation.
- If Git reports a conflict, stop and ask in the PR.
- Keep PRs focused. A maintainer reviews and merges accepted changes.
- Merged mirror PRs sync upstream automatically.

For an already-reviewed PR refreshed only by a plain master merge, follow the
[exact-head CLEAR carry rule](AGENTS.md#carrying-clears-across-a-plain-master-merge).
The proof carries existing eligible reviews; it does not create approvals or waive
new-head CI, including executed successful combined consumers for write paths.
