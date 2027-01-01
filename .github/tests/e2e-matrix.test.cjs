const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const test = require('node:test');
const scripts = path.resolve(__dirname, '../../apps/web/cypress/scripts');
const run = (name, args, env = {}) =>
  spawnSync(process.execPath, [path.join(scripts, name), ...args], {
    encoding: 'utf8',
    env: { PATH: '', ...env },
    timeout: 5000,
  });

test('matrix and local runners reject duplicate, empty and unknown venues before spawning', () => {
  for (const input of ['okx, okx', 'okx,', 'unknown', '', '--valid']) {
    assert.equal(run('list-exchanges.js', [], { E2E_SELECTION: input }).status, 1);
    const result = run('run-e2e-parallel.js', ['--exchanges', input]);
    assert.equal(result.status, 1);
    assert.match(result.stderr, /Duplicate exchange|configured exchanges/);
  }
  const result = run('list-exchanges.js', [], { E2E_SELECTION: 'okx, woo' });
  assert.deepEqual(JSON.parse(result.stdout), ['okx', 'woo']);
});

test('Slack summary requires the whole matrix and successful job and download outcomes', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'e2e-report-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const report = (env = {}) =>
    run('slack-e2e-report.js', [dir], {
      E2E_EXPECTED_EXCHANGES: '["okx","woo"]',
      E2E_JOB_RESULT: 'success',
      E2E_DOWNLOAD_RESULT: 'success',
      ...env,
    });
  function incomplete(result, reason) {
    assert.equal(result.status, 1);
    assert.match(result.stdout, reason);
    assert.doesNotMatch(result.stdout, /E2E Tests Passed/);
  }
  function write(exchange, extra = {}) {
    fs.writeFileSync(
      path.join(dir, exchange + '.json'),
      JSON.stringify({
        exchange,
        totalPassed: 1,
        totalFailed: 0,
        tests: [{ state: 'passed', name: 'test', duration: 10 }],
        ...extra,
      }),
    );
  }
  incomplete(report(), /No valid results/);
  write('okx');
  incomplete(report(), /Missing results: woo/);
  for (const extra of [{ partial: true }, { totalPassed: 2 }, { exchange: 'okx' }]) {
    write('woo', extra);
    incomplete(report(), /Invalid or partial/);
  }
  const passed = { state: 'passed', name: 'duplicate', duration: 10 };
  for (const result of [
    { totalBlocked: 1 },
    { totalBlocked: null },
    { totalPassed: 2, tests: [passed, passed] },
    { tests: [{ ...passed, name: ' ' }] },
    { totalPassed: 0, totalFailed: 1, totalBlocked: 0, tests: [{ ...passed, state: 'blocked' }] },
  ]) {
    write('woo', result);
    incomplete(report(), /Invalid or partial result: woo/);
  }
  write('woo');
  incomplete(report({ E2E_JOB_RESULT: 'failure' }), /Exchange job did not succeed/);
  incomplete(report({ E2E_DOWNLOAD_RESULT: 'failure' }), /Artifact download did not succeed/);
  incomplete(report({ E2E_EXPECTED_EXCHANGES: '{' }), /No valid exchange matrix/);
  incomplete(report({ E2E_EXPECTED_EXCHANGES: '[]' }), /No valid exchange matrix/);
  const actions = { GITHUB_ACTIONS: 'true' };
  incomplete(report({ ...actions, E2E_JOB_RESULT: undefined }), /Exchange job did not succeed/);
  incomplete(report({ ...actions, E2E_DOWNLOAD_RESULT: undefined }), /Artifact download did not succeed/);
  incomplete(report({ ...actions, E2E_EXPECTED_EXCHANGES: undefined }), /No valid exchange matrix/);
  write('bybit');
  incomplete(report(), /Invalid or partial result: bybit/);
  fs.unlinkSync(path.join(dir, 'bybit.json'));
  for (const state of ['skipped', 'pending']) {
    write('woo', {
      tests: [
        { state: 'passed', name: 'test', duration: 1 },
        { state, name: 'unfinished', duration: 0 },
      ],
    });
    const mixed = report();
    incomplete(mixed, /Skipped or pending tests: woo/);
    assert.match(mixed.stdout, /WOO — INCOMPLETE \(1\/2\)/);
    assert.doesNotMatch(mixed.stdout, /:white_check_mark:  \*WOO/);
    write('woo', { totalPassed: 0, tests: [{ state, name: 'unfinished', duration: 0 }] });
    const none = report();
    incomplete(none, /Skipped or pending/);
    assert.doesNotMatch(none.stdout, /spec crashed/i);
  }
  write('woo', { totalPassed: 0, tests: [] });
  incomplete(report(), /spec crashed/i);
  write('woo');
  assert.equal(report().status, 0);
  assert.match(report().stdout, /E2E Tests Passed/);
  write('woo', { totalPassed: 0, totalFailed: 1, tests: [{ state: 'failed', name: 'test', duration: 50 }] });
  const failure = report({ E2E_JOB_RESULT: 'failure' });
  assert.equal(failure.status, 1);
  assert.match(failure.stdout, /E2E Tests Failed/);
  assert.doesNotMatch(failure.stdout, /incomplete/);
  incomplete(report({ E2E_JOB_RESULT: 'cancelled' }), /Exchange job did not succeed/);
});

test('the workflow carries the planned matrix into reporting', () => {
  const workflow = fs.readFileSync(path.resolve(__dirname, '../workflows/e2e.yml'), 'utf8');
  assert.ok(workflow.includes("E2E_SELECTION: ${{ github.event_name == 'schedule' && 'all' || inputs.exchanges }}"));
  assert.ok(workflow.includes('E2E_EXPECTED_EXCHANGES: ${{ needs.setup.outputs.matrix }}'));
  assert.ok(workflow.includes('E2E_JOB_RESULT: ${{ needs.e2e.result }}'));
  assert.ok(workflow.includes('E2E_DOWNLOAD_RESULT: ${{ steps.download.outcome }}'));
});
