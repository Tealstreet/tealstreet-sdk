// Boots one venue's shipping engine from its account tape and reports exactly what it puts
// on the wire for each case. Nothing sent is answered or normalized. An order's `bracket`
// attaches a stop and a target ten percent either side of the last price.
//   node sdk-rs/harness/market-order-request.mjs --venue <v> --tape <file> [--wasm <pkg>] --cases '[[order]]'
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { setTimeout as realTimeout } from 'node:timers';
import { parseArgs } from 'node:util';
import { EngineHost, socketMessages } from '../hosts/wasm/js/host.mjs';
import { Frame, TickerState } from '../hosts/wasm/js/wire.mjs';
import { loadEngine } from './engine.mjs';
import { prepareRecordedHttp } from './recorded-http.mjs';
import { createReplayEntropy } from './replay-entropy.mjs';
import { ReplayClock, Tape, replayStoreReady } from './tape.mjs';
import { replayVenueOf } from './venues.mjs';

const { values } = parseArgs({
  options: { venue: { type: 'string' }, tape: { type: 'string' }, wasm: { type: 'string' }, cases: { type: 'string' } },
});
const venue = replayVenueOf(values.venue);
const bytes = readFileSync(values.tape);
const all = bytes.toString('utf8').split('\n').filter(Boolean).map((line) => JSON.parse(line));
const firstCommand = all.findIndex((record) => record.type === 'command');
// The account as it stood before its first command, with the reads that served it.
const records = all.filter((record, index) =>
  record.type === 'http'
    ? !(record.afterCommand > 0)
    : record.type !== 'command' && !record.afterCommand && (firstCommand < 0 || index < firstCommand));
const meta = all.find((record) => record.type === 'meta');
const config = all.find((record) => record.type === 'config');
const options = {
  ...venue.options,
  ...meta?.options,
  ...(typeof meta?.testnet === 'boolean' ? { testnet: meta.testnet } : {}),
  key: 'replay-key',
  secret: 'replay-secret',
  passphrase: 'replay-passphrase',
  ...venue.replayCredentials,
  ...config?.options,
};
const { WasmEngine } = await loadEngine(values.wasm);
const text = (body) => (typeof body === 'string' || body === undefined ? body : new TextDecoder().decode(body));

const entropy = () => createReplayEntropy(createHash('sha256').update(bytes).digest('hex'));

async function wireOf(orders) {
  // The same frozen clock and random source for every case, so nonces and signatures compare too.
  const random = entropy();
  Object.defineProperty(globalThis.crypto, 'getRandomValues', {
    configurable: true,
    value: (view) => {
      new Uint8Array(view.buffer, view.byteOffset, view.byteLength).set(random(view.byteLength));
      return view;
    },
  });
  Math.random = () => random(4).reduce((sum, byte) => (sum + byte) / 256, 0);
  const clock = new ReplayClock(meta?.epoch ?? 1_700_000_000_000, true, true);
  clock.install();
  const tape = new Tape(records, venue, true, 20_000, 'rust', [], options, { performance: true });
  let sending = false;
  let loaded = 0;
  let markets;
  const tickers = new TickerState();
  const wire = [];
  const transport = {
    now: () => Date.now(),
    webSocketHeaders: true,
    prepareHttp: prepareRecordedHttp,
    connect: (url, { onOpen, onMessage, onBinary, onClose }) => {
      const receive = venue.compressedTextSockets
        ? socketMessages(onMessage, (error) => { throw error; })
        : (data) => (typeof data === 'string' ? onMessage(data) : onBinary?.(data));
      const socket = tape.connect(url, onOpen, receive, onClose);
      return {
        send: (message) => {
          if (sending) wire.push({ url, body: text(message) });
          else tape.send(socket, message);
        },
        close: () => tape.close(socket),
      };
    },
    request: async ({ method, url, body, headers }) => {
      if (sending && tape.isWrite(method, url)) {
        wire.push({ method, url, headers, body: text(body) });
        return new Promise(() => {});
      }
      const response = tape.respond(method, url, body, headers);
      const chunks = async function* () { yield new TextEncoder().encode(response.body); };
      return { status: response.status, headers: response.headers ?? '', body: chunks() };
    },
    setTimeout: (fn, ms) => setTimeout(fn, ms),
    clearTimeout: (handle) => clearTimeout(handle),
  };
  const host = new EngineHost(new WasmEngine(venue.rust, JSON.stringify(options)), transport, {
    onLog: () => {},
    onFrame: (buffer) => {
      const frame = new Frame(buffer);
      loaded = frame.status()?.loaded ?? loaded;
      markets = frame.markets() ?? markets;
      tickers.apply(frame);
    },
  }, { entropy: entropy() });
  const lastPrice = (symbol) => {
    for (let i = 0; i < tickers.count; i++)
      if (markets.symbol(tickers.market[i]) === symbol) return tickers.columns.last[i];
    throw new Error(`${values.venue}: no price for ${symbol}`);
  };
  const withBracket = ({ bracket, ...order }) => {
    if (!bracket) return order;
    const away = (share) => Number((lastPrice(order.symbol) * share).toPrecision(3));
    return { ...order, stopLoss: away(0.9), takeProfit: away(1.1) };
  };
  const ready = async (account) => {
    const deadline = performance.now() + 15_000;
    for (;;) {
      host.flush();
      if (replayStoreReady(loaded, account)) return;
      if (performance.now() > deadline) throw new Error(`${values.venue}: the account did not load (${loaded})`);
      await new Promise((resolve) => realTimeout(resolve, 2));
    }
  };
  try {
    host.start();
    await tape.play(() => host.flush(), ready, undefined, clock);
    await clock.wait(ready(true), 'account readiness', 20_000);
    sending = true;
    let outcome = 'pending';
    host.command({ op: 'placeOrders', orders: orders.map(withBracket) }).then(
      () => { outcome = 'accepted'; },
      (error) => { outcome = String(error?.message ?? error); },
    );
    // Stop once something was sent and ten further steps add nothing to it.
    for (let quiet = 0, steps = 0; quiet < 10 && steps < 400 && outcome === 'pending'; steps++) {
      const before = wire.length;
      await clock.advance(clock.time - clock.epoch + 5);
      for (let turn = 0; turn < 5; turn++) await new Promise(setImmediate);
      quiet = wire.length && wire.length === before ? quiet + 1 : 0;
    }
    return { outcome, wire: [...wire] };
  } finally {
    host.dispose();
    clock.restore();
  }
}

const results = [];
for (const orders of JSON.parse(values.cases)) results.push(await wireOf(orders));
process.stdout.write(JSON.stringify(results), () => process.exit(0));
