# SDK PR checks against NX callers

AGT-32 adds an ephemeral consumer check before an SDK import. It does not
perform a Copybara import or change release certification.

Every SDK pull request starts one `ubuntu-latest` job, cancelled by a newer
push to that PR. A single blobless, full-history NX checkout resolves master
and `copybara/sdk-import-ready`; the exact SDK PR head is checked out too, both
with credentials persistence disabled. The SDK's automatic token cannot read private NX, so a
read-only NX deploy key (`sdk-pr-nx-integration` on tealstreet-next) is
required as `NX_INTEGRATION_DEPLOY_KEY`: it reads that one repository and
nothing else, and every account that can push an SDK branch already reads NX.
Fork PRs and a missing key refuse explicitly before private checkout.
No production credentials, self-hosted runner, artifact upload or write
credential are used. The key is present only during admission, checkout and
base selection, which holds it in a step-local file with GitHub's pinned host key.

## NX baseline

NX master lags SDK master while an import waits on `copybara/sdk-import-ready`
for its beta WASM release. Overlaying a PR onto that older tree conflicts on any
file the staged import changed. If that release in turn needs SDK master green,
nothing can merge. `.github/scripts/nx-base.mjs` therefore selects the newest
correct base:

- the staged head, when it contains NX master;
- otherwise a local merge of NX master into the staged head, when `git merge-tree`
  is clean (the same combination the pin admission job performs);
- otherwise NX master.

The staged head's single `SdkMirror-RevId` names the SDK revision it carries,
and it must be on the PR base. The overlay delta is computed against that
revision. On a missing, ambiguous or off-base label, or a merge conflict, it
falls back to NX master and the PR base SHA, as before. An already admitted
staged head or an absent branch also uses master. The chosen base and the
reason are written to the step summary. Any other Git failure fails the step.
The gate's own scripts run from a sparse `gate/` checkout of the merge ref
(`github.sha`), the same revision as this workflow file; the PR head is only
the overlay's source, so a branch cut before the scripts existed still runs.
Private NX command output stays in mode-600 runner-temporary logs and is never
uploaded; public logs report the gate and its result (throwaway TEAL-189 proof). A failed gate prints a
diagnosis to its log and the job summary (TEAL-189): a consumer break, an infra
failure (killed, unable to start, or a network, memory, disk or registry
signature) or unclassified. It names up to 20 each of failing Turbo tasks,
TypeScript error locations and codes, ESLint files and rule IDs, and failing
tests (Vitest `FAIL` and node:test `not ok` lines, by file and title), but never
their messages, stacks or values, which can quote private source. An overlay
conflict names each conflicted mirrored path, the NX baseline, the SDK import
it carries (its `SdkMirror-RevId`), the PR's SDK base and head, and per file
whether the PR base lacks SDK commits NX already has (merge SDK master), NX
lacks commits on the PR base (import lag), or NX's copy differs from the SDK
(an NX-side edit). A final step lists every failed step and its kind, so
checkout and baseline failures, which print nothing of the gate's own, are
named as infra. Failures retain nonzero status. Reproducing the pinned command in an authorized NX checkout provides
the detailed private output.
The required context remains named `ci`: a cheap hosted aggregate requires
the unchanged SDK validation steps (`SDK checks`) and this reusable job.
Failed, cancelled or skipped PR gates refuse. Master pushes and manual mirror
CI keep their existing checks without running the PR-only consumer job.

## Overlay

The SDK merge-base-to-head patch is mapped using pinned NX's literal
`TEALSTREET_SDK_FILES`, `TEALSTREET_SDK_MIRROR_FILES` and `ROOT_SCAFFOLDING`
definitions in `mirrors/copy.bara.sky`. Three-way application preserves newer
unrelated NX changes and handles deletions/modes. Conflicts, unsupported path
syntax, uncovered paths and symlinks refuse. This is a disposable local tree;
it is never pushed or labelled as an accepted mirror import.

The job runs the NX unrolled-server reader and Rust release-runbook tests,
then a frozen NX install, UI dependency builds, Next type generation, full
`typecheck:ci`, `lint:ci`, `test:ci` and the web build script. Later gates still
run after earlier gate failures once preparation succeeds; failures stay fatal.
NX root task aliases retain their maintained workspace exclusions.

When candidate WASM inputs match the published pin, the ordinary strict
prebuild validates and installs its assets. Otherwise all beta families are
built from the candidate tree with pinned tools and required optimization.
Only this unpublished integration job runs the exact web `build` script body
after that candidate preparation, without invoking the publication-only
`prebuild` lifecycle. No pin, production guard, package script or release
workflow is changed. No candidate output is uploaded or promoted.

The existing `docker-native-server-pr.yml` already builds both production
Dockerfiles from the SDK root with cache-only output and no push. Its existing
regressions and this gate's tests retain that coverage rather than duplicating
two more image builds.

Standard public-repository hosted minutes are free ([GitHub runner reference](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)).
The new job has a 120-minute ceiling and executes serially on one runner;
actual duration is unmeasured. A WASM input change can rebuild all beta
families, so this is a real compute cost despite zero billed runner minutes.
The aggregate adds one job with a five-minute ceiling and no checkout/install.
The two existing image jobs each retain their 30-minute ceiling. No extra
Vultr runner capacity is consumed.

Offline Git fixtures exercise mapped edits/deletions, preservation of NX-only
changes and conflict refusal. Base fixtures cover a staged head containing
master, a clean merge, conflict and bad-label fallbacks, and a caps-only PR that
refuses on lagging master but applies onto the staged base. Workflow tests require the reader/runbook and
real task commands, immutable checkout, credential boundaries and cache-only
image builds. Full NX/native builds belong in CI, not on the shared mini.
