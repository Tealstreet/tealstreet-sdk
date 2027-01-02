const assert = require('node:assert/strict');
const fs = require('node:fs');
const { spawnSync } = require('node:child_process');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { stageArtifacts } = require('../../apps/web/cypress/scripts/stage-artifacts.js');

function fixture(t) {
  const web = fs.mkdtempSync(path.join(os.tmpdir(), 'stage-e2e-'));
  t.after(() => fs.rmSync(web, { recursive: true, force: true }));
  const out = path.join(web, 'stage');
  for (const dir of ['results', 'logs']) fs.mkdirSync(path.join(web, 'cypress', dir), { recursive: true });
  const results = path.join(web, 'cypress/results/okx.json');
  const log = path.join(web, 'cypress/logs/okx-api.log');
  const secret = 'fixture-key-never-publish';
  const nested = JSON.stringify(JSON.stringify({ key: 'fixture\nkey' }));
  const truncated = ('x'.repeat(3980) + secret).slice(0, 4000);
  const event = '[2026-12-01T00:00:00.000Z] [HTTPRESPONSE]';
  fs.writeFileSync(
    results,
    JSON.stringify({
      exchange: 'okx',
      totalPassed: 0,
      totalFailed: 1,
      totalBlocked: 0,
      tests: [
        { name: 'Load Balance', state: 'failed', duration: 51234, error: ('x'.repeat(480) + secret).slice(0, 500) },
      ],
      testFailureDiagnostics: { nested, truncated },
      transportFailureReason: secret,
      runUrl: 'https://example.invalid/' + encodeURIComponent(secret),
    }),
  );
  fs.writeFileSync(log, event + ' ' + truncated + '\n' + event + ' ' + nested + '\n' + secret);
  return { web, out, results, log, event };
}

test('only known fields and event metadata survive nested encoding and 500/4000 truncation', (t) => {
  const { web, out, results, log, event } = fixture(t);
  fs.writeFileSync(log + '.bak', 'private');
  stageArtifacts(web, 'okx', out);
  assert.deepEqual(fs.readdirSync(path.join(out, 'logs')), ['okx-api.log']);
  assert.equal(fs.readFileSync(path.join(out, 'logs/okx-api.log'), 'utf8'), event + '\n' + event);
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(out, 'results/okx.json'))), {
    exchange: 'okx',
    totalPassed: 0,
    totalFailed: 1,
    totalBlocked: 0,
    tests: [
      {
        name: fs.existsSync(path.resolve(__dirname, '../../apps/web/cypress/config/scenarios.js'))
          ? 'Load Balance'
          : 'Test 1',
        state: 'failed',
        duration: 51234,
      },
    ],
    transportFailureReason: 'Transport failure',
  });
  assert.match(fs.readFileSync(results, 'utf8'), /fixture-key/);
  assert.throws(() => stageArtifacts(web, 'okx', out), /EEXIST/);
});

test('a missing result emits a fixed warning and stages only sanitized logs', (t) => {
  const { web, out, results, event } = fixture(t);
  fs.unlinkSync(results);
  const script = require.resolve('../../apps/web/cypress/scripts/stage-artifacts.js');
  const run = spawnSync(process.execPath, [script, out], { cwd: web, env: { EXCHANGE: 'okx' }, encoding: 'utf8' });
  assert.equal(run.status, 0);
  assert.equal(run.stdout, '');
  assert.equal(run.stderr.trim(), 'Cypress did not produce a result file. Check runner setup and browser startup.');
  assert.deepEqual(fs.readdirSync(out), ['logs']);
  assert.equal(fs.readFileSync(path.join(out, 'logs/okx-api.log'), 'utf8'), event + '\n' + event);
});

test('unknown titles and reasons cannot inject strings or erase partial status', (t) => {
  const { web, out, results } = fixture(t);
  fs.writeFileSync(
    results,
    JSON.stringify({
      exchange: 'okx',
      totalPassed: 0,
      totalFailed: 1,
      totalBlocked: 1,
      partial: true,
      tests: [{ name: 'private', state: 'blocked', blockedReason: 'private', duration: 'private' }],
    }),
  );
  stageArtifacts(web, 'okx', out);
  const data = JSON.parse(fs.readFileSync(path.join(out, 'results/okx.json')));
  assert.deepEqual(data.tests, [{ name: 'Test 1', state: 'blocked', duration: 0 }]);
  assert.equal(data.partial, true);
});

test('invalid exchange, invalid JSON and unexpected files fail closed', (t) => {
  const { web, out, results, log } = fixture(t);
  assert.throws(() => stageArtifacts(web, '../okx', out));
  fs.unlinkSync(log);
  fs.symlinkSync(results, log);
  assert.throws(() => stageArtifacts(web, 'okx', out), /Unexpected/);
  fs.writeFileSync(results, '{');
  assert.throws(() => stageArtifacts(web, 'okx', out + '-bad'), SyntaxError);
});

test('both uploads require successful sanitization and use only staged directories', () => {
  const workflow = fs.readFileSync(path.resolve(__dirname, '../workflows/e2e.yml'), 'utf8');
  const steps = workflow.split('      - name: ');
  const uploads = steps.filter((step) => step.includes('uses: actions/upload-artifact'));
  assert.equal(uploads.length, 2);
  assert.doesNotMatch(
    steps.find((step) => step.includes('id: sanitize')),
    /CYPRESS_ENV_JSON|secrets\./,
  );
  assert.match(
    workflow,
    /id: sanitize[\s\S]*run: node cypress\/scripts\/stage-artifacts.js "\$RUNNER_TEMP\/e2e-sanitized"/,
  );
  for (const step of uploads) {
    assert.match(step, /^        if: always\(\) && !cancelled\(\) && steps\.sanitize\.outcome == 'success'$/m);
    assert.match(step, /^          path: \$\{\{ runner.temp \}\}\/e2e-sanitized\/(logs|results)\/$/m);
  }
});

test('staging tolerates a missing log but rejects mismatched results and hides parser errors', (t) => {
  const { web, out, results, log } = fixture(t);
  fs.unlinkSync(log);
  stageArtifacts(web, 'okx', out);
  assert.deepEqual(fs.readdirSync(out), ['results']);
  const data = JSON.parse(fs.readFileSync(results));
  fs.writeFileSync(results, JSON.stringify({ ...data, exchange: 'woo' }));
  assert.throws(() => stageArtifacts(web, 'okx', out + '-mismatch'), /Invalid result/);

  fs.writeFileSync(results, 'fixture-must-not-appear-in-stderr');
  const cli = require.resolve('../../apps/web/cypress/scripts/stage-artifacts.js');
  const result = spawnSync(process.execPath, [cli, out + '-cli'], {
    cwd: web,
    env: { EXCHANGE: 'okx' },
    encoding: 'utf8',
  });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /Skipping public uploads/);
  assert.doesNotMatch(result.stdout + result.stderr, /fixture/);
});

test('public job suppresses both streams, preserves failure and emits only a fixed maintenance notice', () => {
  const workflow = fs.readFileSync(path.resolve(__dirname, '../workflows/e2e.yml'), 'utf8');
  const run = workflow.match(
    /set -o pipefail\n\s+xvfb-run -a node cypress\/scripts\/run-e2e.js[\s\S]*?\$RECORD_FLAG 2>&1 \| awk [^\n]+/,
  );
  assert.ok(run);
  assert.match(workflow, /if: always\(\)\n +run: rm -f apps\/web\/cypress.env.json/);
  // Execute only the output filter with synthetic streams, never Cypress.
  const filter = run[0].split('$RECORD_FLAG ')[1];
  const result = spawnSync(
    'bash',
    [
      '-c',
      'set -o pipefail; (echo "fixture"; echo "[flatten:foreign] fixture" >&2; echo "https://example.invalid/?key=fixture" >&2; exit 9) ' +
        filter,
    ],
    {
      encoding: 'utf8',
      env: { PATH: process.env.PATH },
    },
  );
  assert.equal(result.status, 9);
  assert.equal(result.stdout.trim(), 'Manual cross-symbol cleanup requested');
  assert.equal(result.stderr, '');
});

test('staged failures retain setup classification, HTTP statuses and safe reasons in Slack', (t) => {
  const { web, out, results, log, event } = fixture(t);
  const request = { status: 429, url: 'https://example.invalid/?key=fixture', body: 'fixture' };
  fs.writeFileSync(
    results,
    JSON.stringify({
      exchange: 'okx',
      totalPassed: 0,
      totalFailed: 1,
      totalBlocked: 0,
      tests: [{ name: 'Load Balance', state: 'failed', duration: 25, error: 'Timed out: fixture' }],
      loadFailureDiagnostics: {
        phase: 'load',
        loadingFlags: { positions: false, fixture: false },
        failedRequests: [request],
        summary: 'fixture',
      },
      testFailureDiagnostics: { 'Load Balance__failedHttp': [request, { status: 'fixture' }] },
    }),
  );
  fs.writeFileSync(log, event + ' fixture\n[2026-12-01T00:00:00.000Z] [ERROR] fixture');
  const cli = require.resolve('../../apps/web/cypress/scripts/stage-artifacts.js');
  const stage = spawnSync(process.execPath, [cli, out], { cwd: web, env: { EXCHANGE: 'okx' }, encoding: 'utf8' });
  assert.equal(stage.status, 0);
  assert.match(stage.stdout, /Waiting for positions/);
  assert.doesNotMatch(
    stage.stdout + stage.stderr + fs.readFileSync(path.join(out, 'logs/okx-api.log'), 'utf8'),
    /fixture/,
  );
  const reporter = require.resolve('../../apps/web/cypress/scripts/slack-e2e-report.js');
  const report = spawnSync(process.execPath, [reporter, path.join(out, 'results')], { env: {}, encoding: 'utf8' });
  assert.match(report.stdout, /1 blocked-at-load/);
  assert.match(report.stdout, /HTTP 429 \/ Timeout/);
  assert.doesNotMatch(report.stdout + report.stderr, /fixture/);
});

test('rejects missing, malformed and duplicate rows before replacing titles with labels', (t) => {
  const { web, out, results } = fixture(t);
  const data = JSON.parse(fs.readFileSync(results));
  const row = data.tests[0];
  for (const [i, tests] of [null, [{ ...row, state: 'unknown' }], [row, row]].entries()) {
    fs.writeFileSync(results, JSON.stringify({ ...data, tests }));
    assert.throws(() => stageArtifacts(web, 'okx', out + i));
  }
});
