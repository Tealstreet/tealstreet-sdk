// The CLI sends market orders without a time in force. Every venue's shipping engine must
// put the same bytes on the wire as it did for the "good till cancelled" the CLI used to send.
//   yarn rust:test-market-order-tif   (needs the combined engine: yarn rust:build-wasm)
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { availableParallelism, tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, describe, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const run = promisify(execFile);
const here = (name) => fileURLToPath(new URL(name, import.meta.url));
const root = here('../..');
const tapes = mkdtempSync(join(tmpdir(), 'market-order-tif-'));
after(() => rmSync(tapes, { recursive: true, force: true }));

const venue = (symbol, amount, script, args = [], extra = {}) => ({ symbol, amount, script: `private-tape-${script}.mjs`, args, ...extra });
const okx = (name) => venue('BTCUSDT', 0.01, 'okx', ['--venue', name]);
const okxSpot = (name) => venue('BTCUSDT', 0.01, 'okx-spot', ['--venue', name]);
const orderly = (name) => venue('BTCUSDC', 0.01, 'orderly', ['--venue', name]);
const binance = (name, symbol, amount) => venue(symbol, amount, 'binance-variants', ['--venue', name]);
const bybit = (name, symbol, amount) => venue(symbol, amount, 'bybit-variants', ['--venue', name]);
const coinbase = (name, profile, symbol) =>
  venue(symbol, 0.01, 'coinbase', ['--venue', name, '--profile', profile, '--algorithm', 'EdDSA'], { venue: name });

// `refusedGtc`: the venue's adapter turned the old order away, so leaving the field out is what
// lets it through. `refuses`: the venue takes no market order in either form.
const VENUES = {
  apexomni: venue('BTCUSDT', 0.01, 'apexomni'),
  asterdex: venue('BTCUSDT', 0.01, 'asterdex'),
  'asterdex v3': venue('BTCUSDT', 0.01, 'asterdex', ['--v3'], { venue: 'asterdex' }),
  backpack: venue('SOL_USDC_PERP', 1, 'backpack'),
  binance: { ...venue('BTCUSDT', 0.01, ''), script: 'private-tape.mjs' },
  binanceinverse: binance('binanceinverse', 'BTCUSD_PERP', 1),
  binanceoptions: venue('BTC-261225-85000-C', 0.01, 'binanceoptions', [], { refuses: /accept limit orders only/ }),
  binancepm: binance('binancepm', 'BTCUSDT', 0.01),
  binancespot: binance('binancespot', 'BTCUSDT', 0.01),
  bingx: venue('BTCUSDT', 0.01, 'bingx'),
  bitget: venue('BTCUSDT', 0.01, 'bitget'),
  'bitget unified': venue('BTCUSDT', 0.01, 'bitget-uta', [], { venue: 'bitget' }),
  bitgetinverse: venue('BTCUSD', 1, 'bitgetinverse'),
  bitgetusdc: venue('BTCUSDC', 0.01, 'bitgetusdc'),
  bitrue: venue('E-BTC-USDT', 0.004, 'bitrue'),
  bitunix: venue('BTCUSDT', 0.01, 'bitunix'),
  blofin: venue('BTCUSDT', 1, 'blofin'),
  bybit: venue('BTCUSDT', 0.01, 'bybit'),
  bybitdemo: bybit('bybitdemo', 'BTCUSDT', 0.01),
  bybitinverse: bybit('bybitinverse', 'BTCUSD', 100),
  bybitspot: bybit('bybitspot', 'BTCUSDT', 0.01),
  hyrotrader: bybit('hyrotrader', 'BTCUSDT', 0.01),
  'coinbase intx': coinbase('coinbase', 'intx', 'BTC_USDC-PERPETUAL'),
  'coinbase cfm': { ...coinbase('coinbase', 'cfm', 'BTC-CDE'), amount: 1 },
  'coinbase spot': coinbase('coinbase', 'spot', 'BTC-USD'),
  coinbasespot: coinbase('coinbasespot', 'spot', 'BTC-USD'),
  cryptocom: venue('BTCUSD-PERP', 0.01, 'cryptocom'),
  derive: venue('ETHUSDC', 0.25, 'derive', [], { refusedGtc: /^Derive market orders execute immediately$/ }),
  grvt: venue('BTC_USDT_PERP', 0.01, 'grvt'),
  hyperliquid: venue('BTC-PERP', 0.25, 'hyperliquid'),
  hyperliquidspot: venue('PURR/USDC', 0.25, 'hyperliquidspot'),
  kraken: venue('PF_XBTUSD', 1, 'kraken'),
  krakenspot: venue('XBT/USD', 1, 'krakenspot'),
  kucoin: venue('BTCUSDT', 1, 'kucoin'),
  kucoinspot: venue('BTC-USDT', 0.01, 'kucoinspot'),
  lighter: venue('ETH', 1, 'lighter'),
  'lighter-robinhood': venue('ETH', 1, 'lighter', ['--venue', 'lighter-robinhood']),
  mexc: venue('BTCUSDT', 1, 'mexc'),
  okx: okx('okx'),
  okxdemo: okx('okxdemo'),
  okxeu: okx('okxeu'),
  okxeudemo: okx('okxeudemo'),
  okxspot: okxSpot('okxspot'),
  okxdemospot: okxSpot('okxdemospot'),
  orderly: orderly('orderly'),
  kodiakfi: orderly('kodiakfi'),
  mode: orderly('mode'),
  what: orderly('what'),
  woofi: orderly('woofi'),
  paradex: venue('BTC-USD-PERP', 0.01, 'paradex'),
  phemex: venue('BTCUSDT', 0.01, 'phemex'),
  polymarket: venue('fixture-Yes', 10, 'polymarket', [], { refuses: /only plain GTC limit orders/ }),
  txflow: venue('BTC-USDC', 0.1, 'txflow', [], { refusedGtc: /^TxFlow market orders use immediate execution$/ }),
  weex: venue('BTCUSDT', 0.01, 'weex'),
  woo: venue('BTCUSDT', 0.01, 'woo'),
};

const SHAPES = {
  buy: {},
  sell: { side: 'sell' },
  'buy with a stop and a target': { bracket: true },
  'reduce only': { side: 'sell', reduceOnly: true },
};

const wireOf = async (name, { venue: engine = name, ...entry }, tape, extra, shapes = Object.values(SHAPES)) => {
  const cases = shapes.map((shape) => [
    { symbol: entry.symbol, type: 'market', side: 'buy', amount: entry.amount, reduceOnly: false, ...shape, ...extra },
  ]);
  const { stdout } = await run(process.execPath, [
    here('market-order-request.mjs'), '--venue', engine, '--tape', tape, '--cases', JSON.stringify(cases),
    ...(process.env.RUST_REPLAY_CI_WASM ? ['--wasm', process.env.RUST_REPLAY_CI_WASM] : []),
  ], { cwd: root, maxBuffer: 64 << 20 });
  return JSON.parse(stdout);
};

const concurrency = Math.max(2, Math.floor(availableParallelism() / 2));
describe('market order without a time in force', { concurrency }, () => {
  for (const [name, entry] of Object.entries(VENUES)) test(name, async () => {
    const tape = join(tapes, `${name.replaceAll(' ', '-')}.jsonl`);
    await run(process.execPath, [here(entry.script), ...entry.args, '--out', tape], { cwd: root });
    // One process each: nonce counters live for a whole engine module.
    const [without, goodTillCancelled, doubled] = await Promise.all([
      wireOf(name, entry, tape),
      wireOf(name, entry, tape, { timeInForce: 'GoodTillCancel' }),
      wireOf(name, entry, tape, { amount: entry.amount * 2 }, [SHAPES.buy]),
    ]);
    if (process.env.MARKET_ORDER_TIF_REPORT) console.log(JSON.stringify({ name, without, goodTillCancelled, doubled }));
    if (entry.refuses) {
      for (const { outcome, wire } of [...without, ...goodTillCancelled]) {
        assert.match(outcome, entry.refuses);
        assert.deepEqual(wire, []);
      }
      return;
    }
    assert.equal(without[0].wire.length, 1, without[0].outcome);
    assert.notDeepEqual(without[0].wire, doubled[0].wire, 'the captured request does not carry the order');
    Object.keys(SHAPES).forEach((shape, i) => {
      if (!entry.refusedGtc || !without[i].wire.length) return assert.deepEqual(without[i], goodTillCancelled[i], shape);
      assert.match(goodTillCancelled[i].outcome, entry.refusedGtc, shape);
      assert.deepEqual(goodTillCancelled[i].wire, [], shape);
    });
  });
  test('covers every venue an account can use', () => {
    const covered = new Set(Object.entries(VENUES).map(([name, entry]) => entry.venue ?? name));
    // Spot fixtures and paper trading reach no exchange.
    const names = [...readFileSync(here('../hosts/wasm/js/venues.mjs'), 'utf8').matchAll(/^  '?([a-z-]+)'?: '[a-z]+',$/gm)]
      .map(([, name]) => name).filter((name) => !['bingxspot', 'paper'].includes(name));
    assert.ok(names.length > 40);
    assert.deepEqual(names.filter((name) => !covered.has(name)), []);
  });
});
