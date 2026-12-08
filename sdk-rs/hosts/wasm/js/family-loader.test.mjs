import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { familyLoader, WASM_UNAVAILABLE_MESSAGE } from './family-loader.mjs';
import { ExchangeError } from './host.mjs';
import { venueFamilies, venueFamily } from './venues.mjs';

const fakeFamilies = () => {
  const imports = [];
  const inits = [];
  const importFamily = (family) => {
    imports.push(family);
    return { family, default: () => new Promise((resolve, reject) => inits.push({ family, resolve, reject })) };
  };
  return { imports, inits, load: familyLoader(importFamily) };
};

test('aliases and concurrent accounts share one initialization per family', async () => {
  const { imports, inits, load } = fakeFamilies();
  const loads = [load('bybit'), load('hyrotrader'), load('bybitspot'), load('okx')];
  await new Promise(setImmediate);
  assert.deepEqual(imports, ['bybit', 'okx']);
  for (const init of inits) init.resolve();
  const engines = await Promise.all(loads);
  assert.deepEqual(engines.map((engine) => engine.family), ['bybit', 'bybit', 'bybit', 'okx']);
  assert.equal(await load('bybitdemo'), engines[0]);
  assert.deepEqual(imports, ['bybit', 'okx']);
});

test('a failed initialization rejects its waiters and lets the next load retry', async () => {
  const { imports, inits, load } = fakeFamilies();
  const failure = new Error('compile failed');
  const first = [load('paradex'), load('paradex')];
  await new Promise(setImmediate);
  inits[0].reject(failure);
  for (const result of await Promise.allSettled(first)) assert.deepEqual(result, { status: 'rejected', reason: failure });
  const retry = load('paradex');
  await new Promise(setImmediate);
  inits[1].resolve();
  assert.equal((await retry).family, 'paradex');
  assert.deepEqual(imports, ['paradex', 'paradex']);
});

test('unknown venues reject typed before importing any engine', async () => {
  const { imports, load } = fakeFamilies();
  for (const venue of ['bitmex', 'bitmextestnet']) {
    await assert.rejects(load(venue), (error) => error instanceof ExchangeError
      && error.kind === 'unsupported' && error.outcome === 'notSent'
      && error.message === `unsupported Rust venue: ${venue}`);
  }
  assert.deepEqual(imports, []);
});

test('a retired venue beside a live one fails alone', async () => {
  const { imports, inits, load } = fakeFamilies();
  const settled = Promise.allSettled([load('bitmex'), load('binance')]);
  await new Promise(setImmediate);
  inits[0].resolve();
  const results = await settled;
  assert.equal(results[0].status, 'rejected');
  assert.equal(results[0].reason.kind, 'unsupported');
  assert.equal(results[1].status, 'fulfilled');
  assert.equal(results[1].value.family, 'binance');
  assert.deepEqual(imports, ['binance']);
});

test('a realm without WebAssembly refuses typed before importing, and does not cache the refusal', async (t) => {
  const { imports, inits, load } = fakeFamilies();
  const wasm = Object.getOwnPropertyDescriptor(globalThis, 'WebAssembly');
  t.after(() => Object.defineProperty(globalThis, 'WebAssembly', wasm));
  delete globalThis.WebAssembly;
  assert.equal(typeof WebAssembly, 'undefined');
  for (const venue of ['bybit', 'bybit']) {
    await assert.rejects(load(venue), (error) => error instanceof ExchangeError
      && error.kind === 'unsupported' && error.outcome === 'notSent'
      && error.causeCode === 'WASM_UNAVAILABLE' && error.message === WASM_UNAVAILABLE_MESSAGE);
  }
  assert.deepEqual(imports, []);
  // An unknown venue keeps its own refusal ahead of the environment check.
  await assert.rejects(load('bitmex'), (error) => error.message === 'unsupported Rust venue: bitmex');
  Object.defineProperty(globalThis, 'WebAssembly', wasm);
  const retry = load('bybit');
  await new Promise(setImmediate);
  inits[0].resolve();
  assert.equal((await retry).family, 'bybit');
  assert.deepEqual(imports, ['bybit']);
});

test('every family is a Cargo feature, a web import and a host venue name', () => {
  const cargo = readFileSync(new URL('../Cargo.toml', import.meta.url), 'utf8');
  const features = cargo.slice(cargo.indexOf('[features]'), cargo.indexOf('[dependencies]'));
  const web = readFileSync(new URL('./engine.web.mjs', import.meta.url), 'utf8');
  const host = readFileSync(new URL('../../../registry/src/lib.rs', import.meta.url), 'utf8');
  for (const family of venueFamilies) {
    assert.match(features, new RegExp(`^${family} = \\[`, 'm'), `${family} feature`);
    assert.ok(web.includes(`case '${family}': return import('../pkg/web/${family}/safe_cex_wasm.js');`), `${family} import`);
  }
  // Every venue the host constructs maps to a family, and every mapped venue is constructed.
  const constructed = [...host.matchAll(/^\s+((?:"[a-z-]+"\s*\|\s*)*"[a-z-]+")\s*=>/gm)]
    .flatMap((match) => match[1].match(/"[a-z-]+"/g).map((name) => name.slice(1, -1)));
  for (const venue of constructed) assert.doesNotThrow(() => venueFamily(venue), venue);
});
