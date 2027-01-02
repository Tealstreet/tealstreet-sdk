const assert = require('node:assert/strict');
const { existsSync, readFileSync } = require('node:fs');
const { join } = require('node:path');
const test = require('node:test');
const { execFileSync } = require('node:child_process');
const { mkdtempSync, mkdirSync, writeFileSync, chmodSync, symlinkSync, rmSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { pathToFileURL } = require('node:url');
const { isolateGitEnvironment } = require('../../scripts/git-fixture-isolation.cjs');

isolateGitEnvironment();

const workflowPath = join(__dirname, '../workflows/nx-integration.yml');
const workflow = existsSync(workflowPath) ? readFileSync(workflowPath, 'utf8') : '';
const caller = readFileSync(join(__dirname, '../workflows/ci.yml'), 'utf8');
// The one place NX is checked out; every job that needs it uses this action.
const candidate = readFileSync(join(__dirname, '../actions/nx-candidate/action.yml'), 'utf8');
const jobs = Object.fromEntries(workflow.slice(workflow.indexOf('\njobs:\n') + 7).split(/^  (?=[a-z][a-z-]*:\n)/m).slice(1)
  .map((text) => [text.slice(0, text.indexOf(':')), text.slice(text.indexOf('\n') + 1).replace(/(?:^  #.*\n|^\n)+$/m, '')]));
const NX_JOBS = ['base', 'static', 'risk', 'tests', 'web-tests', 'build'];

test('SDK PRs run the NX caller gate on free hosted runners without publication authority', () => {
  assert.match(caller, /^  pull_request:/m);
  assert.match(caller, /uses: \.\/\.github\/workflows\/nx-integration.yml/);
  assert.match(workflow, /^  workflow_call:/m);
  assert.deepEqual(Object.keys(jobs), ['base', 'wasm', 'static', 'risk', 'tests', 'web-tests', 'build', 'nx']);
  for (const [name, job] of Object.entries(jobs)) assert.match(job, /^    runs-on: ubuntu-latest$/m, name);
  assert.match(workflow, /cancel-in-progress: true/);
  for (const text of [workflow, candidate]) assert.doesNotMatch(text, /pull_request_target|self-hosted|: write\b|continue-on-error/);
});

test('NX is checked out by one action alone, and no credential persists', () => {
  assert.doesNotMatch(workflow, /Tealstreet\/tealstreet-next|ssh-key/);
  assert.equal([...candidate.matchAll(/Tealstreet\/tealstreet-next/g)].length, 1);
  assert.doesNotMatch(candidate, /repository:|ssh-key:/);
  for (const text of [workflow, candidate]) {
    assert.equal([...text.matchAll(/uses: actions\/checkout@/g)].length, [...text.matchAll(/persist-credentials: false/g)].length);
    assert.doesNotMatch(text, /gh api|GH_TOKEN|token: \$\{\{ secrets\./);
  }
  assert.ok(candidate.includes('node gate/.github/scripts/nx-base.mjs "$GITHUB_WORKSPACE/sdk" "$GITHUB_WORKSPACE/nx" "$SDK_PR_BASE" \\\n            git@github.com:Tealstreet/tealstreet-next.git "$NX_MASTER" "$NX_READY"'));
  assert.ok(candidate.includes('SDK_BASE: ${{ steps.baseline.outputs.sdk-base }}'));
  assert.ok(workflow.includes('NX_BASELINE: ${{ steps.nx.outputs.sha }}'));
});

test('only the base job resolves moving refs; every other NX job is pinned to its answer and its tree', () => {
  const pins = ['master', 'ready', 'tree'].map((name) => `          ${name}: \${{ needs.base.outputs.${name} }}\n`).join('');
  for (const name of NX_JOBS) {
    assert.equal(jobs[name].includes(pins), name !== 'base', name);
    assert.equal([...jobs[name].matchAll(/uses: \.\/gate\/\.github\/actions\/nx-candidate/g)].length, 1, name);
    if (name !== 'base') assert.match(jobs[name], /^    needs: (?:base|\[base, wasm\])$/m);
  }
  assert.match(candidate, /if \[ -n "\$EXPECTED_TREE" \] && \[ "\$tree" != "\$EXPECTED_TREE" \]; then\n[\s\S]*?exit 1\n/);
  for (const name of ['master', 'ready', 'tree']) assert.ok(jobs.base.includes(`      ${name}: \${{ steps.nx.outputs.${name} }}\n`));
});

test('a job holds NX or shares files, never both', () => {
  const sharing = /upload-artifact|actions\/cache@|cache\/save|--push\b|id-token:/;
  assert.doesNotMatch(candidate, sharing);
  for (const [name, job] of Object.entries(jobs)) {
    const holdsNx = /nx-candidate|secrets\./.test(job);
    assert.equal(holdsNx, NX_JOBS.includes(name), name);
    if (holdsNx) assert.doesNotMatch(job, sharing, name);
  }
  // The sharing job sees the public SDK only: the workflow's own revision and the PR head.
  assert.match(jobs.wasm, sharing);
  assert.doesNotMatch(jobs.wasm, /repository:|GITHUB_WORKSPACE\/nx"|working-directory: nx/);
  assert.deepEqual([...jobs.wasm.matchAll(/^          ref: (.*)$/gm)].map((match) => match[1]),
    ['${{ github.sha }}', '${{ github.event.pull_request.head.sha }}']);
  assert.doesNotMatch(jobs.wasm, /restore-keys/);
  assert.ok(jobs.wasm.includes('key: nx-wasm-${{ runner.os }}-${{ runner.arch }}-${{ needs.base.outputs.wasm-fingerprint }}-'));
  // The only cache an NX job reads is the one SDK CI saved from the public lockfile.
  assert.equal([...candidate.matchAll(/actions\/cache/g)].length, 1);
  assert.match(candidate, /uses: actions\/cache\/restore@v6\n[\s\S]*?key: yarn-dependencies-[^\n]*-\$\{\{ hashFiles\('sdk\/yarn\.lock'\) \}\}\n/);
});

test('caller validation includes reader/runbook checks and actual NX gates', () => {
  for (const command of ['unrolled-server-changes.test.mjs', 'rust-release-runbook.test.mjs',
    'yarn typecheck:ci', 'yarn lint:ci', 'yarn test:ci:affected', 'nx-integration.mjs build']) {
    assert.ok(workflow.includes(command), `missing actual gate: ${command}`);
  }
});

test('the NX test scope comes only from NX\'s own selector, and a missing suffix fails the step', () => {
  assert.ok(jobs.base.includes('GITHUB_EVENT_NAME=pull_request TURBO_SCM_BASE="$NX_BASELINE"'));
  assert.ok(jobs.base.includes('scope node scripts/ci-affected.mjs'));
  assert.ok(jobs.base.includes(`grep -qE '^suffix=(:affected)?$' "$GITHUB_OUTPUT"`));
  assert.ok(jobs.base.includes('suffix: ${{ steps.scope.outputs.suffix }}'));
  assert.ok(jobs.tests.includes('NX_TEST_SUFFIX: ${{ needs.base.outputs.suffix }}'));
  assert.ok(jobs.tests.includes('if [ "$NX_TEST_SUFFIX" = :affected ]; then'));
});

test('the web shards run exactly the suite the package tests leave out, and only then', () => {
  const [affected, full] = jobs.tests.split('\n          else\n');
  assert.match(affected, /script-api-core test-ci\n[^\n]* test corepack yarn test:ci:affected$/);
  assert.match(full, /test corepack yarn test:ci '--filter=!tealstreet-next'\n/);
  assert.match(jobs['web-tests'], /^    if: \$\{\{ needs\.base\.outputs\.suffix == '' \}\}$/m);
  const shards = JSON.parse(jobs['web-tests'].match(/^        shard: (\[.*\])$/m)[1]);
  const count = Number(jobs['web-tests'].match(/yarn workspace tealstreet-next test-ci --shard=\$\{\{ matrix\.shard \}\}\/(\d+)\n/)[1]);
  assert.deepEqual(shards, Array.from({ length: count }, (_, index) => index + 1));
});

test('only the build job sees the variable Turbo declares for the build alone', () => {
  assert.doesNotMatch(workflow.slice(0, workflow.indexOf('\njobs:\n')), /DISABLE_SENTRY/);
  assert.doesNotMatch(candidate, /DISABLE_SENTRY/);
  for (const [name, job] of Object.entries(jobs)) assert.equal(/^      DISABLE_SENTRY_SOURCEMAP_UPLOAD: 'true'$/m.test(job), name === 'build', name);
});

test('the NX diagnostic consumer runs only after its TypeScript/Jotai dependencies are installed', () => {
  const install = jobs.static.indexOf("install: 'true'");
  const consumer = jobs.static.indexOf('scripts/sdk-diagnostic-observability.test.cjs');
  assert.ok(install >= 0 && consumer > install, 'diagnostic consumer requires the frozen NX install first');
});

test('the enforced-risk web parity step runs every ignored family against the NX checkout', () => {
  const start = workflow.indexOf('        id: enforced-risk-web\n');
  assert.ok(start >= 0, 'enforced-risk-web step is missing');
  const step = workflow.slice(start, workflow.indexOf('\n      - name:', start));
  // without --include-ignored only the roster test runs, and the step passes having checked no case
  assert.match(step, /cargo test --locked -p safe-cex-enforced-risk --test parity_web -- --include-ignored\n/);
  assert.ok(step.includes('ENFORCED_RISK_NX_ROOT: ${{ github.workspace }}/nx\n'));
  assert.ok(step.includes('working-directory: nx/sdk-rs\n'));
  assert.ok(jobs.risk.includes(step) && jobs.risk.includes("install: 'true'"));
  assert.doesNotMatch(step, /\bif:/);
  assert.match(step, /\n        run: node harness\/run-all-checks\.mjs$/);
});

test('native production Dockerfiles already have a cache-only PR build', () => {
  const image = readFileSync(join(__dirname, '../workflows/docker-native-server-pr.yml'), 'utf8');
  assert.match(image, /dockerfile: sdk-rs\/hosts\/server\/Dockerfile/);
  assert.match(image, /dockerfile: sdk-rs\/hosts\/candle-server\/Dockerfile/);
  assert.match(image, /--output type=cacheonly/);
  assert.doesNotMatch(image, /--push\b|--cache-to\b|: write\b/);
});

const modulePath = pathToFileURL(join(__dirname, '../scripts/nx-overlay.mjs')).href;
const config = `ROOT_SCAFFOLDING = glob(["**"], exclude = ["sdk-rs/**", "packages/**"])
TEALSTREET_SDK_FILES = glob(["mirrors/tealstreet-sdk/**", "sdk-rs/**", "packages/safe-cex/**"])
TEALSTREET_SDK_MIRROR_FILES = glob(["**"], exclude = ["packages/studies/**"])
`;
const git = (root, ...args) => execFileSync('git', args, { cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
const put = (root, path, value) => {
  const file = join(root, path);
  mkdirSync(join(file, '..'), { recursive: true });
  writeFileSync(file, value);
};
const commit = (root) => {
  git(root, 'add', '.');
  git(root, 'commit', '-qm', 'fixture');
  return git(root, 'rev-parse', 'HEAD');
};
function fixture(t) {
  const directory = mkdtempSync(join(tmpdir(), 'nx-integration-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const sdk = join(directory, 'sdk');
  const nx = join(directory, 'nx');
  for (const root of [sdk, nx]) {
    mkdirSync(root);
    git(root, 'init', '-q', '-b', 'master');
    git(root, 'config', 'user.name', 'fixture');
    git(root, 'config', 'user.email', 'fixture@example.invalid');
    git(root, 'config', 'commit.gpgsign', 'false');
    put(root, 'sdk-rs/value.txt', Array.from({ length: 40 }, (_, i) => `line ${i}`).join('\n') + '\n');
    put(root, 'packages/safe-cex/removed.txt', 'remove me\n');
    put(root, 'packages/safe-cex/run.sh', '#!/bin/sh\nexit 0\n');
    put(root, 'packages/safe-cex/data.bin', Buffer.from([0, 1, 2, 3]));
  }
  put(sdk, 'README.md', 'SDK base\n');
  put(nx, 'README.md', 'NX private root stays\n');
  put(nx, 'mirrors/tealstreet-sdk/README.md', 'SDK base\n');
  put(nx, 'mirrors/copy.bara.sky', config);
  put(nx, 'apps/web/caller.ts', 'NX-only caller\n');
  const base = commit(sdk);
  commit(nx);
  return { sdk, nx, base };
}

test('real Git overlay maps edits, deletion, binary and mode changes without replacing NX root', async (t) => {
  const { overlaySdk } = await import(modulePath);
  const f = fixture(t);
  put(f.sdk, 'README.md', 'SDK updated\n');
  put(f.sdk, 'sdk-rs/value.txt', 'updated\n');
  rmSync(join(f.sdk, 'packages/safe-cex/removed.txt'));
  put(f.sdk, 'packages/safe-cex/data.bin', Buffer.from([0, 4, 5, 6]));
  chmodSync(join(f.sdk, 'packages/safe-cex/run.sh'), 0o755);
  const head = commit(f.sdk);
  const result = overlaySdk({ ...f, head });
  assert.equal(result.sdkHead, head);
  assert.equal(result.changed, 5);
  assert.equal(readFileSync(join(f.nx, 'sdk-rs/value.txt'), 'utf8'), 'updated\n');
  assert.equal(readFileSync(join(f.nx, 'mirrors/tealstreet-sdk/README.md'), 'utf8'), 'SDK updated\n');
  assert.equal(readFileSync(join(f.nx, 'README.md'), 'utf8'), 'NX private root stays\n');
  assert.equal(readFileSync(join(f.nx, 'apps/web/caller.ts'), 'utf8'), 'NX-only caller\n');
  assert.equal(existsSync(join(f.nx, 'packages/safe-cex/removed.txt')), false);
  assert.deepEqual(readFileSync(join(f.nx, 'packages/safe-cex/data.bin')), Buffer.from([0, 4, 5, 6]));
  assert.match(git(f.nx, 'ls-tree', 'HEAD', 'packages/safe-cex/run.sh'), /^100755 /);
  assert.equal(git(f.nx, 'status', '--porcelain'), '');
});

test('three-way overlay preserves newer nonoverlapping NX edits to the same file', async (t) => {
  const { overlaySdk } = await import(modulePath);
  const f = fixture(t);
  const file = 'sdk-rs/value.txt';
  put(f.sdk, file, readFileSync(join(f.sdk, file), 'utf8').replace('line 1\n', 'SDK edit\n'));
  put(f.nx, file, readFileSync(join(f.nx, file), 'utf8').replace('line 35\n', 'new NX edit\n'));
  commit(f.nx);
  overlaySdk({ ...f, head: commit(f.sdk) });
  const actual = readFileSync(join(f.nx, file), 'utf8');
  assert.ok(actual.includes('SDK edit\n'));
  assert.ok(actual.includes('new NX edit\n'));
});

test('already-present SDK edits/deletions need no empty synthetic commit', async (t) => {
  const { overlaySdk } = await import(modulePath);
  const f = fixture(t);
  for (const root of [f.sdk, f.nx]) {
    put(root, 'sdk-rs/value.txt', 'already shared\n');
    rmSync(join(root, 'packages/safe-cex/removed.txt'));
  }
  const head = commit(f.sdk);
  const nxHead = commit(f.nx);
  const result = overlaySdk({ ...f, head });
  assert.equal(result.changed, 2);
  assert.equal(result.candidateSha, nxHead);
  assert.equal(git(f.nx, 'status', '--porcelain'), '');
});

test('literal unusual file names survive Git patch mapping', async (t) => {
  const { overlaySdk } = await import(modulePath);
  const f = fixture(t);
  const file = 'packages/safe-cex/space [x]*.txt';
  put(f.sdk, file, 'literal path\n');
  overlaySdk({ ...f, head: commit(f.sdk) });
  assert.equal(readFileSync(join(f.nx, file), 'utf8'), 'literal path\n');
});

test('conflicting SDK/NX edits refuse without a replacement fallback', async (t) => {
  const { overlaySdk } = await import(modulePath);
  const f = fixture(t);
  put(f.sdk, 'sdk-rs/value.txt', 'SDK changed the same line\n');
  put(f.nx, 'sdk-rs/value.txt', 'NX changed the same line\n');
  commit(f.nx);
  const old = git(f.nx, 'rev-parse', 'HEAD');
  assert.throws(() => overlaySdk({ ...f, head: commit(f.sdk) }), /git apply/);
  assert.equal(git(f.nx, 'rev-parse', 'HEAD'), old);
});

for (const [name, path] of [['uncovered', 'packages/new-package/input.txt'], ['excluded', 'packages/studies/input.txt']]) {
  test(`${name} SDK changes refuse rather than disappearing from the consumer check`, async (t) => {
    const { overlaySdk } = await import(modulePath);
    const f = fixture(t);
    put(f.sdk, path, 'new source\n');
    assert.throws(() => overlaySdk({ ...f, head: commit(f.sdk) }), /no NX destination|excluded from its mirror/);
  });
}

test('symlink changes and dirty NX checkouts cannot authorize an overlay', async (t) => {
  const { overlaySdk } = await import(modulePath);
  const f = fixture(t);
  symlinkSync('/outside', join(f.sdk, 'sdk-rs/link'));
  const head = commit(f.sdk);
  assert.throws(() => overlaySdk({ ...f, head }), /regular files/);
  put(f.nx, 'untracked.txt', 'dirty\n');
  assert.throws(() => overlaySdk({ ...f, head }), /dirty/);
});

test('unknown Copybara syntax refuses while literal exclusions are honored', async () => {
  const { pathSet } = await import(modulePath);
  assert.throws(() => pathSet('PATHS = glob(["packages/*"])', 'PATHS'), /Unsupported/);
  assert.throws(() => pathSet('PATHS = dynamic_paths()', 'PATHS'), /Unsupported/);
  const contains = pathSet('PATHS = glob(["**"], exclude=["private/**"])', 'PATHS');
  assert.equal(contains('sdk-rs/value.txt'), true);
  assert.equal(contains('private/secret.txt'), false);
});

test('private checkout credential is restricted to admission and the NX checkout step', () => {
  for (const name of NX_JOBS) assert.equal([...jobs[name].matchAll(/nx-key: \$\{\{ secrets\.NX_INTEGRATION_DEPLOY_KEY \}\}/g)].length, 1, name);
  assert.equal([...workflow.matchAll(/secrets\./g)].length, NX_JOBS.length);
  assert.equal([...candidate.matchAll(/inputs\.nx-key/g)].length, 2);
  const selection = candidate.match(/- name: Check out NX and select the baseline[\s\S]*?(?=\n    - )/)?.[0] ?? '';
  assert.match(selection, /NX_KEY: \$\{\{ inputs\.nx-key \}\}/);
  assert.ok(selection.includes(`trap 'rm -rf "$ssh_dir"' EXIT`));
  assert.ok(selection.indexOf('unset NX_KEY') > selection.indexOf('"$NX_KEY" > "$ssh_dir/key"'));
  assert.ok(selection.indexOf('unset NX_KEY') < selection.indexOf('node gate/'));
  assert.ok(selection.includes('-o StrictHostKeyChecking=yes -o UserKnownHostsFile=$ssh_dir/known_hosts'));
  assert.doesNotMatch(candidate.slice(candidate.indexOf(selection) + selection.length), /NX_KEY|nx-key|ssh_dir/);
  // Admission is the action's first step, so no job can reach the NX checkout past it.
  const admission = candidate.indexOf('id: admission');
  assert.ok(admission > 0 && admission < candidate.indexOf('uses: '));
  assert.ok(admission < candidate.indexOf(selection));
  assert.match(candidate, /SAME_REPO: \$\{\{ github\.event\.pull_request\.head\.repo\.full_name == github\.repository \}\}/);
  assert.match(candidate, /test "\$SAME_REPO" = true \|\| \{[^}]*exit 1; \}/);
  assert.match(candidate, /test -n "\$NX_KEY" \|\| \{[^}]*exit 1; \}/);
  for (const text of [workflow, candidate]) {
    assert.doesNotMatch(text, /NX_INTEGRATION_READ_TOKEN/);
    assert.doesNotMatch(text, /actions\/(?:prepare-yarn|install-yarn)/);
  }
  assert.match(candidate, /--cache-folder "\$RUNNER_TEMP\/nx-yarn"/);
  // One failed gate does not hide the other.
  for (const name of ['Typecheck', 'Lint']) {
    assert.match(jobs.static, new RegExp(`- name: ${name}\\n        id: \\w+\\n        if: \\$\\{\\{ !cancelled\\(\\) && steps\\.nx\\.outcome == 'success' \\}\\}`));
  }
});

test('the NX summary keeps its name, needs every part and is red for any wrong result or skip', () => {
  assert.match(jobs.nx, /^    name: NX \/ SDK PR callers$/m);
  assert.match(jobs.nx, /^    if: \$\{\{ always\(\) \}\}$/m);
  const needs = jobs.nx.match(/^    needs: \[(.*)\]$/m)[1].split(', ');
  assert.deepEqual([...needs, 'nx'].sort(), Object.keys(jobs).sort());
  // Step env is printed in the public log, so the summary is handed only what it reads.
  assert.doesNotMatch(jobs.nx, /toJSON\(needs\)/);
  const resultVar = (name) => `RESULT_${name.replace(/-/g, '_')}`;
  for (const name of needs) {
    assert.match(jobs.nx, new RegExp(`^          ${resultVar(name)}: \\$\\{\\{ needs\\.${name}\\.result \\}\\}$`, 'm'));
  }
  const script = jobs.nx.match(/        run: \|\n([\s\S]*)$/)[1].replace(/^          /gm, '');
  // One shell runs every combination: a process per case would take minutes.
  const cases = [];
  const add = (source, suffix, passes, change = {}) => {
    const parts = Object.fromEntries(needs.map((name) => [name, { result: 'success', outputs: {} }]));
    parts.base.outputs = { 'wasm-source': source, suffix };
    if (source !== 'shared') parts.wasm.result = 'skipped';
    if (suffix) parts['web-tests'].result = 'skipped';
    for (const [name, result] of Object.entries(change)) parts[name].result = result;
    cases.push({ passes, parts, label: `${source}|${suffix}|${JSON.stringify(change)}` });
  };
  for (const [source, suffix] of [['shared', ''], ['shared', ':affected'], ['private', ''], ['published', ':affected']]) {
    add(source, suffix, true);
    for (const name of needs) {
      const right = (name === 'wasm' && source !== 'shared') || (name === 'web-tests' && suffix) ? 'skipped' : 'success';
      for (const result of ['success', 'failure', 'cancelled', 'skipped']) add(source, suffix, result === right, { [name]: result });
    }
  }
  add('', '', false); // a base job that names no WASM source
  add('shared', ':other', false); // an unknown test scope
  const { spawnSync } = require('node:child_process');
  for (const { passes, parts, label } of cases) {
    const out = spawnSync('bash', ['-e', '-o', 'pipefail', '-c', script], { encoding: 'utf8', env: {
      ...process.env,
      SOURCE: parts.base.outputs['wasm-source'],
      SUFFIX: parts.base.outputs.suffix,
      ...Object.fromEntries(needs.map((name) => [resultVar(name), parts[name].result])),
    } });
    assert.equal(out.status === 0, passes, `${label}\n${out.stdout}${out.stderr}`);
  }
});

test('the build waits for the shared WASM, and runs without it only when none was to be shared', () => {
  assert.match(jobs.build, /needs\.base\.result == 'success' && \(needs\.wasm\.result == 'success' \|\|\n      \(needs\.wasm\.result == 'skipped' && needs\.base\.outputs\.wasm-source != 'shared'\)\)/);
  const groups = JSON.parse(jobs.wasm.match(/^        index: (\[.*\])$/m)[1]);
  assert.match(readFileSync(join(__dirname, '../scripts/nx-wasm.mjs'), 'utf8'), new RegExp(`GROUPS = ${groups.length};`));
  assert.deepEqual(groups, groups.map((_, index) => index));
});

test('required ci cannot accept a failed, skipped or cancelled PR consumer gate', () => {
  assert.match(caller, /ci:\n    name: ci\n    needs: \[checks, nx-integration\]\n    if: \$\{\{ always\(\) \}\}/);
  const body = caller.match(/name: Require SDK and NX caller gates[\s\S]*?        run: \|\n([\s\S]*?)(?=\n\n)/)?.[1];
  assert.ok(body);
  const script = body.replace(/^          /gm, '');
  for (const event of ['pull_request', 'push', 'workflow_dispatch']) {
    for (const result of ['success', 'failure', 'skipped', 'cancelled']) {
      for (const checks of ['success', 'failure', 'skipped', 'cancelled']) {
        const { spawnSync } = require('node:child_process');
        const out = spawnSync('bash', ['-e', '-c', script], { env: { ...process.env, CI_EVENT: event, NX_RESULT: result, CHECKS_RESULT: checks } });
        assert.equal(out.status === 0, checks === 'success' && (event === 'pull_request' ? result === 'success' : result === 'skipped'), `${event}/${result}/${checks}`);
      }
    }
  }
});

function wasmFixture(t, { fingerprint = 'published', families = ['alpha'], failBuild = false } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'nx-build-boundary-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const input = { fingerprint, files: 1, toolchain: { wasmBindgen: '0.2.129', wasmOpt: 'required', profile: 'release', target: 'wasm32-unknown-unknown' } };
  put(root, 'input.json', JSON.stringify(input));
  put(root, 'scripts/rust-beta-wasm.pin.json', JSON.stringify({ status: 'published', inputs: { ...input, fingerprint: 'published' }, families: { alpha: {} } }));
  put(root, 'sdk-rs/hosts/wasm/js/beta-venues.mjs', `export const betaVenueFamilies = ${JSON.stringify(families)};`);
  put(root, 'sdk-rs/harness/beta-wasm-inputs.mjs', `import {readFileSync} from 'node:fs'; export const betaWasmInputs = root => JSON.parse(readFileSync(root+'/input.json'));`);
  put(root, 'scripts/fetch-rust-beta-wasm.mjs', `
    import {mkdirSync,writeFileSync} from 'node:fs';
    export function validatePin(pin,families,inputs) {
      if (pin.status !== 'published' || pin.inputs.fingerprint !== inputs.fingerprint ||
        Object.keys(pin.families).sort().join() !== [...families].sort().join()) throw Error('strict pin refusal');
    }
    export async function installBetaWasm({root,pin,families,inputs}) {
      validatePin(pin,families,inputs);
      for(const family of families){const dir=root+'/sdk-rs/hosts/wasm/pkg/web/'+family;mkdirSync(dir,{recursive:true});writeFileSync(dir+'/safe_cex_wasm_bg.wasm','fixture');writeFileSync(dir+'/safe_cex_wasm.js','fixture');}
    }
  `);
  put(root, 'scripts/build-rust-beta-wasm.mjs', failBuild ? 'process.exit(23)' : `
    import {mkdirSync,writeFileSync} from 'node:fs';
    for(const family of ${JSON.stringify(families)}){const dir='sdk-rs/hosts/wasm/pkg/web/'+family;mkdirSync(dir,{recursive:true});writeFileSync(dir+'/safe_cex_wasm_bg.wasm','candidate');writeFileSync(dir+'/safe_cex_wasm.js','candidate');}
  `);
  put(root, 'mirrors/tealstreet-sdk/.github/workflows/rust.yml', 'WASM_BINDGEN_VERSION: 0.2.129\n');
  put(root, 'apps/web/package.json', JSON.stringify({ scripts: { prebuild: 'exit 73', build: 'printf built > build-proof.txt' } }));
  return { root, receipt: join(root, 'receipt.json') };
}

test('published preparation stays strict; the exact build body runs without the release lifecycle', async (t) => {
  const { prepareWasm, buildNx } = await import(pathToFileURL(join(__dirname, '../scripts/nx-integration.mjs')).href);
  const { root, receipt } = wasmFixture(t);
  const prepared = await prepareWasm(root, receipt, root);
  assert.equal(prepared.mode, 'published');
  put(root, 'tools/corepack', '#!/bin/sh\n[ "$1" = yarn ] && [ "$2" = exec ] && [ "$3" = -- ] || exit 91\nshift 3\nexec "$@"\n');
  chmodSync(join(root, 'tools/corepack'), 0o755);
  const oldPath = process.env.PATH;
  process.env.PATH = `${join(root, 'tools')}:${oldPath}`;
  t.after(() => { process.env.PATH = oldPath; });
  await buildNx(root, receipt, root);
  assert.equal(readFileSync(join(root, 'apps/web/build-proof.txt'), 'utf8'), 'built');
  put(root, 'sdk-rs/hosts/wasm/pkg/web/alpha/safe_cex_wasm.js', 'changed');
  await assert.rejects(buildNx(root, receipt, root), /inputs\/assets changed/);
  put(root, 'sdk-rs/hosts/wasm/pkg/web/alpha/safe_cex_wasm.js', 'fixture');
  const manifest = JSON.parse(readFileSync(join(root, 'apps/web/package.json')));
  manifest.scripts.build = 'exit 1';
  put(root, 'apps/web/package.json', JSON.stringify(manifest));
  await assert.rejects(buildNx(root, receipt, root), /build script changed/);
});

test('changed inputs build fresh families, including a new roster, without rewriting a published pin', async (t) => {
  const { prepareWasm } = await import(pathToFileURL(join(__dirname, '../scripts/nx-integration.mjs')).href);
  const { root, receipt } = wasmFixture(t, { fingerprint: 'candidate', families: ['beta'] });
  const before = readFileSync(join(root, 'scripts/rust-beta-wasm.pin.json'));
  assert.equal((await prepareWasm(root, receipt, root)).mode, 'candidate');
  assert.deepEqual(readFileSync(join(root, 'scripts/rust-beta-wasm.pin.json')), before);
  assert.equal(readFileSync(join(root, 'sdk-rs/hosts/wasm/pkg/web/beta/safe_cex_wasm_bg.wasm'), 'utf8'), 'candidate');
});

test('candidate builder failure cannot produce a prepared receipt', async (t) => {
  const { prepareWasm } = await import(pathToFileURL(join(__dirname, '../scripts/nx-integration.mjs')).href);
  const { root, receipt } = wasmFixture(t, { fingerprint: 'candidate', failBuild: true });
  await assert.rejects(prepareWasm(root, receipt, root), /candidate-wasm failed \(23\)/);
  assert.equal(existsSync(receipt), false);
});

test('matching-input roster mismatch and malformed publication both refuse, rather than selecting fresh build', async (t) => {
  const { planWasm } = await import(pathToFileURL(join(__dirname, '../scripts/nx-integration.mjs')).href);
  const a = wasmFixture(t, { families: ['beta'] });
  await assert.rejects(planWasm(a.root), /strict pin refusal/);
  const b = wasmFixture(t, { fingerprint: 'candidate' });
  const pin = JSON.parse(readFileSync(join(b.root, 'scripts/rust-beta-wasm.pin.json')));
  pin.status = 'pending';
  put(b.root, 'scripts/rust-beta-wasm.pin.json', JSON.stringify(pin));
  await assert.rejects(planWasm(b.root), /strict pin refusal/);
});

test('private command output is withheld while a nonzero child stays a failure', async (t) => {
  const { runNxCommand } = await import(pathToFileURL(join(__dirname, '../scripts/nx-command.mjs')).href);
  const directory = mkdtempSync(join(tmpdir(), 'nx-command-output-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  assert.throws(() => runNxCommand(directory, 'test', process.execPath,
    ['-e', 'console.error("PRIVATE_FIXTURE_OUTPUT");process.exit(17)'], directory), /test failed \(17\)/);
  assert.match(readFileSync(join(directory, 'nx-test.log'), 'utf8'), /PRIVATE_FIXTURE_OUTPUT/);
  assert.equal(require('node:fs').statSync(join(directory, 'nx-test.log')).mode & 0o777, 0o600);
});

test('a failing NX run names its failing tests and withholds their messages', async (t) => {
  const { runNxCommand } = await import(pathToFileURL(join(__dirname, '../scripts/nx-command.mjs')).href);
  const directory = mkdtempSync(join(tmpdir(), 'nx-command-ids-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const output = [
    'web:test-ci:  \x1b[31mFAIL\x1b[39m  src/a.test.ts > suite > keeps order 12ms',
    'web:test-ci: AssertionError: PRIVATE_EXPECTED',
    'web:test-ci:  FAIL  src/b.test.ts [ src/b.test.ts ]',
    'web:test-ci:  FAIL  src/a.test.ts > suite > keeps order',
    'not ok 2 - pin refuses tampering',
  ].join('\n');
  const errors = [];
  t.mock.method(console, 'error', (line) => errors.push(line));
  assert.throws(() => runNxCommand(directory, 'test', process.execPath,
    ['-e', `console.log(${JSON.stringify(output)});process.exit(1)`], directory), /test failed \(1\)/);
  assert.deepEqual(errors, [
    'NX test diagnosis: consumer break',
    'NX test failing: src/a.test.ts > suite > keeps order',
    'NX test failing: src/b.test.ts',
    'NX test failing: pin refuses tampering',
  ]);
});

test('gate scripts and actions run from the workflow merge ref, not the PR head checkout', () => {
  // A PR branch cut before these existed has none at its head.
  for (const name of [...NX_JOBS, 'wasm']) {
    assert.match(jobs[name], /ref: \$\{\{ github\.sha \}\}\n          path: gate\n          sparse-checkout: \|\n            \.github\/scripts\n            \.github\/actions\n          persist-credentials: false/, name);
  }
  const invocations = [...`${workflow}${candidate}`.matchAll(/node (\S*)\.github\/scripts\//g)].map((match) => match[1]);
  assert.ok(invocations.length >= 8, `found ${invocations.length} gate script invocations`);
  assert.deepEqual([...new Set(invocations)], ['gate/']);
  assert.deepEqual([...new Set([...workflow.matchAll(/uses: (\.\S*)/g)].map((match) => match[1]))], ['./gate/.github/actions/nx-candidate']);
});

const baseModulePath = pathToFileURL(join(__dirname, '../scripts/nx-base.mjs')).href;
const caps = (bitget) => `{\n  "bitget": ${bitget},\n  "bybit": 100\n}\n`;
// NX master carries an older SDK; the staged import carries SDK `revision`, which raised a cap.
function baseFixture(t, { label = (revision) => `SdkMirror-RevId: ${revision}` } = {}) {
  const f = fixture(t);
  put(f.sdk, 'sdk-rs/harness/wasm-caps.json', caps(100));
  put(f.nx, 'sdk-rs/harness/wasm-caps.json', caps(100));
  const old = commit(f.sdk);
  const master = commit(f.nx);
  put(f.sdk, 'sdk-rs/harness/wasm-caps.json', caps(120));
  const revision = commit(f.sdk);
  git(f.nx, 'checkout', '-qb', 'ready');
  put(f.nx, 'sdk-rs/harness/wasm-caps.json', caps(120));
  git(f.nx, 'add', '.');
  git(f.nx, 'commit', '-qm', `Import SDK\n\n${label(revision)}`);
  const ready = git(f.nx, 'rev-parse', 'HEAD');
  git(f.nx, 'update-ref', 'refs/remotes/origin/copybara/sdk-import-ready', ready);
  git(f.nx, 'checkout', '-q', 'master');
  git(f.nx, 'branch', '-qD', 'ready');
  return { ...f, old, revision, master, ready, prBase: revision };
}
const capsOnlyPr = (f) => {
  put(f.sdk, 'sdk-rs/harness/wasm-caps.json', caps(130));
  return commit(f.sdk);
};

test('a staged import that contains NX master is the base, and a caps-only PR applies onto it', async (t) => {
  const { selectNxBase } = await import(baseModulePath);
  const { overlaySdk } = await import(modulePath);
  const f = baseFixture(t);
  const head = capsOnlyPr(f);
  const base = selectNxBase(f);
  assert.deepEqual([base.kind, base.nxSha, base.sdkBase], ['import-ready', f.ready, f.revision]);
  assert.equal(git(f.nx, 'rev-parse', 'HEAD'), f.ready);
  overlaySdk({ sdk: f.sdk, nx: f.nx, base: base.sdkBase, head });
  assert.equal(readFileSync(join(f.nx, 'sdk-rs/harness/wasm-caps.json'), 'utf8'), caps(130));
});

test('the same caps-only PR still refuses on lagging NX master: the deadlock this base removes', async (t) => {
  const { overlaySdk } = await import(modulePath);
  const f = baseFixture(t);
  assert.throws(() => overlaySdk({ sdk: f.sdk, nx: f.nx, base: f.prBase, head: capsOnlyPr(f) }), /git apply/);
});

test('NX master advances merge into the staged import when they do not conflict', async (t) => {
  const { selectNxBase } = await import(baseModulePath);
  const { overlaySdk } = await import(modulePath);
  const f = baseFixture(t);
  put(f.nx, 'apps/web/caller.ts', 'newer NX caller\n');
  const master = commit(f.nx);
  const head = capsOnlyPr(f);
  const base = selectNxBase(f);
  assert.equal(base.kind, 'import-ready+master');
  assert.equal(base.sdkBase, f.revision);
  assert.equal(git(f.nx, 'rev-parse', 'HEAD'), base.nxSha);
  assert.equal(git(f.nx, 'rev-parse', 'HEAD^1'), f.ready);
  assert.equal(git(f.nx, 'rev-parse', 'HEAD^2'), master);
  assert.equal(readFileSync(join(f.nx, 'apps/web/caller.ts'), 'utf8'), 'newer NX caller\n');
  assert.equal(git(f.nx, 'status', '--porcelain'), '');
  overlaySdk({ sdk: f.sdk, nx: f.nx, base: base.sdkBase, head });
  assert.equal(readFileSync(join(f.nx, 'sdk-rs/harness/wasm-caps.json'), 'utf8'), caps(130));
});

test('a staged import conflicting with NX master falls back to master and the PR base', async (t) => {
  const { selectNxBase } = await import(baseModulePath);
  const f = baseFixture(t);
  put(f.nx, 'sdk-rs/harness/wasm-caps.json', caps(110));
  const master = commit(f.nx);
  const base = selectNxBase(f);
  assert.deepEqual([base.kind, base.nxSha, base.sdkBase], ['master', master, f.prBase]);
  assert.match(base.reason, /conflicts with NX master/);
  assert.equal(git(f.nx, 'rev-parse', 'HEAD'), master);
  assert.equal(git(f.nx, 'status', '--porcelain'), '');
});

for (const [name, label, reason] of [
  ['missing', () => 'No label here', /has no SdkMirror-RevId/],
  ['ambiguous', (revision) => `SdkMirror-RevId: ${revision}\nSdkMirror-RevId: ${'a'.repeat(40)}`, /ambiguous or malformed/],
  ['malformed', () => 'SdkMirror-RevId: not-a-sha', /ambiguous or malformed/],
  ['off-base', () => `SdkMirror-RevId: ${'b'.repeat(40)}`, /not on the PR base/],
]) {
  test(`a staged import whose SdkMirror-RevId is ${name} falls back to NX master and the PR base`, async (t) => {
    const { selectNxBase } = await import(baseModulePath);
    const f = baseFixture(t, { label });
    const base = selectNxBase(f);
    assert.deepEqual([base.kind, base.nxSha, base.sdkBase], ['master', f.master, f.prBase]);
    assert.match(base.reason, reason);
    assert.equal(git(f.nx, 'rev-parse', 'HEAD'), f.master);
  });
}

test('no staged branch, or one already admitted, keeps NX master', async (t) => {
  const { selectNxBase } = await import(baseModulePath);
  const f = baseFixture(t);
  git(f.nx, 'merge', '-q', '--ff-only', f.ready);
  assert.match(selectNxBase(f).reason, /already on NX master/);
  git(f.nx, 'update-ref', '-d', 'refs/remotes/origin/copybara/sdk-import-ready');
  const base = selectNxBase(f);
  assert.deepEqual([base.kind, base.nxSha, base.sdkBase], ['master', f.ready, f.prBase]);
  assert.match(base.reason, /no staged SDK import branch/);
  assert.throws(() => selectNxBase({ ...f, prBase: 'master' }), /immutable full SDK base SHA/);
});

test('a known SDK revision that is not on the PR base falls back to NX master', async (t) => {
  const { selectNxBase } = await import(baseModulePath);
  const f = baseFixture(t);
  const base = selectNxBase({ ...f, prBase: f.old });
  assert.deepEqual([base.kind, base.nxSha, base.sdkBase], ['master', f.master, f.old]);
  assert.match(base.reason, /not on the PR base/);
});

test('Git errors in ref and ancestry checks fail closed instead of falling back', async (t) => {
  const { selectNxBase } = await import(baseModulePath);
  const f = baseFixture(t);
  assert.throws(() => selectNxBase({ ...f, prBase: 'c'.repeat(40) }), /git merge-base failed/);
  writeFileSync(join(f.nx, '.git/refs/remotes/origin/copybara/sdk-import-ready'), `${'d'.repeat(40)}\n`);
  assert.throws(() => selectNxBase(f), /git show-ref failed/);
  assert.equal(git(f.nx, 'rev-parse', 'HEAD'), f.master);
});

const commandModulePath = pathToFileURL(join(__dirname, '../scripts/nx-command.mjs')).href;
const withSummary = (t, summary) => {
  const previous = process.env.GITHUB_STEP_SUMMARY;
  process.env.GITHUB_STEP_SUMMARY = summary;
  t.after(() => { if (previous === undefined) delete process.env.GITHUB_STEP_SUMMARY; else process.env.GITHUB_STEP_SUMMARY = previous; });
};

test('typecheck, lint and turbo failures name packages, paths, codes and rules, never messages', async () => {
  const { diagnoseOutput, classifyFailure } = await import(commandModulePath);
  const output = [
    'tealstreet-next:typecheck: src/order/amend.ts(12,3): error TS2322: Type PRIVATE_TYPE is not assignable.',
    '@tealstreet/ui:typecheck: src/Button.tsx:4:9 - error TS2307: Cannot find module PRIVATE_MODULE.',
    'tealstreet-next:lint: /runner/nx/apps/web/src/a.tsx',
    'tealstreet-next:lint:   7:2  error  PRIVATE_IDENTIFIER is unused  @typescript-eslint/no-unused-vars',
    'tealstreet-next:lint:   9:1  warning  PRIVATE_WARNING  no-console',
    'tealstreet-next#typecheck: command (/runner/nx/apps/web) /usr/bin/yarn run typecheck exited (2)',
    ' Tasks:    3 successful, 5 total',
    'Failed:    tealstreet-next#typecheck, @tealstreet/ui#typecheck',
  ].join('\n');
  const diagnosis = diagnoseOutput(output, '/runner/nx');
  assert.deepEqual(diagnosis, {
    tests: [],
    packages: ['tealstreet-next#typecheck', '@tealstreet/ui#typecheck'],
    typeErrors: ['tealstreet-next src/order/amend.ts:12:3 TS2322', '@tealstreet/ui src/Button.tsx:4:9 TS2307'],
    lint: ['apps/web/src/a.tsx @typescript-eslint/no-unused-vars'],
    infra: [],
  });
  assert.doesNotMatch(JSON.stringify(diagnosis), /PRIVATE/);
  assert.equal(classifyFailure({ status: 2 }, diagnosis), 'consumer break');
});

test('infra failures are named by signature or exit, and unknown failures say so', async () => {
  const { diagnoseOutput, classifyFailure } = await import(commandModulePath);
  const network = diagnoseOutput('error An unexpected error occurred: "https://registry.yarnpkg.com/x: ETIMEDOUT PRIVATE".');
  assert.deepEqual(network.infra, ['network']);
  assert.equal(classifyFailure({ status: 1 }, network), 'infra failure (network)');
  const nothing = diagnoseOutput('PRIVATE_OUTPUT');
  assert.equal(classifyFailure({ status: null, signal: 'SIGKILL' }, nothing), 'infra failure (killed by SIGKILL)');
  assert.equal(classifyFailure({ status: 137 }, nothing), 'infra failure (killed, exit 137)');
  assert.equal(classifyFailure({ error: { code: 'ENOENT' } }, nothing), 'infra failure (could not start: ENOENT)');
  assert.match(classifyFailure({ status: 1 }, nothing), /^unclassified/);
  // A test that prints a network error is still a consumer break.
  const test = diagnoseOutput('web:test-ci: ECONNREFUSED PRIVATE\nweb:test-ci:  FAIL  src/net.test.ts > reconnects');
  assert.equal(classifyFailure({ status: 1 }, test), 'consumer break');
});

test('a failing NX command writes its diagnosis to the job summary without private output', async (t) => {
  const { runNxCommand } = await import(commandModulePath);
  const directory = mkdtempSync(join(tmpdir(), 'nx-command-summary-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const summary = join(directory, 'summary.md');
  withSummary(t, summary);
  t.mock.method(console, 'error', () => {});
  const output = 'web:test-ci:  FAIL  src/a.test.ts > keeps `order`\nweb:test-ci: AssertionError: PRIVATE_EXPECTED\nFailed:    web#test-ci';
  assert.throws(() => runNxCommand(directory, 'test', process.execPath,
    ['-e', `console.log(${JSON.stringify(output)});process.exit(1)`], directory), /test failed \(1\)/);
  assert.equal(readFileSync(summary, 'utf8'),
    "### NX `test` failed: consumer break\n\n- failing package `web#test-ci`\n- failing `src/a.test.ts > keeps 'order'`\n\n");
});

// The PR branched before SDK master changed `sdk-rs/value.txt`, and NX imported that change.
function lagFixture(t, { nxEdit = false, prFiles = {} } = {}) {
  const f = fixture(t);
  const file = 'sdk-rs/value.txt';
  const edit = (root, value) => put(root, file, readFileSync(join(root, file), 'utf8').replace('line 1\n', `${value}\n`));
  git(f.sdk, 'checkout', '-qb', 'pr');
  edit(f.sdk, 'PR edit');
  for (const [path, value] of Object.entries(prFiles)) put(f.sdk, path, value);
  const head = commit(f.sdk);
  git(f.sdk, 'checkout', '-q', 'master');
  let imported = f.base;
  if (!nxEdit) {
    edit(f.sdk, 'SDK master edit');
    imported = commit(f.sdk);
    edit(f.nx, 'SDK master edit');
  }
  git(f.nx, 'add', '.');
  git(f.nx, 'commit', '-q', '--allow-empty', '-m', `Import SDK\n\nSdkMirror-RevId: ${imported}`);
  if (nxEdit) {
    edit(f.nx, 'NX-only edit');
    commit(f.nx);
  }
  git(f.sdk, 'checkout', '-q', 'pr');
  return { ...f, head, imported };
}

test('an overlay conflict from a stale PR base names the file, the NX import and the SDK commit', async (t) => {
  const f = lagFixture(t, { prFiles: { 'sdk-rs/clean.txt': 'applies cleanly\n' } });
  const directory = mkdtempSync(join(tmpdir(), 'nx-overlay-summary-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const summary = join(directory, 'summary.md');
  const run = require('node:child_process').spawnSync(process.execPath,
    [join(__dirname, '../scripts/nx-overlay.mjs'), f.sdk, f.nx, f.base, f.head],
    { encoding: 'utf8', env: { ...process.env, GITHUB_STEP_SUMMARY: summary } });
  assert.equal(run.status, 1);
  const short = (sha) => sha.slice(0, 12);
  const lines = [
    `NX overlay conflict: 1 file(s) do not apply onto NX baseline ${short(git(f.nx, 'rev-parse', 'HEAD'))}`,
    `NX baseline carries SDK import ${short(f.imported)}; this PR's delta starts at SDK ${short(f.base)} (head ${short(f.head)})`,
    'the PR base lacks 1 SDK commit(s) NX already has: merge SDK master into the PR',
    `conflicted file sdk-rs/value.txt: changed on SDK master after the PR base by ${git(f.sdk, 'rev-parse', '--short', f.imported)}`,
  ];
  assert.equal(run.stderr, lines.map((line) => `${line}\n`).join(''));
  const markdown = lines.slice(1).map((line) => line.replace('file sdk-rs/value.txt', 'file `sdk-rs/value.txt`'));
  assert.equal(readFileSync(summary, 'utf8'), `### ${lines[0]}\n\n${markdown.map((line) => `- ${line}\n`).join('')}\n`);
});

test('a conflicted path cannot start a workflow command or inject Markdown', async () => {
  const { conflictLines, markdownCode } = await import(modulePath);
  const conflict = { nxSha: 'a'.repeat(40), nxImport: null, missingImport: null, sdkBase: 'b'.repeat(40), sdkHead: 'c'.repeat(40),
    files: [{ path: 'sdk-rs/a\n::warning::x`[y](z).txt', prBehind: [], nxBehind: [], nxEdited: null }] };
  for (const line of [...conflictLines(conflict), ...conflictLines(conflict, markdownCode)]) assert.doesNotMatch(line, /\n/);
  assert.equal(conflictLines(conflict).at(-1), 'conflicted file "sdk-rs/a\\n::warning::x`[y](z).txt"');
  assert.equal(conflictLines(conflict, markdownCode).at(-1), 'conflicted file `"sdk-rs/a\\n::warning::x\'[y](z).txt"`');
});

test('no public line can carry a legacy ##[ or line-start :: workflow command', async () => {
  const { publicLine } = await import(commandModulePath);
  assert.equal(publicLine('conflicted file sdk-rs/##[warning]x.txt ##[group]y'), 'conflicted file sdk-rs/# #[warning]x.txt # #[group]y');
  assert.equal(publicLine('::error::x'), ': :error::x');
  assert.equal(publicLine(' \t::warning::x'), ' \t: :warning::x');
  // The runner also breaks lines on CR, and .NET trims U+0085 before `::`.
  assert.equal(publicLine('a\r::warning::x'), 'a\\u000d::warning::x');
  assert.equal(publicLine('a\n\u0085::warning::x'), 'a\\u000a\\u0085::warning::x');
  for (const script of ['nx-command.mjs', 'nx-overlay.mjs', 'nx-base.mjs', 'nx-wasm.mjs']) {
    const source = readFileSync(join(__dirname, '../scripts', script), 'utf8');
    for (const [call] of source.matchAll(/console\.error\([^\n]*/g)) {
      assert.ok(/publicLine\(|console\.error\(error\.message\)/.test(call), `${script}: ${call}`);
    }
  }
});

test('Git refusal records name C-quoted paths; with no named path the files are only patch candidates', async (t) => {
  const { describeConflict, conflictLines } = await import(modulePath);
  const f = lagFixture(t);
  const odd = 'sdk-rs/a"b.txt';
  const args = { sdk: f.sdk, nx: f.nx, nxSha: git(f.nx, 'rev-parse', 'HEAD'), ancestor: f.base, head: f.head, prefix: '',
    files: ['sdk-rs/value.txt', odd] };
  const named = describeConflict({ ...args, stderr: 'error: patch failed: "sdk-rs/a\\"b.txt":3\nerror: "sdk-rs/a\\"b.txt": patch does not apply\n' });
  assert.deepEqual([named.identified, named.files.map((file) => file.path)], [true, [odd]]);
  // Refusal text quoted inside another record's filename cannot name a clean file.
  const embedded = describeConflict({ ...args, stderr: 'error: patch failed: "x\\nerror: patch failed: sdk-rs/value.txt:1":3\n' });
  assert.equal(embedded.identified, false);
  // Git prints some paths raw: a path with a line break could forge a whole record line.
  const forged = describeConflict({ ...args, files: ['sdk-rs/value.txt', 'sdk-rs/a\nerror: sdk-rs/value.txt: does not exist in index\nz.txt'],
    stderr: 'error: sdk-rs/a\nerror: sdk-rs/value.txt: does not exist in index\nz.txt: does not exist in index\n' });
  assert.equal(forged.identified, false);
  const unnamed = describeConflict({ ...args, stderr: 'error: something unrecognised\n' });
  assert.deepEqual([unnamed.identified, unnamed.files.length], [false, 2]);
  const lines = conflictLines(unnamed);
  assert.match(lines[0], /^NX overlay conflict: Git named no path; 2 file\(s\) were in the refused patch/);
  assert.ok(lines.slice(-2).every((line) => line.startsWith('patch file ')));
});

test('an infra signature outranks a bare failed Turbo task, and ESLint files are tracked per task', async () => {
  const { diagnoseOutput, classifyFailure } = await import(commandModulePath);
  const oom = diagnoseOutput('web:build: FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory\nFailed:    web#build');
  assert.equal(classifyFailure({ status: 1 }, oom), 'infra failure (out of memory)');
  assert.deepEqual(oom.packages, ['web#build']);
  const lint = diagnoseOutput([
    'web:lint: /runner/nx/apps/web/a.ts',
    'ui:lint: /runner/nx/packages/ui/b.ts',
    'web:lint:   1:2  error  unused  no-unused-vars',
    '/runner/nx/c.ts',
    '  3:4  error  bad  eqeqeq',
  ].join('\n'), '/runner/nx');
  assert.deepEqual(lint.lint, ['apps/web/a.ts no-unused-vars', 'c.ts eqeqeq']);
});

test('an overlay conflict with an NX-side edit says so, and a missing import trailer is named', async (t) => {
  const { overlaySdk, conflictLines } = await import(modulePath);
  const f = lagFixture(t, { nxEdit: true });
  const error = (() => { try { overlaySdk({ ...f, head: f.head }); } catch (caught) { return caught; } })();
  const lines = conflictLines(error.conflict);
  assert.equal(lines.at(-1), 'conflicted file sdk-rs/value.txt: NX copy differs from the SDK at its import (NX-side edit)');
  assert.ok(!lines.some((line) => /merge SDK master|import lag/.test(line)));
  assert.match(conflictLines({ ...error.conflict, nxImport: null, missingImport: null, files: [] })[1], /no SdkMirror-RevId import trailer/);
});

test('steps are passed only the values they use, never a whole context object', () => {
  // Bare, through toJSON, or by a wildcard: each hands over more than the step reads.
  const passesWhole = (text) => [...text.matchAll(/\$\{\{.*?\}\}/gs)].map((match) => match[0]).filter((expression) => {
    if (/toJSON/i.test(expression)) return true;
    const names = expression.replace(/'[^']*'/g, '').match(/[A-Za-z_][\w-]*(?:\.[\w*-]+|\[[^\]]*\])*/g) ?? [];
    return names.some((name) => /\.\*/.test(name) || /^(?:github|secrets|steps|needs|inputs|env|matrix|runner)$/.test(name) ||
      /^(?:steps|needs)\.[\w-]+(?:\.outputs)?$/.test(name));
  });
  for (const text of [workflow, candidate]) assert.deepEqual(passesWhole(text), []);
  for (const bad of ['toJSON(needs)', 'toJson(steps)', 'toJSON(github)', 'toJSON(needs.base.outputs)', 'needs', 'steps.nx.outputs', "join(needs.*.result, ',')"]) {
    assert.equal(passesWhole(`X: \${{ ${bad} }}`).length, 1, bad);
  }
  for (const good of ['needs.base.result', "needs.base.outputs['wasm-source']", 'steps.nx.outputs.sha', 'fromJSON(needs.base.outputs.wasm-groups)[matrix.index]', "hashFiles('sdk/yarn.lock')"]) {
    assert.deepEqual(passesWhole(`X: \${{ ${good} }}`), [], good);
  }
});

test('each job names its failed steps and their kind, including how far the NX checkout came', (t) => {
  for (const name of NX_JOBS) {
    const summary = jobs[name].match(/name: Summarize the NX caller failure\n        if: \$\{\{ failure\(\) \}\}\n        env:\n          STEPS: \|\n((?:            .*\n)+)        run: node gate\/\.github\/scripts\/nx-failed-steps\.mjs\n/);
    assert.ok(summary, name);
    const ids = [...jobs[name].matchAll(/^(?:      - |        )id: ([\w-]+)$/gm)].map((match) => match[1]);
    assert.equal(summary[1], ids.map((id) => `            ${id}=\${{ steps.${id}.outcome }}\n`).join(''), `${name} must name each step`);
    for (const step of jobs[name].split(/\n      - /).slice(1)) {
      // The shared Git limit step runs no NX code; checkout-limit.test.cjs covers it.
      if (!/^(?:name: Summarize|[&*]git-limit(?:\n|$))/.test(step)) assert.match(step, /(?:^|\n        )id: [\w-]+(?:\n|$)/, `${name} has a step without an id`);
    }
  }
  const directory = mkdtempSync(join(tmpdir(), 'nx-final-summary-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const run = (stage, steps) => {
    const summary = join(directory, `summary-${stage}.md`);
    if (stage) writeFileSync(join(directory, 'nx-stage'), `${stage}\n`);
    const out = require('node:child_process').spawnSync(process.execPath, [join(__dirname, '../scripts/nx-failed-steps.mjs')],
      { encoding: 'utf8', env: { ...process.env, RUNNER_TEMP: directory, STEPS: Object.entries(steps).map(([id, { outcome }]) => `${id}=${outcome}\n`).join(''), GITHUB_STEP_SUMMARY: summary } });
    assert.equal(out.status, 0, out.stderr);
    assert.ok(readFileSync(summary, 'utf8').startsWith('- failed step `'));
    return out.stdout;
  };
  const failure = { outcome: 'failure' };
  const infra = 'infra: runner setup, checkout or NX baseline selection failed';
  assert.equal(run('', { nx: failure }), `NX failed step nx (checkout): ${infra}\n`);
  assert.equal(run('checkout', { nx: failure, test: { outcome: 'skipped' }, gate: { outcome: 'success' } }), `NX failed step nx (checkout): ${infra}\n`);
  assert.match(run('admission', { nx: failure }), /configuration: not a maintainer branch/);
  assert.match(run('overlay', { nx: failure }), /overlay refused/);
  assert.match(run('tree', { nx: failure }), /did not rebuild the NX candidate/);
  assert.equal(run('install', { nx: failure }), 'NX failed step nx (install): NX step failed: see its diagnosis above\n');
  assert.equal(run('types', { nx: { outcome: 'success' }, test: failure, 'wasm-tools': failure }),
    `NX failed step test: NX step failed: see its diagnosis above\nNX failed step wasm-tools: ${infra}\n`);
  for (const stage of ['admission', 'checkout', 'overlay', 'tree', 'install', 'types']) {
    assert.ok(candidate.includes(`echo ${stage} > "$RUNNER_TEMP/nx-stage"`), stage);
  }
});

test('NX is checked out with only the two refs, and later jobs get the base job\'s tree after both branches move', async (t) => {
  const { checkoutNx, selectNxBase } = await import(baseModulePath);
  const f = baseFixture(t);
  put(f.nx, 'apps/web/caller.ts', 'newer NX caller\n');
  const master = commit(f.nx);
  const origin = join(f.nx, '../origin.git');
  const url = pathToFileURL(origin).href;
  git(join(f.nx, '..'), 'init', '-q', '--bare', '-b', 'master', origin);
  for (const key of ['uploadpack.allowFilter', 'uploadpack.allowAnySHA1InWant']) git(origin, 'config', key, 'true');
  git(f.nx, 'push', '-q', origin, 'master', `${f.ready}:refs/heads/copybara/sdk-import-ready`, 'master:refs/heads/unrelated');
  const [base, later, none] = ['base', 'later', 'none'].map((name) => join(f.nx, '..', name));
  assert.deepEqual(checkoutNx(base, url), { master, ready: f.ready });
  put(f.nx, 'apps/web/caller.ts', 'even newer\n');
  commit(f.nx);
  git(f.nx, 'push', '-q', origin, 'master');
  git(origin, 'update-ref', '-d', 'refs/heads/copybara/sdk-import-ready');
  assert.deepEqual(checkoutNx(later, url, { master, ready: f.ready }), { master, ready: f.ready });
  for (const nx of [base, later]) {
    assert.equal(selectNxBase({ sdk: f.sdk, nx, prBase: f.prBase }).kind, 'import-ready+master');
    assert.deepEqual(git(nx, 'for-each-ref', '--format=%(refname)').split('\n'),
      ['refs/remotes/origin/copybara/sdk-import-ready', 'refs/remotes/origin/master']);
  }
  assert.equal(git(later, 'rev-parse', 'HEAD^{tree}'), git(base, 'rev-parse', 'HEAD^{tree}'));
  // none staged at the base job stays none
  assert.deepEqual(checkoutNx(none, url, { master, ready: 'none' }), { master, ready: 'none' });
  assert.match(selectNxBase({ sdk: f.sdk, nx: none, prBase: f.prBase }).reason, /no staged SDK import branch/);
  const refused = join(f.nx, '../refused');
  assert.equal(checkoutNx(join(f.nx, '../unstaged'), url).ready, 'none');
  assert.throws(() => checkoutNx(refused, url, { master, ready: 'moving-branch' }), /immutable staged import SHA/);
  assert.throws(() => checkoutNx(refused, url, { master: 'moving-branch' }), /immutable NX master SHA/);
  assert.throws(() => checkoutNx(refused, url, { master, ready: 'e'.repeat(40) }), /Command failed/);
});

test('a stuck NX connection is ended and tried again, at every step that fetches, and three stuck ones fail', async (t) => {
  const { checkoutNx, selectNxBase } = await import(baseModulePath);
  const f = baseFixture(t);
  put(f.nx, 'apps/web/caller.ts', 'newer NX caller\n');
  const master = commit(f.nx);
  const top = join(f.nx, '..');
  const origin = join(top, 'origin.git');
  git(top, 'init', '-q', '--bare', '-b', 'master', origin);
  for (const key of ['uploadpack.allowFilter', 'uploadpack.allowAnySHA1InWant']) git(origin, 'config', key, 'true');
  git(f.nx, 'push', '-q', origin, 'master', `${f.ready}:refs/heads/copybara/sdk-import-ready`);
  // Stands in for ssh: it hangs on the connections listed in `stuck`, and serves the others.
  const [ssh, calls, stuck] = ['ssh', 'calls', 'stuck'].map((name) => join(top, name));
  writeFileSync(ssh, `#!/bin/sh
echo >> '${calls}'
if grep -qx "$(($(wc -l < '${calls}')))" '${stuck}'; then exec sleep 30; fi
for command; do :; done
exec sh -c "$command"
`);
  chmodSync(ssh, 0o755);
  const saved = { GIT_SSH_COMMAND: process.env.GIT_SSH_COMMAND, GIT_SSH_VARIANT: process.env.GIT_SSH_VARIANT };
  t.after(() => { for (const [key, value] of Object.entries(saved)) { if (value === undefined) delete process.env[key]; else process.env[key] = value; } });
  Object.assign(process.env, { GIT_SSH_COMMAND: `timeout -k 1 2 ${ssh}`, GIT_SSH_VARIANT: 'ssh' });
  t.mock.method(console, 'error', () => {});
  const attempt = (name, hangs) => {
    writeFileSync(calls, '');
    writeFileSync(stuck, hangs.map((call) => `${call}\n`).join(''));
    const nx = join(top, name);
    checkoutNx(nx, `git@example.invalid:${origin}`);
    const base = selectNxBase({ sdk: f.sdk, nx, prBase: f.prBase });
    return { kind: base.kind, tree: git(nx, 'rev-parse', 'HEAD^{tree}'), calls: readFileSync(calls, 'utf8').length };
  };
  const clean = attempt('clean', []);
  assert.equal(clean.kind, 'import-ready+master');
  assert.ok(clean.calls >= 4, 'listing, history, files and merge each connect');
  for (let call = 1; call <= clean.calls; call += 1) {
    const { kind, tree } = attempt(`stuck-${call}`, [call]);
    assert.deepEqual({ kind, tree }, { kind: clean.kind, tree: clean.tree }, `connection ${call}`);
  }
  assert.throws(() => attempt('refused', [1, 2, 3]));
  assert.equal(readFileSync(calls, 'utf8').length, 3);
  assert.equal(git(f.nx, 'rev-parse', 'HEAD'), master);
});

const wasmModulePath = pathToFileURL(join(__dirname, '../scripts/nx-wasm.mjs')).href;
const POLICY = 'packages/safe-cex/src/exchange-display-policy.json';
// Both repositories carry the policy file, and NX's last import names the SDK revision.
function sourceFixture(t) {
  const f = fixture(t);
  for (const root of [f.sdk, f.nx]) put(root, POLICY, '{}\n');
  const base = commit(f.sdk);
  git(f.nx, 'add', '.');
  git(f.nx, 'commit', '-qm', `Import SDK\n\nSdkMirror-RevId: ${base}`);
  return { ...f, base };
}

test('public SDK commits stand in for the candidate only when their Rust trees are the same bytes', async (t) => {
  const { publicSource } = await import(wasmModulePath);
  const { overlaySdk } = await import(modulePath);
  const f = sourceFixture(t);
  put(f.sdk, 'sdk-rs/new.rs', 'fn added() {}\n');
  const head = commit(f.sdk);
  overlaySdk({ ...f, head });
  const args = { sdk: f.sdk, nx: f.nx, sdkBase: f.base, head };
  assert.deepEqual(publicSource(args), { onto: f.base, ancestor: f.base });
  put(f.nx, 'apps/web/caller.ts', 'an NX change outside the Rust tree\n');
  commit(f.nx);
  assert.ok(publicSource(args));
  put(f.nx, 'sdk-rs/private.rs', 'NX-only\n');
  commit(f.nx);
  assert.equal(publicSource(args), null, 'an NX-side Rust edit is never shared');
});

test('an NX baseline older than the PR base is matched through the SDK revision it imported', async (t) => {
  const { publicSource } = await import(wasmModulePath);
  const { overlaySdk } = await import(modulePath);
  const f = sourceFixture(t);
  put(f.sdk, 'sdk-rs/not-imported-yet.rs', 'fn newer() {}\n');
  const prBase = commit(f.sdk);
  put(f.sdk, 'sdk-rs/pr.rs', 'fn pr() {}\n');
  const head = commit(f.sdk);
  overlaySdk({ sdk: f.sdk, nx: f.nx, base: prBase, head });
  assert.deepEqual(publicSource({ sdk: f.sdk, nx: f.nx, sdkBase: prBase, head }), { onto: f.base, ancestor: prBase });
});

test('the public checkout must hash to the candidate inputs before anything is built', async (t) => {
  const { checkoutSource } = await import(wasmModulePath);
  const f = sourceFixture(t);
  put(f.sdk, 'sdk-rs/harness/beta-wasm-inputs.mjs', `import {existsSync} from 'node:fs'; export const betaWasmInputs = root => ({ fingerprint: existsSync(root + '/sdk-rs/pr.rs') ? 'with-pr' : 'without' });`);
  const onto = commit(f.sdk);
  put(f.sdk, 'sdk-rs/pr.rs', 'fn pr() {}\n');
  const head = commit(f.sdk);
  git(f.sdk, 'checkout', '-q', '--detach', onto);
  const source = { onto, ancestor: onto, head, bindgen: '0.2.129' };
  await assert.rejects(checkoutSource(f.sdk, { ...source, fingerprint: 'other' }), /are not the candidate's other/);
  await checkoutSource(f.sdk, { ...source, fingerprint: 'with-pr' });
  assert.ok(existsSync(join(f.sdk, 'sdk-rs/pr.rs')));
});

const fakeBuild = 'mkdir -p sdk-rs/hosts/wasm/pkg/web\nfor f in safe_cex_wasm.js safe_cex_wasm_bg.wasm; do echo "built $2" > "sdk-rs/hosts/wasm/pkg/web/$f"; done\n';

test('shared families are refused when one is missing, extra, changed or from other inputs', async (t) => {
  const { buildFamilies, verifyShared, familyGroups } = await import(wasmModulePath);
  const sdk = mkdtempSync(join(tmpdir(), 'nx-wasm-shared-'));
  t.after(() => rmSync(sdk, { recursive: true, force: true }));
  put(sdk, 'sdk-rs/harness/build.sh', fakeBuild);
  const out = join(sdk, 'out');
  buildFamilies(sdk, out, ['alpha', 'beta'], 'inputs');
  assert.equal(readFileSync(join(out, 'beta/safe_cex_wasm.js'), 'utf8'), 'built beta\n');
  verifyShared(out, ['alpha', 'beta'], 'inputs');
  assert.throws(() => verifyShared(out, [], 'inputs'), /differ from the plan/);
  assert.throws(() => verifyShared(out, ['alpha'], 'inputs'), /differ from the plan/);
  assert.throws(() => verifyShared(out, ['alpha', 'beta', 'gamma'], 'inputs'), /differ from the plan/);
  assert.throws(() => verifyShared(out, ['alpha', 'beta'], 'others'), /built from other inputs/);
  put(out, 'alpha/extra.js', 'x');
  assert.throws(() => verifyShared(out, ['alpha', 'beta'], 'inputs'), /alpha is incomplete/);
  rmSync(join(out, 'alpha/extra.js'));
  put(out, 'beta/safe_cex_wasm_bg.wasm', 'changed');
  assert.throws(() => verifyShared(out, ['alpha', 'beta'], 'inputs'), /beta changed/);
  assert.deepEqual(familyGroups(['a', 'b', 'c', 'd', 'e']), ['a e', 'b', 'c', 'd']);
});

test('prepared candidate WASM comes from the shared build when there is one, without building here', async (t) => {
  const { prepareWasm } = await import(pathToFileURL(join(__dirname, '../scripts/nx-integration.mjs')).href);
  const { buildFamilies } = await import(wasmModulePath);
  const { root, receipt } = wasmFixture(t, { fingerprint: 'candidate', failBuild: true });
  put(root, 'sdk/sdk-rs/harness/build.sh', fakeBuild);
  const shared = join(root, 'shared');
  buildFamilies(join(root, 'sdk'), shared, ['alpha'], 'candidate');
  assert.equal((await prepareWasm(root, receipt, root, shared)).mode, 'candidate');
  assert.equal(readFileSync(join(root, 'sdk-rs/hosts/wasm/pkg/web/alpha/safe_cex_wasm_bg.wasm'), 'utf8'), 'built alpha\n');
  rmSync(receipt);
  buildFamilies(join(root, 'sdk'), join(root, 'stale'), ['alpha'], 'older');
  await assert.rejects(prepareWasm(root, receipt, root, join(root, 'stale')), /built from other inputs/);
  assert.equal(existsSync(receipt), false);
});

test('the select command names the public commits, the groups and the exact inputs to the later jobs', async (t) => {
  const { overlaySdk } = await import(modulePath);
  const f = sourceFixture(t);
  const { root } = wasmFixture(t, { fingerprint: 'candidate', families: ['alpha', 'beta'] });
  for (const file of ['input.json', 'scripts/rust-beta-wasm.pin.json', 'scripts/fetch-rust-beta-wasm.mjs', 'mirrors/tealstreet-sdk/.github/workflows/rust.yml']) {
    put(f.nx, file, readFileSync(join(root, file)));
  }
  for (const file of ['sdk-rs/hosts/wasm/js/beta-venues.mjs', 'sdk-rs/harness/beta-wasm-inputs.mjs']) {
    for (const side of [f.sdk, f.nx]) put(side, file, readFileSync(join(root, file)));
  }
  const base = commit(f.sdk);
  git(f.nx, 'add', '.');
  git(f.nx, 'commit', '-qm', `Import SDK\n\nSdkMirror-RevId: ${base}`);
  put(f.sdk, 'sdk-rs/pr.rs', 'fn pr() {}\n');
  const head = commit(f.sdk);
  overlaySdk({ sdk: f.sdk, nx: f.nx, base, head });
  const output = join(root, 'output');
  const select = () => {
    writeFileSync(output, '');
    const run = require('node:child_process').spawnSync(process.execPath, [join(__dirname, '../scripts/nx-wasm.mjs'), 'select', f.sdk, f.nx, base],
      { encoding: 'utf8', env: { ...process.env, SDK_HEAD: head, GITHUB_OUTPUT: output, GITHUB_STEP_SUMMARY: join(root, 'summary') } });
    assert.equal(run.status, 0, run.stderr);
    return Object.fromEntries(readFileSync(output, 'utf8').trim().split('\n').map((line) => [line.slice(0, line.indexOf('=')), line.slice(line.indexOf('=') + 1)]));
  };
  assert.deepEqual(select(), { source: 'shared', bindgen: '0.2.129', fingerprint: 'candidate', onto: base, ancestor: base, groups: '["alpha","beta"]' });
  put(f.nx, 'sdk-rs/private.rs', 'NX-only\n');
  commit(f.nx);
  assert.deepEqual(select(), { source: 'private', bindgen: '0.2.129' });
  assert.equal(readFileSync(join(root, 'summary'), 'utf8').trim().split('\n').at(-1), 'NX beta WASM: private');
});
