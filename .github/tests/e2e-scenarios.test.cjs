const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { VALID_TESTS, TEST_NAMES } = require('../../apps/web/cypress/config/scenarios.js');

const root = path.resolve(__dirname, '../../apps/web/cypress');
const spec = fs.readFileSync(path.join(root, 'e2e/spec.cy.ts'), 'utf8');
const workflow = fs.readFileSync(path.resolve(__dirname, '../workflows/e2e.yml'), 'utf8');

test('every selector and title has exactly one registry entry, including conditional scenarios', () => {
  const pairs = [...spec.matchAll(/if \(shouldRunTest\('([\w-]+)'\)[^\n]*\n\s*it\('([^']+)'/g)];
  assert.ok(pairs.length > 0);
  assert.equal(pairs.length, [...spec.matchAll(/^\s*it(?:\.(?:only|skip))?\s*\(/gm)].length);
  // Reject unparsed gates rather than silently dropping a differently formatted test.
  assert.equal(pairs.length, [...spec.matchAll(/\bshouldRunTest\s*\(/g)].length - 1);
  assert.deepEqual(VALID_TESTS, ['all', ...pairs.map((match) => match[1])]);
  assert.deepEqual(
    TEST_NAMES,
    pairs.map((match) => match[2]),
  );
  assert.equal(new Set(TEST_NAMES).size, TEST_NAMES.length);
});

test('manual dispatch and serial runner offer the same scenarios', () => {
  const choices = workflow.match(/^      tests:\n(?:^        .*\n)*?^        options:\n((?:^          - .*\n)+)/m);
  assert.ok(choices);
  const keys = choices[1]
    .trim()
    .split('\n')
    .map((line) => line.trim().slice(2));
  assert.deepEqual(keys.sort(), [...VALID_TESTS].sort());
  const listing = execFileSync(process.execPath, [path.join(root, 'scripts/run-e2e.js'), '--list'], {
    encoding: 'utf8',
  });
  assert.deepEqual(
    [...listing.matchAll(/^  ([\w-]+)$/gm)].map((match) => match[1]),
    VALID_TESTS,
  );
});

test('log summary includes every title', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'e2e-scenarios-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const log = path.join(dir, 'okx-run.log');
  fs.writeFileSync(log, TEST_NAMES.map((name) => '✓ ' + name).join('\n'));
  const summary = execFileSync(process.execPath, [path.join(root, 'scripts/generate-test-summary.js'), log], {
    encoding: 'utf8',
  });
  assert.ok(summary.includes('Passed: ' + TEST_NAMES.length));
});

test('parallel summary recognizes every passed and failed title without launching Cypress', () => {
  const file = path.join(root, 'scripts/run-e2e-parallel.js');
  const source = fs.readFileSync(file, 'utf8');
  const registry = source.match(/^const \{[^\n]+\} = require\('\.\.\/config\/scenarios\.js'\);$/m);
  const helpers = source.slice(source.indexOf('function stripAnsi('), source.indexOf('function runExchangeTests('));
  assert.ok(registry);
  const parse = require('node:vm').runInNewContext(registry[0] + '\n' + helpers + '\nparseTestResults', {
    require: require('node:module').createRequire(file),
  });
  for (const [prefix, state] of [
    ['✓', 'PASS'],
    ['1)', 'FAIL'],
  ]) {
    const statuses = parse(TEST_NAMES.map((title) => prefix + ' ' + title).join('\n'));
    assert.deepEqual(Object.keys(statuses), TEST_NAMES);
    assert.ok(Object.values(statuses).every((value) => value === state));
  }
});

test('dispatch rejects unsupported venues for explicitly selected flip scenarios', () => {
  assert.match(workflow, /run: node apps\/web\/cypress\/config\/scenarios.js/);
  const check = (scenario, venues) =>
    execFileSync(process.execPath, [path.join(root, 'config/scenarios.js')], {
      env: { SCENARIO: scenario, MATRIX: JSON.stringify(venues) },
      stdio: 'pipe',
    });
  for (const scenario of ['position-flip', 'partial-closes']) {
    check(scenario, ['bybit', 'okx']);
    assert.throws(() => check(scenario, ['okx', 'woo']), /select only these exchanges/);
  }
  check('all', ['okx', 'woo']);
});

test('bootstrap exemptions only use registered test titles', () => {
  const exemptions = spec.match(/const testsWithoutPriceBootstrap = \[([\s\S]+?)\];/);
  assert.ok(exemptions);
  const names = [...exemptions[1].matchAll(/'([^']+)'/g)].map((match) => match[1]);
  assert.equal(names.length, 3);
  for (const name of names) assert.ok(TEST_NAMES.includes(name), name);
});

test('both runners refuse malformed and unsupported selections before spawning', () => {
  for (const [runner, venueFlag] of [
    ['run-e2e.js', '--exchange'],
    ['run-e2e-parallel.js', '--exchanges'],
  ]) {
    const reject = (args, message) =>
      assert.throws(
        () =>
          execFileSync(process.execPath, [path.join(root, 'scripts', runner), venueFlag, 'woo', ...args], {
            env: { PATH: '' },
            stdio: 'pipe',
          }),
        (error) => error.status === 1 && message.test(error.stderr),
      );
    for (const args of [
      ['--test', 'load-balance'],
      ['--tests'],
      ['--tests', ''],
      ['--tests', 'unknown'],
      ['--tests', 'load-balance,'],
      ['--tests', 'all,load-balance'],
      ['--tests', 'load-balance', '--tests', 'all'],
      ['--tests=load-balance'],
    ]) {
      reject(args, /Invalid test selection/);
    }
    reject(['--tests', 'load-balance,position-flip'], /select only these exchanges/);
  }
});

test('omitted selection preserves Cypress configuration and explicit test lists are normalized', () => {
  const { selectTests } = require('../../apps/web/cypress/config/scenarios.js');
  assert.equal(selectTests([], ['woo']), undefined);
  assert.equal(selectTests([], ['woo'], 'load-balance'), 'load-balance');
  assert.equal(selectTests(['--tests', 'load-balance, partial-closes'], ['okx']), 'load-balance,partial-closes');
});

test('without an explicit override neither runner forces all tests into the child environment', () => {
  // Stop at spawn. Do not read a local Cypress config or start a browser.
  const stub = `
    const runner = process.argv[1];
    require('node:child_process').spawn = (_cmd, _args, {env}) => {
      console.log('selection=' + (env.CYPRESS_ENABLED_TESTS ?? 'unset'));
      process.exit(0);
    };
    require(runner);
  `;
  for (const [file, flag] of [
    ['run-e2e.js', '--exchange'],
    ['run-e2e-parallel.js', '--exchanges'],
  ]) {
    for (const [env, args, expected] of [
      [{}, [], 'unset'],
      [{ CYPRESS_ENABLED_TESTS: 'load-balance' }, [], 'load-balance'],
      [{ CYPRESS_ENABLED_TESTS: 'load-balance' }, ['--tests', 'all'], 'all'],
    ]) {
      const output = execFileSync(
        process.execPath,
        ['-e', stub, path.join(root, 'scripts', file), flag, 'okx', ...args],
        { env: { PATH: '', ...env }, encoding: 'utf8' },
      );
      assert.equal(output.trim().split('\n').at(-1), 'selection=' + expected);
    }
  }
});
