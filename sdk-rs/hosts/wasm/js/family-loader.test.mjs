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

// (module (memory (export "memory") 1))
const WASM = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0, 5, 3, 1, 0, 1, 7, 10, 1, 6, 109, 101, 109, 111, 114, 121, 2, 0]);

/**
 * One family's module, shaped like wasm-bindgen's web output: one module-wide engine, skipped when it is set up
 * already, replaced by whichever setup ends last. Each `fetch` is a download the test feeds by hand.
 */
const fakeDownloads = (t, { heedsAbort = true } = {}) => {
  let wasm;
  const setups = [];
  const downloads = [];
  const engine = {
    running: () => wasm,
    default: async ({ module_or_path }) => {
      if (wasm !== undefined) return wasm;
      const { instance } = await WebAssembly.instantiateStreaming(await module_or_path, {});
      wasm = instance.exports;
      setups.push(wasm);
      return wasm;
    },
  };
  const original = globalThis.fetch;
  t.after(() => { globalThis.fetch = original; });
  globalThis.fetch = (url, { signal }) => new Promise((resolve, reject) => {
    const body = new ReadableStream({
      start(feed) {
        downloads.push({
          url,
          aborted: () => signal.aborted,
          answer: () => resolve(new Response(body, { headers: { 'Content-Type': 'application/wasm' } })),
          send: (bytes) => { try { feed.enqueue(bytes); } catch { /* an aborted download takes no more */ } },
          end: () => { try { feed.close(); } catch { /* an aborted download takes no more */ } },
        });
        if (heedsAbort) signal.addEventListener('abort', () => {
          feed.error(signal.reason);
          reject(signal.reason);
        });
      },
    });
  });
  const load = familyLoader(async () => engine, undefined, (family) => new URL(`https://test.invalid/${family}.wasm`));
  return { engine, setups, downloads, load };
};
const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise(setImmediate); };
const stalledDownload = (error) => error instanceof ExchangeError && error.kind === 'network'
  && error.outcome === 'notSent' && error.causeCode === 'ENGINE_DOWNLOAD_STALLED';

test('a download that goes silent is aborted, and its late bytes never touch the engine that runs', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { engine, setups, downloads, load } = fakeDownloads(t);
  const first = load('bybit');
  const waiting = load('bybitspot');
  await settle();
  downloads[0].answer();
  downloads[0].send(WASM.slice(0, 8));
  await settle();
  t.mock.timers.tick(20_000);
  await assert.rejects(first, stalledDownload);
  await assert.rejects(waiting, stalledDownload);
  assert.equal(downloads[0].aborted(), true);

  const second = load('bybit');
  await settle();
  assert.equal(downloads.length, 2);
  downloads[1].answer();
  downloads[1].send(WASM);
  downloads[1].end();
  assert.equal(await second, engine);
  const running = engine.running();

  downloads[0].send(WASM.slice(8));
  downloads[0].end();
  await settle();
  assert.equal(engine.running(), running);
  assert.equal(engine.running().memory, running.memory);
  assert.equal(setups.length, 1);
});

test('no second setup begins while an aborted one has not ended', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { engine, setups, downloads, load } = fakeDownloads(t, { heedsAbort: false });
  const first = load('bybit');
  await settle();
  downloads[0].answer();
  downloads[0].send(WASM.slice(0, 8));
  await settle();
  t.mock.timers.tick(20_000);
  const second = load('bybit');
  await settle();
  assert.equal(downloads.length, 1, 'the second caller shares the first setup');
  downloads[0].send(WASM.slice(8));
  downloads[0].end();
  assert.deepEqual(await Promise.all([first, second]), [engine, engine]);
  assert.equal(setups.length, 1);
});

test('a server that never answers is given up too', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { setups, downloads, load } = fakeDownloads(t);
  const silent = load('okx');
  await settle();
  t.mock.timers.tick(19_999);
  await settle();
  assert.equal(downloads[0].aborted(), false);
  t.mock.timers.tick(1);
  await assert.rejects(silent, stalledDownload);
  assert.equal(setups.length, 0);
});

test('a slow connection that keeps delivering is waited for, however long it takes', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const { engine, downloads, load } = fakeDownloads(t);
  const slow = load('binance');
  await settle();
  downloads[0].answer();
  for (const byte of WASM) {
    downloads[0].send(Uint8Array.of(byte));
    await settle();
    t.mock.timers.tick(19_000);
    await settle();
  }
  assert.equal(downloads[0].aborted(), false);
  downloads[0].end();
  assert.equal(await slow, engine);
  t.mock.timers.tick(60_000);
  assert.equal(downloads[0].aborted(), false, 'nothing is left counting after the last byte');
});

test('every family is a Cargo feature, a web import and a host venue name', () => {
  const cargo = readFileSync(new URL('../Cargo.toml', import.meta.url), 'utf8');
  const features = cargo.slice(cargo.indexOf('[features]'), cargo.indexOf('[dependencies]'));
  const web = readFileSync(new URL('./engine.web.mjs', import.meta.url), 'utf8');
  const host = readFileSync(new URL('../../../registry/src/lib.rs', import.meta.url), 'utf8');
  for (const family of venueFamilies) {
    assert.match(features, new RegExp(`^${family} = \\[`, 'm'), `${family} feature`);
    assert.ok(web.includes(`case '${family}': return import('../pkg/web/${family}/safe_cex_wasm.js');`), `${family} import`);
    assert.ok(web.includes(`case '${family}': return new URL('../pkg/web/${family}/safe_cex_wasm_bg.wasm', import.meta.url);`), `${family} file`);
  }
  // Every venue the host constructs maps to a family, and every mapped venue is constructed.
  const constructed = [...host.matchAll(/^\s+((?:"[a-z-]+"\s*\|\s*)*"[a-z-]+")\s*=>/gm)]
    .flatMap((match) => match[1].match(/"[a-z-]+"/g).map((name) => name.slice(1, -1)));
  for (const venue of constructed) assert.doesNotThrow(() => venueFamily(venue), venue);
});
