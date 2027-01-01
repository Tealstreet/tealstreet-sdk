const assert = require('node:assert/strict');
const { readFileSync, readdirSync, existsSync, rmSync } = require('node:fs');
const { resolve } = require('node:path');
const { pathToFileURL } = require('node:url');
const { spawnSync } = require('node:child_process');
const test = require('node:test');

const reporter = import('../scripts/test-duration-reporter.mjs');
const root = resolve(__dirname, '../..');
const fakeTest = (duration, testBudget) => ({
  diagnostic: () => duration === undefined ? undefined : { duration },
  meta: () => testBudget === undefined ? {} : { testBudget },
  module: { moduleId: 'src/books.test.ts' },
  fullName: 'books > preserves the venue bound',
});

test('120 s is allowed; a synchronous completed test over it fails with name, duration and sweep guidance', async () => {
  const { durationRecord } = await reporter;
  assert.equal(durationRecord(fakeTest(120_000)).failure, undefined);
  const record = durationRecord(fakeTest(200_000));
  assert.equal(record.name, 'books > preserves the venue bound');
  assert.equal(record.durationMs, 200_000);
  assert.match(record.failure, /120 s/);
  assert.match(record.failure, /\*_RUNS/);
  assert.equal(durationRecord(fakeTest(undefined)), undefined);
});

test('a reasoned per-test exception activates only with its own positive-integer sweep variable', async () => {
  const { durationRecord } = await reporter;
  const fixture = fakeTest(200_000, { reason: 'Exhaustive enumeration.', runsEnv: 'BOOK_RUNS' });
  assert.match(durationRecord(fixture, {}).failure, /120 s/);
  assert.match(durationRecord(fixture, { OTHER_RUNS: '1000' }).failure, /120 s/);
  for (const value of ['', '0', '-1', 'NaN', 'Infinity', '0.5']) {
    assert.match(durationRecord(fixture, { BOOK_RUNS: value }).failure, /120 s/);
  }
  const record = durationRecord(fixture, { BOOK_RUNS: '1000' });
  assert.equal(record.fullSweep, true);
  assert.equal(record.failure, undefined);
  assert.equal(record.exception.reason, 'Exhaustive enumeration.');
});

test('invalid or reasonless opt-outs fail even for fast tests', async () => {
  const { durationRecord } = await reporter;
  for (const exception of [null, {}, { reason: ' ', runsEnv: 'BOOK_RUNS' },
    { reason: 'Too slow' }, { reason: 'Too slow', runsEnv: 'CI' }]) {
    assert.match(durationRecord(fakeTest(1, exception)).failure, /Invalid testBudget metadata/);
  }
});

test('reporter preserves the failure exit code and writes a per-test duration record', () => {
  const moduleUrl = pathToFileURL(resolve(root, '.github/scripts/test-duration-reporter.mjs')).href;
  const child = spawnSync(process.execPath, ['--input-type=module', '-e', `
    import Reporter from ${JSON.stringify(moduleUrl)};
    const reporter = new Reporter();
    reporter.onTestCaseResult({
      diagnostic: () => ({ duration: 200_000 }), meta: () => ({}),
      module: { moduleId: 'src/books.test.ts' }, fullName: 'books > synchronous sweep',
    });
    reporter.onTestRunEnd();
  `], { encoding: 'utf8' });
  const artifact = resolve(root, `.cache/test-durations/${child.pid}.json`);
  try {
    assert.equal(child.status, 1, child.stderr);
    assert.match(child.stderr, /FAIL src\/books.test.ts > books > synchronous sweep: 200\.000 s/);
    assert.match(child.stderr, /\*_RUNS/);
    const records = JSON.parse(readFileSync(artifact, 'utf8'));
    assert.equal(records.length, 1);
    assert.equal(records[0].durationMs, 200_000);
  } finally {
    rmSync(artifact, { force: true });
  }
});

test('every CI workspace test task accepts the shared Vitest reporter and always runs', () => {
  const json = (path) => JSON.parse(readFileSync(resolve(root, path), 'utf8'));
  const manifest = json('package.json');
  const turbo = json('turbo.json');
  const directories = manifest.workspaces.flatMap((pattern) => pattern.endsWith('/*')
    ? readdirSync(resolve(root, pattern.slice(0, -2))).map((name) => `${pattern.slice(0, -1)}${name}`)
    : [pattern]);
  const tasks = [];
  for (const directory of directories) {
    if (!existsSync(resolve(root, directory, 'package.json'))) continue;
    const workspace = json(`${directory}/package.json`);
    for (const taskName of ['test-ci', 'test-unit']) {
      const command = workspace.scripts?.[taskName];
      if (!command) continue;
      // A node:test prefix runs through scripts/node-test.mjs, which applies the same budget.
      const nodeTests = { 'packages/safe-cex:test-ci': 'node ../../scripts/node-test.mjs eslint-rules/*.test.mjs && ' };
      const vitest = command.slice((nodeTests[`${directory}:${taskName}`] ?? '').length);
      assert.ok(command.startsWith(nodeTests[`${directory}:${taskName}`] ?? ''), `${directory} ${taskName}`);
      assert.match(vitest, /^vitest run(?:\s+--passWithNoTests)?$/,
        `${directory} ${taskName} must be vitest run, so root yarn test measures every test it runs`);
      tasks.push(`${directory}:${taskName}`);
      assert.equal(turbo.tasks[taskName].cache, false);
      assert.ok(turbo.tasks[taskName].env.includes('*_RUNS'));
    }
  }
  assert.ok(tasks.length > 0);
  assert.equal(manifest.scripts.test, 'node .github/scripts/test-ci.mjs turbo run test-ci test-unit');
});

test('root yarn test runs every suite once, and a filtered run keeps the tasks it was given', async () => {
  const { runEachSuiteOnce, workspaceScripts } = await import('../scripts/test-tasks.mjs');
  const workspaces = workspaceScripts(root);
  const args = ['turbo', 'run', 'test-ci', 'test-unit', '--continue=always'];
  const tasks = runEachSuiteOnce(args, workspaces);
  const unit = tasks.filter((arg) => arg.endsWith('#test-unit')).map((arg) => arg.slice(0, -'#test-unit'.length));
  assert.ok(tasks.includes('test-ci') && !tasks.includes('test-unit') && tasks.includes('--continue=always'));
  // Every workspace with a suite still runs it: through test-ci, or through its own test-unit.
  for (const { name, scripts } of workspaces) {
    assert.equal(unit.includes(name), Boolean(scripts['test-unit'] && !scripts['test-ci']), name);
  }
  assert.ok(unit.includes('@tealstreet/math') && !unit.includes('@tealstreet/safe-cex'));
  for (const filter of ['--filter=@tealstreet/math', '--affected']) {
    assert.deepEqual(runEachSuiteOnce([...args, filter], workspaces), [...args, filter]);
  }
});

const nodeReporter = import('../scripts/node-test-duration-reporter.mjs');
const event = (name, durationMs, { nesting = 0, type = 'test', file = '/x.test.mjs' } = {}) =>
  ({ type: 'test:pass', data: { name, nesting, file, details: { type, duration_ms: durationMs } } });

test('node:test budget: a leaf test over 120 s fails; suites and parent tests are not timed', async () => {
  const { overBudget, failureMessage } = await nodeReporter;
  assert.deepEqual(overBudget([event('at cap', 120_000), event('suite', 500_000, { type: 'suite' })]), []);
  // A parent completes after its subtests, so its duration includes theirs.
  assert.deepEqual(overBudget([
    event('child a', 70_000, { nesting: 1 }), event('child b', 70_000, { nesting: 1 }), event('parent', 140_000),
  ]), []);
  const failures = overBudget([event('child', 130_000, { nesting: 1 }), event('parent', 131_000), event('sweep', 200_000)]);
  assert.deepEqual(failures.map(({ name }) => name), ['child', 'sweep']);
  assert.match(failureMessage(failures[1]), /FAIL \/x\.test\.mjs > sweep: 200\.000 s\..*120 s.*\*_RUNS/);
});

test('node:test reporter fails the run after reporting an over-budget test', () => {
  const moduleUrl = pathToFileURL(resolve(root, '.github/scripts/node-test-duration-reporter.mjs')).href;
  const child = spawnSync(process.execPath, ['--input-type=module', '-e', `
    import reporter from ${JSON.stringify(moduleUrl)};
    async function* events() {
      yield { type: 'test:pass', data: { name: 'sweep', nesting: 0, file: '/x.test.mjs', details: { type: 'test', duration_ms: 200_000 } } };
    }
    for await (const text of reporter(events())) process.stderr.write(text);
  `], { encoding: 'utf8' });
  assert.equal(child.status, 1, child.stderr);
  assert.match(child.stderr, /\[test-time-budget\] FAIL \/x\.test\.mjs > sweep: 200\.000 s/);
});

test('node:test wrapper keeps spec output and the exit status of a passing run', () => {
  const directory = resolve(root, '.cache/node-test-wrapper');
  const fixture = resolve(directory, 'pass.test.mjs');
  require('node:fs').mkdirSync(directory, { recursive: true });
  require('node:fs').writeFileSync(fixture, "import test from 'node:test';\ntest('fast', () => {});\n");
  try {
    // Without NODE_TEST_CONTEXT the nested runner reports for itself instead of to this one.
    const { NODE_TEST_CONTEXT, ...env } = process.env;
    const child = spawnSync(process.execPath, [resolve(root, 'scripts/node-test.mjs'), fixture], { encoding: 'utf8', env });
    assert.equal(child.status, 0, child.stdout + child.stderr);
    assert.match(child.stdout, /✔ fast/);
    assert.doesNotMatch(child.stderr, /test-time-budget/);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test('mirror CI runs every node:test file through the budget wrapper', () => {
  const offenders = [];
  // The wrapper's own arguments must stay separate words: `--import tsxsdk-rs/...` imports a package.
  const malformed = (text) => /node-test\.mjs(?![\s'"])|--import tsx(?![\s'"])/.test(text);
  const workflows = resolve(root, '.github/workflows');
  for (const name of readdirSync(workflows)) {
    readFileSync(resolve(workflows, name), 'utf8').split('\n').forEach((line, index) => {
      // nx-integration runs NX's own test files inside the NX checkout, under NX's budget.
      const nxOwned = name === 'nx-integration.yml' && /nx-command\.mjs "\$GITHUB_WORKSPACE\/nx" \S+ node --test /.test(line);
      if ((!nxOwned && /node --test\b|'--test'/.test(line)) || malformed(line)) offenders.push(`${name}:${index + 1}`);
    });
  }
  const manifest = JSON.parse(readFileSync(resolve(root, 'package.json'), 'utf8'));
  const packages = ['.', ...manifest.workspaces.flatMap((pattern) => pattern.endsWith('/*')
    ? readdirSync(resolve(root, pattern.slice(0, -2))).map((name) => `${pattern.slice(0, -1)}${name}`)
    : [pattern])].filter((directory) => existsSync(resolve(root, directory, 'package.json')));
  for (const directory of packages) {
    const { scripts = {} } = JSON.parse(readFileSync(resolve(root, directory, 'package.json'), 'utf8'));
    for (const [name, command] of Object.entries(scripts)) {
      if (/--test\b(?!-)/.test(command) || malformed(command)) offenders.push(`${directory}:${name}`);
    }
  }
  assert.ok(packages.includes('sdk-rs/hosts/wasm'));
  assert.deepEqual(offenders, []);
  assert.equal(malformed('node scripts/node-test.mjs --import tsxsdk-rs/harness/x.mjs'), true);
  assert.equal(malformed('node scripts/node-test.mjssdk-rs/harness/x.mjs'), true);
});
