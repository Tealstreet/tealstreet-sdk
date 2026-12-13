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
      // Only Vitest tests are measured; a non-Vitest prefix must be listed here and in CONTRIBUTING.md.
      const unmeasured = { 'packages/safe-cex:test-ci': 'node --test eslint-rules/*.test.mjs && ' };
      const vitest = command.slice((unmeasured[`${directory}:${taskName}`] ?? '').length);
      assert.ok(command.startsWith(unmeasured[`${directory}:${taskName}`] ?? ''), `${directory} ${taskName}`);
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
