const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { stageArtifacts } = require('../../apps/web/cypress/scripts/stage-artifacts.js');

const config = { allAccounts: [{ exchange: 'okx', key: 'fixture-key', passphrase: 'a"b&' }] };
function fixture(t) {
  const web = fs.mkdtempSync(path.join(os.tmpdir(), 'stage-e2e-'));
  t.after(() => fs.rmSync(web, { recursive: true, force: true }));
  const out = path.join(web, 'stage');
  for (const dir of ['results', 'logs']) fs.mkdirSync(path.join(web, 'cypress', dir), { recursive: true });
  const results = path.join(web, 'cypress/results/okx.json');
  const log = path.join(web, 'cypress/logs/okx-api.log');
  fs.writeFileSync(
    results,
    JSON.stringify({ exchange: 'okx', error: 'fixture-key a"b&', nested: JSON.stringify({ key: 'a"b&' }) }),
  );
  fs.writeFileSync(log, 'fixture-key a%22b%26');
  return { web, out, results, log };
}

test('only sanitized copies of the expected files are staged', (t) => {
  const { web, out, results, log } = fixture(t);
  fs.writeFileSync(log + '.bak', 'private');
  stageArtifacts(web, 'okx', config, out);
  assert.deepEqual(fs.readdirSync(path.join(out, 'logs')), ['okx-api.log']);
  assert.equal(fs.readFileSync(path.join(out, 'logs/okx-api.log'), 'utf8'), '[redacted] [redacted]');
  assert.equal(JSON.parse(fs.readFileSync(path.join(out, 'results/okx.json'))).error, '[redacted] [redacted]');
  const result = JSON.parse(fs.readFileSync(path.join(out, 'results/okx.json')));
  assert.equal(JSON.parse(result.nested).key, '[redacted]');
  assert.match(fs.readFileSync(results, 'utf8'), /fixture-key/);
  assert.throws(() => stageArtifacts(web, 'okx', config, out), /EEXIST/);
});

test('missing credentials, invalid JSON and unexpected files fail closed', (t) => {
  const { web, out, results, log } = fixture(t);
  assert.throws(() => stageArtifacts(web, 'okx', {}, out));
  assert.throws(() => stageArtifacts(web, 'okx', { allAccounts: [{ exchange: 'okx' }] }, out));
  assert.throws(() =>
    stageArtifacts(web, 'okx', { allAccounts: [{ exchange: 'okx' }], testPassword: 'unrelated' }, out),
  );
  fs.unlinkSync(log);
  fs.symlinkSync(results, log);
  assert.throws(() => stageArtifacts(web, 'okx', config, out), /Unexpected/);
  fs.writeFileSync(results, '{');
  assert.throws(() => stageArtifacts(web, 'okx', config, out + '-bad'), SyntaxError);
});

test('both uploads require successful sanitization and use only staged directories', () => {
  const workflow = fs.readFileSync(path.resolve(__dirname, '../workflows/e2e.yml'), 'utf8');
  const steps = workflow.split('      - name: ');
  const uploads = steps.filter((step) => step.includes('uses: actions/upload-artifact'));
  assert.equal(uploads.length, 2);
  assert.match(
    workflow,
    /id: sanitize[\s\S]*run: node cypress\/scripts\/stage-artifacts.js "\$RUNNER_TEMP\/e2e-sanitized"/,
  );
  for (const step of uploads) {
    assert.match(step, /^        if: always\(\) && !cancelled\(\) && steps\.sanitize\.outcome == 'success'$/m);
    assert.match(step, /^          path: \$\{\{ runner.temp \}\}\/e2e-sanitized\/(logs|results)\/$/m);
  }
});
