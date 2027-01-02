import assert from 'node:assert/strict';
import test from 'node:test';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { Tape, expectedCheckpointPlan } from './tape.mjs';
import { venueOf } from './venues.mjs';
import { signHyperliquidFrame } from './hyperliquid-test-utils.mjs';

// Re-pinned by PR #5161: Rust cancels by client ID, so each cancel is taped once per side.
const originalHashes = [
  '52fd11e3a1c8c1f4680a05e674de09fdb143cc776b2ec52f0eef7f3736aa960d',
  'a461df9959cbf66ee3c81ddf003f37246050cc502100ec3579ff75ae6ec897d3',
];
const generate = (spot) => {
  const directory = mkdtempSync(join(tmpdir(), 'hyperliquid-clock-'));
  try {
    const out = join(directory, 'private.jsonl');
    const result = spawnSync(process.execPath, [fileURLToPath(new URL('./private-tape-hyperliquid.mjs', import.meta.url)),
      ...(spot ? ['--spot'] : []), '--out', out], { encoding: 'utf8' });
    assert.equal(result.status, 0, result.stderr);
    return readFileSync(out, 'utf8').trim().split('\n').map(JSON.parse);
  } finally { rmSync(directory, { recursive: true, force: true }); }
};

for (const spot of [false, true]) {
  const label = spot ? 'embedded Spot' : 'perp';
  test(`Hyperliquid ${label} fences reconciliation behind command ACKs despite timer pumping`, async () => {
    const records = generate(spot);
    const options = records.find((record) => record.type === 'config').options;
    // The referral read is tagged Rust-only (PR #4501), so the tape is read as Rust's.
    const tape = new Tape(records, venueOf('hyperliquid'), true, 30000, 'rust', [], options);
    const reads = records.filter((record) => record.type === 'http' &&
      JSON.parse(record.requestBody).type === 'frontendOpenOrders');
    const core = reads.find((record) => !JSON.parse(record.requestBody).dex);
    const hip3 = reads.find((record) => JSON.parse(record.requestBody).dex === 'xyz');
    const ids = (record) => {
      const response = tape.respond(record.method, record.url, record.requestBody);
      assert.equal(response.status, 200);
      return JSON.parse(response.body).map((row) => row.oid);
    };
    tape.replayClock = { active: true, time: 6200, epoch: 0 };
    tape.commandIndex = 0;
    assert.deepEqual(ids(core), [], 'startup must not read future order3002');
    tape.commandIndex = 1;
    assert.deepEqual(ids(core), [], 'command1 before ACK must not read future order3002');
    // Even a clock beyond every snapshot cannot bypass command/ACK causality.
    tape.replayClock.time = 1e6;
    const writes = records.filter((record) => record.type === 'http' && record.impl !== 'ts' &&
      new URL(record.url).pathname === '/exchange');
    const stages = [
      [[], []], [[3001], []], [[], []], [[3002], []], [[], []],
      [[], [3003]], [[], []], [[], []], ...(spot ? [[[3005], []], [[], []]] : []),
    ];
    const nonceBase = Date.now();
    for (const [index, write] of writes.entries()) {
      tape.commandIndex = index + 1;
      tape.settledCommands = index;
      assert.deepEqual([ids(core), ids(hip3)], stages[index], `before ACK ${index + 1}`);
      const frame = await signHyperliquidFrame(JSON.parse(write.requestBody).action, { nonce: nonceBase + index });
      assert.equal(tape.respond(write.method, write.url, JSON.stringify(frame)).status, 200);
      assert.deepEqual([ids(core), ids(hip3)], stages[index + 1], `after ACK ${index + 1}`);
      tape.settledCommands = index + 1;
      assert.deepEqual([ids(core), ids(hip3)], stages[index + 1], `next command not issued after ${index + 1}`);
    }
    tape.assertWritesConsumed();
  });

  test(`Hyperliquid ${label} command fences preserve every original payload, time and ordinal`, () => {
    const records = generate(spot);
    const stripped = records.map(({ afterCommand, ...record }) => record);
    const bytes = `${stripped.map((record) => JSON.stringify(record)).join('\n')}\n`;
    assert.equal(createHash('sha256').update(bytes).digest('hex'), originalHashes[Number(spot)]);
    for (const impl of ['ts', 'rust']) {
      assert.deepEqual(expectedCheckpointPlan(records, {}, impl), expectedCheckpointPlan(stripped, {}, impl));
    }
  });
}

for (const spot of [false, true]) {
  test(`Hyperliquid ${spot ? 'embedded Spot' : 'perp'} tapes differ between the sides only in how a cancel names its order`, () => {
    const records = generate(spot);
    const bodyOf = (record) => JSON.parse(record.requestBody);
    // The order ID behind each client ID, as the tape's own open orders list it.
    const oids = new Map(records.filter((record) => record.type === 'http' && bodyOf(record).type === 'frontendOpenOrders')
      .flatMap((record) => JSON.parse(record.body)).map((row) => [row.cloid, row.oid]));
    const side = (impl) => records.filter((record) => !record.impl || record.impl === impl)
      // Rust alone asks who referred the account (PR #4501).
      .filter((record) => !(record.impl === 'rust' && bodyOf(record).type === 'referral'))
      .map(({ impl: _, ...record }) => record);
    let cancels = 0;
    const byOrderId = side('rust').map((record) => {
      if (record.type !== 'http' || bodyOf(record).action?.type !== 'cancelByCloid') return record;
      const { action, ...rest } = bodyOf(record);
      cancels++;
      return { ...record, requestBody: JSON.stringify({ action: { type: 'cancel',
        cancels: action.cancels.map(({ asset, cloid, ...more }) => ({ a: asset, o: oids.get(cloid), ...more })) }, ...rest }) };
    });
    assert.equal(cancels, spot ? 4 : 3);
    assert.deepEqual(byOrderId, side('ts'));
  });
}
