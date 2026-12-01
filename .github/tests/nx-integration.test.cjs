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

test('SDK PRs run the NX caller gate on free hosted runners without publication authority', () => {
  assert.match(caller, /^  pull_request:/m);
  assert.match(caller, /uses: \.\/\.github\/workflows\/nx-integration.yml/);
  assert.match(workflow, /^  workflow_call:/m);
  assert.match(workflow, /runs-on: ubuntu-latest/);
  assert.match(workflow, /cancel-in-progress: true/);
  assert.doesNotMatch(workflow, /pull_request_target|self-hosted|: write\b|continue-on-error/);
});

test('NX master is resolved by one checkout and no credential persists', () => {
  const checkouts = [...workflow.matchAll(/repository: Tealstreet\/tealstreet-next/g)];
  assert.equal(checkouts.length, 1);
  assert.match(workflow, /repository: Tealstreet\/tealstreet-next\n          ref: master\n          path: nx\n          fetch-depth: 0\n          filter: blob:none\n          ssh-key: \$\{\{ secrets\.NX_INTEGRATION_DEPLOY_KEY \}\}\n          persist-credentials: false/);
  assert.ok(workflow.includes('node gate/.github/scripts/nx-base.mjs "$GITHUB_WORKSPACE" "$GITHUB_WORKSPACE/nx" "$SDK_PR_BASE"'));
  assert.ok(workflow.includes('SDK_BASE: ${{ steps.baseline.outputs.sdk-base }}'));
  assert.ok(workflow.includes('NX_BASELINE: ${{ steps.baseline.outputs.sha }}'));
  assert.doesNotMatch(workflow, /gh api|GH_TOKEN|token: \$\{\{ secrets\./);
});

test('caller validation includes reader/runbook checks and actual NX gates', () => {
  for (const command of ['unrolled-server-changes.test.mjs', 'rust-release-runbook.test.mjs',
    'yarn typecheck:ci', 'yarn lint:ci', 'yarn "test:ci${NX_TEST_SUFFIX}"', 'nx-integration.mjs build']) {
    assert.ok(workflow.includes(command), `missing actual gate: ${command}`);
  }
});

test('the NX test scope comes only from NX\'s own selector, and a missing suffix fails the step', () => {
  assert.ok(workflow.includes('GITHUB_EVENT_NAME=pull_request TURBO_SCM_BASE="$NX_BASELINE"'));
  assert.ok(workflow.includes('scope node scripts/ci-affected.mjs'));
  assert.ok(workflow.includes(`grep -q '^suffix=' "$GITHUB_OUTPUT"`));
  assert.ok(workflow.includes('NX_TEST_SUFFIX: ${{ steps.scope.outputs.suffix }}'));
  assert.ok(workflow.includes('if [ "$NX_TEST_SUFFIX" = :affected ]; then'));
});

test('the NX diagnostic consumer runs only after its TypeScript/Jotai dependencies are installed', () => {
  const install = workflow.indexOf('- name: Install frozen NX dependencies');
  const consumer = workflow.indexOf('scripts/sdk-diagnostic-observability.test.cjs');
  assert.ok(install >= 0 && consumer > install, 'diagnostic consumer requires the frozen NX install first');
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

test('private checkout credential is restricted to admission, the NX checkout and base selection', () => {
  assert.equal([...workflow.matchAll(/secrets\.NX_INTEGRATION_DEPLOY_KEY/g)].length, 3);
  const selection = workflow.match(/- name: Select the NX baseline[\s\S]*?(?=\n      - )/)?.[0] ?? '';
  assert.match(selection, /NX_KEY: \$\{\{ secrets\.NX_INTEGRATION_DEPLOY_KEY \}\}/);
  assert.ok(selection.includes(`trap 'rm -rf "$ssh_dir"' EXIT`));
  assert.ok(selection.indexOf('unset NX_KEY') > selection.indexOf('"$NX_KEY" > "$ssh_dir/key"'));
  assert.ok(selection.indexOf('unset NX_KEY') < selection.indexOf('node gate/'));
  assert.ok(selection.includes('-o StrictHostKeyChecking=yes -o UserKnownHostsFile=$ssh_dir/known_hosts'));
  assert.doesNotMatch(workflow.slice(workflow.indexOf(selection) + selection.length), /NX_KEY|ssh_dir/);
  assert.doesNotMatch(workflow, /NX_INTEGRATION_READ_TOKEN/);
  assert.match(workflow, /SAME_REPO: \$\{\{ github\.event\.pull_request\.head\.repo\.full_name == github\.repository \}\}/);
  assert.match(workflow, /test -n "\$NX_KEY"/);
  assert.doesNotMatch(workflow, /upload-artifact|cache\/save|--push\b|id-token:/);
  assert.doesNotMatch(workflow, /uses: \.\/\.github\/actions\/(?:prepare-yarn|install-yarn)/);
  assert.match(workflow, /--cache-folder "\$RUNNER_TEMP\/nx-yarn"/);
  // Test runs after the scope step, which itself runs only after a successful types step.
  for (const [name, step] of [['Typecheck', 'types'], ['Lint', 'types'], ['Select the NX test scope', 'types'], ['Test', 'scope'], ['Build', 'types']]) {
    assert.match(workflow, new RegExp(`- name: ${name}\\n(?:        id: \\w+\\n)?        if: \\$\\{\\{ !cancelled\\(\\) && steps\\.${step}\\.outcome == 'success' \\}\\}`));
  }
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
    'NX test failing: src/a.test.ts > suite > keeps order',
    'NX test failing: src/b.test.ts',
    'NX test failing: pin refuses tampering',
  ]);
});

test('gate scripts run from the workflow merge ref, not the PR head checkout', () => {
  // A PR branch cut before these scripts existed has no .github/scripts at its head.
  assert.match(workflow, /ref: \$\{\{ github\.sha \}\}\n          path: gate\n          sparse-checkout: \.github\/scripts\n          persist-credentials: false/);
  const invocations = [...workflow.matchAll(/node (\S*)\.github\/scripts\//g)].map((match) => match[1]);
  assert.ok(invocations.length >= 8, `found ${invocations.length} gate script invocations`);
  assert.deepEqual([...new Set(invocations)], ['gate/']);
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
