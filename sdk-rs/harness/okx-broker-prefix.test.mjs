import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { Tape } from './tape.mjs';
import { venueOf } from './venues.mjs';

const directory = mkdtempSync(join(tmpdir(), 'okx-broker-prefix-'));
test.after(() => rmSync(directory, { recursive: true, force: true }));

const generatePrivateOkxTape = (venue) => {
  const out = join(directory, `${venue}.jsonl`);
  const run = spawnSync(process.execPath, ['sdk-rs/harness/private-tape-okx.mjs', '--venue', venue, '--out', out], { encoding: 'utf8' });
  assert.equal(run.status, 0, run.stderr);
  return readFileSync(out, 'utf8').trim().split('\n').map((line) => JSON.parse(line));
};

test('OKX venue generated-ID predicate accepts the private tape broker prefix', () => {
  for (const name of ['okx', 'okxdemo', 'okxeu', 'okxeudemo']) {
    const records = generatePrivateOkxTape(name);
    const write = records.find((r) => r.type === 'http' && r.url.endsWith('/api/v5/trade/order-algo') && r.requestBody?.algoClOrdId);
    const tape = new Tape([write], venueOf(name), true, 30000, 'rust');
    const minted = { ...write.requestBody, algoClOrdId: `${write.requestBody.tag}Zq9RandomSuffix1` };
    assert.equal(tape.keyFor('POST', write.url, minted), tape.expectedWrites[0]);
  }
});
