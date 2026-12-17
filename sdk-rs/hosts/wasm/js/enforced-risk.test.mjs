// Enforced risk over the wasm boundary (TEAL-751): every case the TypeScript parity oracle prints
// goes through the combined build's `enforcedRiskCall` and must answer what TS answered, the same
// rules as `sdk-rs/algos/enforced-risk/tests/parity.rs`; then an Auto SL round through
// `AutoStopMaintainer`. Needs `yarn rust:build-wasm` and the repo root's `yarn install`.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import test from 'node:test';

const built = new URL('../pkg/node/safe_cex_wasm.js', import.meta.url);
const engine = existsSync(built) ? createRequire(import.meta.url)(built.pathname) : undefined;
const root = new URL('../../../../', import.meta.url);
const oracle = 'sdk-rs/algos/enforced-risk/parity/oracle.ts';
const hasPolicy = typeof engine?.enforcedRiskCall === 'function';
const hasOracle = existsSync(new URL('node_modules/tsx', root));
const enabled = { skip: !hasPolicy && 'needs the combined build (`yarn rust:build-wasm`)' };
const withOracle = {
  skip:
    (!hasPolicy && 'needs the combined build (`yarn rust:build-wasm`)') ||
    (!hasOracle && 'needs `yarn install` at the repo root'),
};
const REPORTED_PER_FAMILY = 5;

/** The oracle's lines, split on `\n` only: its strings may hold U+2028, which readline breaks at. */
async function* linesOf(stream) {
  let rest = '';
  stream.setEncoding('utf8');
  for await (const chunk of stream) {
    const parts = (rest + chunk).split('\n');
    rest = parts.pop();
    yield* parts;
  }
  if (rest) yield rest;
}

/** Where two wire values differ: numbers by value (non-finite ones travel as `$f`), members exactly. */
const diff = (expected, actual, path) => {
  if (typeof expected === 'number' && typeof actual === 'number')
    return expected === actual ? undefined : `${path}: ${expected} != ${actual}`;
  if (expected === null || actual === null || typeof expected !== 'object' || typeof actual !== 'object')
    return expected === actual
      ? undefined
      : `${path}: expected ${JSON.stringify(expected)}, wasm ${JSON.stringify(actual)}`;
  if (Array.isArray(expected) !== Array.isArray(actual)) return `${path}: array against object`;
  if (Array.isArray(expected)) {
    if (expected.length !== actual.length) return `${path}: length ${expected.length} != ${actual.length}`;
    for (let i = 0; i < expected.length; i += 1) {
      const found = diff(expected[i], actual[i], `${path}[${i}]`);
      if (found) return found;
    }
    return undefined;
  }
  for (const key of new Set([...Object.keys(expected), ...Object.keys(actual)])) {
    if (!Object.hasOwn(actual, key))
      return `${path}.${key}: expected ${JSON.stringify(expected[key])}, missing in wasm`;
    if (!Object.hasOwn(expected, key)) return `${path}.${key}: unexpected in wasm: ${JSON.stringify(actual[key])}`;
    const found = diff(expected[key], actual[key], `${path}.${key}`);
    if (found) return found;
  }
  return undefined;
};

/** The oracle prices these families at the legacy tick bound (`parity/book.ts`
 * `buildLegacyAutoStopBook`); `enforcedRiskCall` applies the real floor, so the case carries the bound. */
const LEGACY_FAMILIES = new Set(['readEnforcedRiskBudget', 'autoStopPrice', 'autoStopOpening']);
const asOracle = (family, input) =>
  LEGACY_FAMILIES.has(family) && input.book?.policy?.kind === 'enforced'
    ? { ...input, book: { ...input.book, policy: { ...input.book.policy, minStopDistancePct: 2 ** -1022 } } }
    : input;

test('the wasm answers every parity case as the TypeScript oracle does', withOracle, async () => {
  const child = spawn(process.execPath, ['--import', 'tsx', oracle], { cwd: root, stdio: ['ignore', 'pipe', 'pipe'] });
  let errors = '';
  child.stderr.on('data', (chunk) => {
    errors = (errors + chunk).slice(-8_000);
  });
  const exited = new Promise((resolve) => child.on('close', resolve));
  const cases = new Map();
  const failures = [];
  for await (const line of linesOf(child.stdout)) {
    const { family, id, input, output } = JSON.parse(line);
    cases.set(family, (cases.get(family) ?? 0) + 1);
    const answer = JSON.parse(engine.enforcedRiskCall(family, JSON.stringify(asOracle(family, input))));
    const found = Object.hasOwn(answer, 'ok') ? diff(output, answer.ok, 'output') : `error: ${answer.error}`;
    if (found && failures.filter((f) => f.family === family).length < REPORTED_PER_FAMILY)
      failures.push({ family, text: `${family}#${id}: ${found}` });
  }
  assert.equal(await exited, 0, `the TypeScript oracle failed:\n${errors}`);
  assert.ok(cases.size > 0, 'the oracle printed no cases');
  assert.deepEqual(
    failures.map((f) => f.text),
    [],
  );
});

test('enforcedRiskCall answers an unknown op and an unreadable input with an error', enabled, () => {
  assert.deepEqual(JSON.parse(engine.enforcedRiskCall('nope', '{}')), { error: 'unknown op nope' });
  assert.match(JSON.parse(engine.enforcedRiskCall('restingSendId', '{')).error, /^invalid JSON/);
  const defaults = JSON.parse(engine.enforcedRiskCall('withEnforcedRiskDefaults', 'null')).ok;
  assert.equal(defaults.enabled, false);
});

const market = {
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  precision: { amount: 0.001, price: 0.1 },
  contractSize: 1,
  takerFee: 0.0005,
};
const view = (orders) => ({
  exchangeName: 'okx',
  orders,
  positions: [
    {
      symbol: 'BTCUSDT',
      side: 'long',
      entryPrice: 60_000,
      notional: 60_000,
      contracts: 1,
      positionMode: 'oneway',
      liquidationPrice: 30_000,
    },
  ],
  positionsLoaded: true,
  positionsComplete: true,
  ordersLoaded: true,
  trades: {
    BTCUSDT: {
      market,
      minimumAmount: 0.001,
      reduceOnlyMarket: true,
      balanceInQuote: false,
      adjustedBalance: 10_000,
      positionsLoaded: true,
      referencePrice: 60_000,
      lotStep: 0.001,
      bid: 59_999,
      ask: 60_001,
    },
  },
});

test('AutoStopMaintainer places a missing stop and finishes once it lands', enabled, () => {
  const maintainer = new engine.AutoStopMaintainer(
    JSON.stringify({
      mode: { enabled: true, autoStopLoss: true, maxLoss: { kind: 'amount', value: 500 } },
    }),
  );
  try {
    const now = 1_765_800_000_000;
    assert.equal(maintainer.active(JSON.stringify({ account: 'main', market, exchangeName: 'okx' })), true);
    const first = JSON.parse(
      maintainer.beginRound(JSON.stringify({ account: 'main', view: view([]), now, settingsCurrent: true })),
    );
    assert.equal(first.send.kind, 'placeStop');
    assert.equal(first.send.side, 'sell');
    assert.equal(first.send.amount, 0);
    assert.equal(first.side, 'long');
    const { price } = first.send;
    assert.ok(price > 59_000 && price < 60_000, `auto stop at ${price}`);
    const landed = {
      id: 's1',
      status: 'open',
      symbol: 'BTCUSDT',
      type: 'stop_market',
      side: 'sell',
      price,
      amount: 0,
      filled: 0,
      remaining: 0,
      reduceOnly: true,
      lastUpdate: 0,
    };
    const done = JSON.parse(
      maintainer.resolve(
        JSON.stringify({
          result: { kind: 'done', ids: ['s1'] },
          view: view([landed]),
          now: now + 50,
          settingsCurrent: true,
        }),
      ),
    );
    assert.deepEqual(done, { finished: true });
    assert.ok(Array.isArray(JSON.parse(maintainer.takeEvents())));
    assert.throws(() =>
      maintainer.resolve(JSON.stringify({ result: { kind: 'poll' }, view: view([]), now, settingsCurrent: true })),
    );
  } finally {
    maintainer.free();
  }
});
