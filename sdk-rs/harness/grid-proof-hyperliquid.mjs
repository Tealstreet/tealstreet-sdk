// Manual credentialed probe for the grid strategy: how Hyperliquid treats a level and the
// stop attached to it (`normalTpsl`). Read-only unless `--live` is given; tests inject a
// scripted venue. Never run in CI against an account.
//
// Every check ends as `shown`, `failed` or `unproven`. A case the market did not produce is
// `unproven`, never a pass.
import { mkdirSync, openSync, writeSync, closeSync } from 'node:fs';
import { randomBytes } from 'node:crypto';
import { dirname, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';
import { setTimeout as delay } from 'node:timers/promises';
import { EngineHost } from '../hosts/wasm/js/host.mjs';
import { prepareFetch } from '../hosts/wasm/js/managed-http.mjs';
import { LOADED_FLAG } from '../hosts/wasm/js/wire.mjs';
import { gateTransport } from './gate-transport.mjs';
import { loadEngine } from './engine.mjs';
import { accountSnapshot, fencedTransport, readCredentials } from './live-smoke.mjs';
import { liveSmokeProfile } from './live-smoke-venues.mjs';

/** The grid's client-ID marker ("tsgd"): the eight hex digits an attached stop inherits. */
export const MARKER = '0x74736764';
// Fixed in code: no flag or environment variable raises them.
export const MAX_ORDER_NOTIONAL = 100;
export const MAX_CASE_NOTIONAL = 200;
/** Above the venue's $10 minimum with room for a price move while the order is built. */
const MIN_NOTIONAL = 12;
/** As large as the caps allow, stop price included: more of a level is left to rest. */
const PARTIAL_NOTIONAL = 88;
/** Scans without a usable market before a case gives up; a scan is not an attempt. */
const EMPTY_SCANS = 10;
const SCAN_MS = 15_000;
const READ_MS = 1_000;
/** `activeAssetData` and the open-order lists weigh 20 each of 1,200 a minute, shared with the engine. */
const HEAVY_READ_MS = 3_000;
const SETTLE_MS = 20_000;

/** Contract section 12, "Step 1 must show". */
export const CHECKS = {
  'limit-found': 'A limit is found by our client ID',
  'limit-found-dropped': 'A limit is found by our client ID after its reply is dropped',
  'stop-found': 'A stop is found by our client ID',
  'stop-found-dropped': 'A stop is found by our client ID after its reply is dropped',
  'close-found': 'A reduce-only market is found by our client ID',
  'close-found-dropped': 'A reduce-only market is found by our client ID after its reply is dropped',
  'flat-standing': 'What happens to standing stops when the position goes flat',
  'attached-waiting': 'An attached stop is found by our client ID while waiting, with our marker',
  'cancel-unfilled': 'Cancelling an unfilled level also removes its waiting stop',
  'several-levels': 'Several levels with attached stops rest beside closing orders',
  'order-limit-count': 'How many orders the venue counts against its limit',
  'stop-after-partial': "A post-only level's stop after a partial fill, with no client connected",
  'stop-after-full': "A post-only level's stop after a full fill, with no client connected",
  'attached-live': 'An attached stop is found by our client ID once live, with our marker',
  'cancel-live-stop': 'A plain cancel of a live attached stop whose level has filled',
  'flat-attached': 'What happens to a live attached stop when the position goes flat',
  'cancel-partial': 'What happens to the stop when a partly filled level is cancelled',
  'attached-fires': 'An attached stop fires once its level has filled, in part or whole',
  'remainder-when-stop-fires': "What happens to a partly filled level's remainder when its stop fires",
  'late-fill-stop': 'An untouched level filling with mark already past its stop: does the stop fire at once',
};

export const CASES = {
  lookup: ['limit-found', 'limit-found-dropped', 'stop-found', 'stop-found-dropped', 'close-found', 'close-found-dropped', 'flat-standing'],
  waiting: ['attached-waiting', 'cancel-unfilled'],
  ladder: ['several-levels', 'order-limit-count'],
  fills: ['stop-after-partial', 'stop-after-full', 'attached-live', 'cancel-live-stop', 'flat-attached'],
  'partial-cancel': ['cancel-partial'],
  'stop-fires': ['attached-fires', 'remainder-when-stop-fires'],
  'late-fill': ['late-fill-stop'],
};

/** A refusal of this tool, safe to print: its text is a code constant. */
export class ProofRefusal extends Error {}
const refuse = (code) => { throw new ProofRefusal(code); };

// ---------------------------------------------------------------- prices and sizes

/** Hyperliquid perps: five significant figures and at most `6 - szDecimals` decimals. */
export function priceDecimals(price, szDecimals) {
  if (!(price > 0) || !Number.isInteger(szDecimals)) refuse('invalid-price');
  return Math.max(0, Math.min(6 - szDecimals, 4 - Math.floor(Math.log10(price))));
}
export const tickOf = (price, szDecimals) => Number(`1e-${priceDecimals(price, szDecimals)}`);
const snap = (price, szDecimals, round) => {
  const places = priceDecimals(price, szDecimals);
  // The nudge keeps an exact multiple from landing one tick away in binary.
  const ticks = price * 10 ** places;
  const near = Math.round(ticks);
  return Number(((Math.abs(ticks - near) < 1e-6 ? near : round(ticks)) / 10 ** places).toFixed(places));
};
export const priceDown = (price, szDecimals) => snap(price, szDecimals, Math.floor);
export const priceUp = (price, szDecimals) => snap(price, szDecimals, Math.ceil);

/** The smallest lot-aligned size worth at least `notional` at `price`. */
export function sizeFor(notional, price, szDecimals) {
  const scale = 10 ** szDecimals;
  const size = Number((Math.ceil((notional / price) * scale - 1e-9) / scale).toFixed(szDecimals));
  if (!(size > 0) || !Number.isFinite(size)) refuse('invalid-size');
  return size;
}
const sum = (a, b, szDecimals) => Number((a + b).toFixed(szDecimals));

// ---------------------------------------------------------------- venue reads

const OPEN = new Set(['open', 'triggered', 'waitingForFill', 'waitingForTrigger']);
/** One `orderStatus` answer, reduced to what the checks compare. */
export function readStatus(answer) {
  if (answer?.status !== 'order' || !answer.order?.order) return { found: false, state: String(answer?.status ?? 'malformed') };
  const row = answer.order.order, state = String(answer.order.status);
  const size = Number(row.origSz), left = Number(row.sz);
  return { found: true, state, at: answer.order.statusTimestamp, oid: row.oid, cloid: row.cloid ?? undefined, size, left,
    filled: state === 'filled' ? size : Math.max(0, size - left),
    trigger: Number(row.triggerPx) || undefined, isTrigger: Boolean(row.isTrigger), reduceOnly: Boolean(row.reduceOnly),
    // The venue calls a waiting stop `open` too (live, 2026-12-22), so its own wording is kept.
    condition: row.triggerCondition, kind: row.orderType,
    children: (row.children ?? []).map((child) => child.cloid).filter(Boolean) };
}
/** Open orders with each level's waiting children listed after it, once each. */
export function flattenOrders(rows) {
  const seen = new Map();
  const add = (row, parent) => {
    if (!seen.has(row.oid)) seen.set(row.oid, { oid: row.oid, cloid: row.cloid ?? undefined, coin: row.coin,
      reduceOnly: Boolean(row.reduceOnly), isTrigger: Boolean(row.isTrigger), parent });
    for (const child of row.children ?? []) add(child, row.cloid ?? String(row.oid));
  };
  // Top-level rows first, so a live child keeps its own row and not its parent's.
  for (const row of rows) add({ ...row, children: [] });
  for (const row of rows) for (const child of row.children ?? []) add(child, row.cloid ?? String(row.oid));
  return [...seen.values()];
}

/** Public and account `/info` reads. They carry an address and no signature. */
export function createReads({ request, origin, user, sleep = delay }) {
  const info = async (body) => {
    for (let attempt = 0; ; attempt++) {
      let failure;
      try {
        const response = await request({ method: 'POST', url: `${origin}/info`,
          headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
        const text = await bodyText(response.body);
        if (response.status === 200) return JSON.parse(text);
        failure = `info-read-http-${Number(response.status)}`;
        if (response.status !== 429 && response.status < 500) refuse(failure);
      } catch (error) {
        if (error instanceof ProofRefusal) throw error;
        failure ??= 'info-read-failed';
      }
      if (attempt === 4) refuse(failure);
      await sleep(1_000 * 2 ** attempt);
    }
  };
  return {
    status: async (cloid) => readStatus(await info({ type: 'orderStatus', user, oid: cloid })),
    frontendOrders: () => info({ type: 'frontendOpenOrders', user }),
    openOrders: () => info({ type: 'openOrders', user }),
    /** What an order traded. A cancelled order's `sz` does not say. */
    traded: async (oid) => (await info({ type: 'userFills', user })).filter((fill) => fill.oid === oid)
      .reduce((total, fill) => total + Number(fill.sz), 0),
    rateLimit: () => info({ type: 'userRateLimit', user }),
    positions: async () => (await info({ type: 'clearinghouseState', user })).assetPositions
      .map(({ position }) => ({ coin: position.coin, size: Number(position.szi), entry: Number(position.entryPx) }))
      .filter((position) => position.size !== 0),
    markets: async () => {
      const [meta, contexts] = await info({ type: 'metaAndAssetCtxs' });
      return meta.universe.map((row, i) => ({ coin: row.name, szDecimals: row.szDecimals, delisted: Boolean(row.isDelisted),
        mark: Number(contexts[i].markPx), volume: Number(contexts[i].dayNtlVlm) }));
    },
    book: async (coin) => {
      const { levels } = await info({ type: 'l2Book', coin });
      const top = (side) => side?.[0] && { price: Number(side[0].px), size: Number(side[0].sz) };
      return { bid: top(levels[0]), ask: top(levels[1]) };
    },
    mark: async (coin) => {
      const answer = await info({ type: 'activeAssetData', user, coin });
      const mark = Number(answer.markPx);
      return mark > 0 ? mark : refuse('mark-unavailable');
    },
  };
}
async function bodyText(body) {
  if (typeof body === 'string') return body;
  if (body instanceof Uint8Array || body instanceof ArrayBuffer) return new TextDecoder().decode(body);
  const decoder = new TextDecoder();
  let text = '';
  for await (const chunk of body ?? []) text += decoder.decode(chunk, { stream: true });
  return text + decoder.decode();
}

// ---------------------------------------------------------------- the write tap

/**
 * Sees every order the engine sends, and can lose one reply. The venue has answered in full
 * before the reply is lost, so the order's fate is settled and only the engine is unaware.
 * Signatures and nonces never leave this function.
 */
export function tapWrites(live) {
  const sent = new Map();
  let drop = false;
  const observe = (url, body) => {
    if (new URL(url).pathname !== '/exchange') return false;
    let action;
    try { ({ action } = JSON.parse(typeof body === 'string' ? body : new TextDecoder().decode(body))); } catch { refuse('unreadable-write'); }
    if (action?.type !== 'order') return false;
    let parent;
    for (const wire of action.orders) {
      const record = sent.get(wire.c) ?? { cloid: wire.c, sends: 0, grouping: action.grouping, asset: wire.a, buy: wire.b,
        price: Number(wire.p), size: Number(wire.s), reduceOnly: wire.r, tif: wire.t.limit?.tif,
        trigger: wire.t.trigger && Number(wire.t.trigger.triggerPx), parent };
      record.sends++;
      sent.set(wire.c, record);
      if (action.grouping === 'normalTpsl') parent ??= wire.c;
    }
    const lost = drop;
    drop = false;
    return lost;
  };
  const lose = async (response) => {
    await bodyText((await response).body);
    throw new Error('reply dropped by the proof tool');
  };
  return {
    sent,
    /** Lose the reply to the next order action. */
    dropNext() { drop = true; },
    transport: {
      ...live,
      prepareHttp: typeof live.prepareHttp !== 'function' ? undefined : async (request) => {
        const prepared = await live.prepareHttp(request);
        return { expiresAt: prepared.expiresAt, cancel: () => prepared.cancel?.(), bind(packet) {
          const bound = prepared.bind(packet);
          return { ready: () => bound.ready?.() ?? true, cancel: () => bound.cancel?.(), dispatch() {
            const lost = observe(packet.url, packet.body);
            const response = bound.dispatch();
            return lost ? lose(response) : response;
          } };
        } };
      },
      request(request) {
        const lost = observe(request.url, request.body);
        const response = live.request(request);
        return lost ? lose(response) : response;
      },
    },
  };
}

// ---------------------------------------------------------------- the engine port

const REQUIRED = LOADED_FLAG.MARKETS | LOADED_FLAG.ORDERS | LOADED_FLAG.POSITIONS;
/** The SDK engine as a grid would use it. `stop()` leaves nothing of ours connected. */
export function createEnginePort({ transport, options, WasmEngine, timeoutMs = 30_000 }) {
  const tap = tapWrites(transport);
  let host, flushing;
  const flush = () => {
    host.flush();
    flushing = setTimeout(flush, 25);
  };
  const bounded = async (work, stage) => {
    const timer = new AbortController();
    try {
      return await Promise.race([work, delay(timeoutMs, undefined, { signal: timer.signal }).then(() => refuse(`timeout-${stage}`))]);
    } finally { timer.abort(); }
  };
  const command = (body) => host ? bounded(host.command(body), body.op) : refuse('engine-not-connected');
  let symbols = new Map();
  const symbolOf = (coin) => symbols.get(coin) ?? refuse('market-not-found');
  return {
    sent: tap.sent,
    dropNext: tap.dropNext,
    get connected() { return host !== undefined; },
    async start() {
      if (host) return;
      host = new EngineHost(new WasmEngine('hyperliquid', JSON.stringify(options)), tap.transport,
        // Venue logs can echo request bodies.
        { onFrame() {}, onLog() {} });
      host.start();
      flush();
      const end = performance.now() + timeoutMs;
      for (;;) {
        const { status, markets } = accountSnapshot(host.snapshot());
        if (((status?.loaded ?? 0) & REQUIRED) === REQUIRED) { symbols = new Map(markets.map((row) => [row.id, row.symbol])); return; }
        if (performance.now() > end) refuse('timeout-connect');
        await delay(25);
      }
    },
    async stop() {
      if (!host) return;
      clearTimeout(flushing);
      host.flush();
      host.dispose();
      host = undefined;
    },
    place: ({ coin, ...order }) => command({ op: 'placeOrders', orders: [{ symbol: symbolOf(coin), ...order }] }),
    async cancel(orders) {
      // The engine refuses a whole batch over one ID it has not seen, so only seen ones are sent.
      const end = performance.now() + 5_000;
      for (;;) {
        if (!host) refuse('engine-not-connected');
        const seen = new Set(accountSnapshot(host.snapshot()).allOrders.map((row) => row.id));
        const ids = orders.map(({ oid }) => String(oid)).filter((id) => seen.has(id));
        if (ids.length === orders.length || (ids.length && performance.now() > end)) return command({ op: 'cancelOrders', ids });
        if (performance.now() > end) refuse('cancel-not-sent');
        await delay(50);
      }
    },
    lookup: (coin, cloid) => command({ op: 'findOrderByClientOrderId', symbol: symbolOf(coin), clientOrderId: cloid }),
  };
}

// ---------------------------------------------------------------- market choice

const LIQUID = 300_000;
/** Live markets by volume, with their books. `/info` weighs an `l2Book` 2 of 1,200 a minute. */
async function busyBooks(reads, count) {
  const markets = (await reads.markets()).filter((row) => !row.delisted && row.mark > 0 && row.volume >= LIQUID)
    .sort((a, b) => b.volume - a.volume).slice(0, count);
  const rows = [];
  for (let i = 0; i < markets.length; i += 10) rows.push(...await Promise.all(markets.slice(i, i + 10)
    .map(async (market) => ({ ...market, ...await reads.book(market.coin) }))));
  return rows.filter(({ bid, ask }) => bid && ask && bid.price < ask.price);
}
/** Picks from a scan, then again from a fresh read of that one market: a scan takes seconds. */
async function choose(reads, pick, count) {
  const found = pick(await busyBooks(reads, count));
  if (!found) return undefined;
  const [book, mark] = await Promise.all([reads.book(found.coin), reads.mark(found.coin)]);
  return book.bid && book.ask && book.bid.price < book.ask.price ? pick([{ ...found, ...book, mark }]) : undefined;
}
/** A market whose best ask one small order can take whole, leaving a remainder resting. */
export function thinAsk(rows, { stopBelowAsk = false } = {}) {
  return rows.map((row) => ({ ...row, askNotional: row.ask.price * row.ask.size }))
    .filter((row) => row.askNotional >= MIN_NOTIONAL && row.askNotional + MIN_NOTIONAL <= PARTIAL_NOTIONAL &&
      (!stopBelowAsk || row.mark < priceDown(row.ask.price - tickOf(row.ask.price, row.szDecimals), row.szDecimals)))
    .sort((a, b) => a.askNotional - b.askNotional)[0];
}
/** Quiet markets, least traded first, with room for a level that is alone at the best bid. */
export function quietBids(rows) {
  return rows.flatMap((row) => {
    const level = priceUp(row.bid.price + tickOf(row.bid.price, row.szDecimals), row.szDecimals);
    return level < row.ask.price ? [{ ...row, level }] : [];
  }).sort((a, b) => a.volume - b.volume);
}
/** A market with room between mark and ask for a level whose stop sits just under mark. */
export function wideSpread(rows) {
  return rows.flatMap((row) => {
    const tick = tickOf(row.ask.price, row.szDecimals);
    const level = priceDown(row.ask.price - tick, row.szDecimals);
    // Strictly below mark: the stop must not be past at placement.
    let stop = priceDown(row.mark, row.szDecimals);
    if (stop >= row.mark) stop = priceDown(row.mark - tick, row.szDecimals);
    return level > row.bid.price && stop < level ? [{ ...row, level, stop, room: (level - stop) / tick }] : [];
  }).sort((a, b) => b.volume - a.volume)[0];
}

// ---------------------------------------------------------------- the run

export async function runGridProof({ port, reads, coin = 'ETH', cases = Object.keys(CASES), attempts = 10, waitMs = 120_000,
  write = () => {}, signal, sleep = delay, now = () => Date.now(), mint = mintCloid }) {
  const results = new Map(cases.flatMap((name) => CASES[name]).map((id) => [id,
    { id, requirement: CHECKS[id], status: 'unproven', answer: 'not observed', evidence: [] }]));
  const record = (type, fields) => write({ t: now(), type, ...fields });
  const settle = (id, status, answer, evidence) => {
    const row = results.get(id);
    if (!row) return;
    row.evidence.push(evidence);
    record('check', { id, status, answer, evidence });
    // The first proof stands, and a later contradiction must not be hidden by it.
    if (row.status === 'unproven' || status === 'failed') Object.assign(row, { status, answer });
    else if (status === 'shown' && row.status === 'shown' && row.answer !== answer) row.answer += `; also seen: ${answer}`;
  };
  const wants = (...ids) => ids.some((id) => results.get(id)?.status === 'unproven');
  const live = () => { if (signal?.aborted) refuse('interrupted'); };
  const pause = async (ms) => { live(); await sleep(ms); live(); };
  const until = async (probe, ms, every = READ_MS) => {
    const end = now() + ms;
    for (;;) {
      const value = await probe();
      if (value) return value;
      if (now() >= end) return undefined;
      await pause(every);
    }
  };

  let opened = 0, wrote = false;
  /** Orders placed since the last clean account, each to be proven ended by its own ID. */
  const unsettled = new Set();
  const place = async (order, { drop = false } = {}) => {
    live();
    const cloid = mint();
    const worth = order.amount * (order.price ?? order.near);
    if (!(worth > 0) || worth > MAX_ORDER_NOTIONAL) refuse('order-cap-exceeded');
    if (!order.reduceOnly) {
      if (opened + worth > MAX_CASE_NOTIONAL) refuse('case-cap-exceeded');
      opened += worth;
    }
    const { near, ...wire } = order;
    if (drop) port.dropNext();
    wrote = true;
    unsettled.add(cloid);
    let reply;
    try { await port.place({ ...wire, clientOrderId: cloid }); reply = 'accepted'; }
    catch (error) {
      if (error instanceof ProofRefusal) throw error;
      reply = error?.outcome === 'unknown' ? 'unknown' : error?.outcome === 'notSent' ? 'notSent' : 'rejected';
      record('place-refused', { cloid, outcome: reply, message: String(error?.message).slice(0, 200) });
    }
    const wires = [...port.sent.values()];
    const child = wires.find((row) => row.parent === cloid)?.cloid;
    if (child) unsettled.add(child);
    record('place', { cloid, child, reply, order: wire, sends: port.sent.get(cloid)?.sends ?? 0 });
    return { cloid, child, reply };
  };
  const lookups = async (market, cloid) => {
    const venue = await until(async () => { const row = await reads.status(cloid); return row.found && row; }, 10_000) || await reads.status(cloid);
    let sdk;
    try { const row = await port.lookup(market, cloid); sdk = { found: row?.found === true, status: row?.order?.status }; }
    catch (error) { if (error instanceof ProofRefusal) throw error; sdk = { found: false, error: true }; }
    return { venue, sdk };
  };
  const foundBy = (id, { venue, sdk }, extra = {}) => {
    const evidence = { venue, sdk, ...extra };
    if (extra.wrongMarker) settle(id, 'failed', 'found, without our marker', evidence);
    else if (venue.found && sdk.found) settle(id, 'shown', `found (${venue.state})`, evidence);
    else if (venue.found) settle(id, 'failed', `the venue finds it (${venue.state}), the SDK lookup does not`, evidence);
    else settle(id, 'failed', `not found (${venue.state})`, evidence);
  };
  /** After a lost reply the engine holds new orders until it has read the account afresh. */
  const reconnect = async () => { await port.stop(); await port.start(); };
  const ours = (row) => row.cloid !== undefined && port.sent.has(row.cloid);
  const cancelLevel = async (market, cloid) => {
    const row = await reads.status(cloid);
    if (!row.found || !OPEN.has(row.state)) return row;
    try { await port.cancel([{ coin: market, oid: row.oid }]); } catch (error) {
      if (error instanceof ProofRefusal) throw error;
      // A cancel that never left says nothing about the venue.
      if (!['unknown', 'rejected'].includes(error?.outcome)) refuse('cancel-not-sent');
      record('cancel-refused', { cloid, message: String(error?.message).slice(0, 200) });
    }
    return await until(async () => { const next = await reads.status(cloid); return !OPEN.has(next.state) && next; }, 10_000) || reads.status(cloid);
  };
  const positionOn = async (market) => (await reads.positions()).find((row) => row.coin === market)?.size ?? 0;

  /** Back to no position and none of our orders. Runs even after an interrupt. */
  const clean = async (market) => {
    const end = now() + 90_000;
    let pending;
    const cancel = async (rows) => {
      try { await port.cancel(rows); }
      catch {
        // The next read decides. A fresh engine reads the open orders again.
        await port.stop();
        await port.start();
      }
    };
    await port.start();
    for (;;) {
      const mine = flattenOrders(await reads.frontendOrders()).filter(ours);
      const levels = mine.filter((row) => !row.isTrigger);
      const size = await positionOn(market.coin);
      if (!mine.length && size === 0) {
        // Two reads apart: a fill can land between the order read and the position read.
        await sleep(READ_MS);
        // The open-order lists may omit a waiting stop, so each order is also asked for by ID.
        const left = [];
        for (const cloid of unsettled) {
          const row = await reads.status(cloid);
          if (row.found && OPEN.has(row.state)) left.push({ coin: market.coin, oid: row.oid });
          else unsettled.delete(cloid);
        }
        if (!left.length && !flattenOrders(await reads.frontendOrders()).some(ours) && await positionOn(market.coin) === 0) { opened = 0; return true; }
        if (now() > end) return false;
        if (left.length) await cancel(left);
        continue;
      }
      if (now() > end) return false;
      if (levels.length) await cancel(levels);
      else if (size !== 0) {
        // One close at a time: a second is sent only once the first has ended.
        const last = pending && await reads.status(pending);
        if (!last || (last.found && !OPEN.has(last.state))) {
          const { bid, ask } = await reads.book(market.coin);
          const near = size > 0 ? bid.price : ask.price;
          if (Math.abs(size) * near > MAX_CASE_NOTIONAL * 1.2) return false;
          pending = mint();
          try { await port.place({ coin: market.coin, type: 'market', side: size > 0 ? 'sell' : 'buy', amount: Math.abs(size), reduceOnly: true, clientOrderId: pending }); }
          catch (error) { if (error?.outcome === 'notSent' || error?.outcome === 'rejected') pending = undefined; }
        }
      } else await cancel(mine);
      await sleep(HEAVY_READ_MS);
    }
  };

  const marketOf = async (name) => (await reads.markets()).find((row) => row.coin === name && !row.delisted) ?? refuse('market-not-found');
  const quote = async (market) => {
    const { bid, ask } = await reads.book(market.coin);
    return bid && ask ? { ...market, bid, ask } : refuse('empty-book');
  };
  const level = (market, price, stop, notional, extra = { timeInForce: 'PostOnly' }) => ({ coin: market.coin, type: 'limit', side: 'buy',
    price, stopLoss: stop, amount: sizeFor(notional, Math.min(price, stop), market.szDecimals), ...extra });
  const down = (market, fraction) => priceDown(market.bid.price * (1 - fraction), market.szDecimals);
  const childOf = (placed) => placed.child ?? refuse('no-attached-stop-sent');
  const markerOf = (cloid) => ({ wrongMarker: cloid?.slice(0, 10) !== MARKER });
  /** A live stop, or its end state, once the venue has stopped changing it. */
  const childState = async (cloid) => await until(async () => {
    const row = await reads.status(cloid);
    return row.found && row.state !== 'waitingForFill' && row;
  }, 8_000) || reads.status(cloid);
  const openPosition = async (market, amount) => {
    const placed = await place({ coin: market.coin, type: 'market', side: 'buy', amount, near: market.ask.price });
    if (!await until(async () => await positionOn(market.coin) > 0, SETTLE_MS)) refuse(`position-not-opened-${placed.reply}`);
    return positionOn(market.coin);
  };

  const runs = {
    async lookup(market) {
      let quoted = await quote(market);
      for (const drop of [false, true]) {
        const suffix = drop ? '-dropped' : '';
        const price = down(quoted, 0.1);
        const placed = await place({ coin: market.coin, type: 'limit', side: 'buy', price, amount: sizeFor(MIN_NOTIONAL, price, market.szDecimals) }, { drop });
        foundBy(`limit-found${suffix}`, await lookups(market.coin, placed.cloid), { reply: placed.reply, sends: port.sent.get(placed.cloid)?.sends });
        await cancelLevel(market.coin, placed.cloid);
        if (drop) await reconnect();
      }
      quoted = await quote(market);
      const half = sizeFor(MIN_NOTIONAL * 1.05, quoted.bid.price, market.szDecimals);
      await openPosition(quoted, sum(half, half, market.szDecimals));
      const stops = [];
      for (const drop of [false, true]) {
        const placed = await place({ coin: market.coin, type: 'stop_market', side: 'sell', price: down(quoted, 0.1),
          amount: sum(half, half, market.szDecimals), reduceOnly: true }, { drop });
        stops.push(placed.cloid);
        foundBy(`stop-found${drop ? '-dropped' : ''}`, await lookups(market.coin, placed.cloid), { reply: placed.reply, sends: port.sent.get(placed.cloid)?.sends });
        if (drop) await reconnect();
      }
      for (const drop of [false, true]) {
        const placed = await place({ coin: market.coin, type: 'market', side: 'sell', amount: half, near: quoted.bid.price, reduceOnly: true }, { drop });
        foundBy(`close-found${drop ? '-dropped' : ''}`, await lookups(market.coin, placed.cloid), { reply: placed.reply, sends: port.sent.get(placed.cloid)?.sends });
        if (drop) await reconnect();
      }
      await flatStops('flat-standing', market, stops);
    },

    async waiting(market) {
      const quoted = await quote(market);
      const placed = await place(level(quoted, down(quoted, 0.05), down(quoted, 0.08), MIN_NOTIONAL));
      const child = childOf(placed);
      const found = await lookups(market.coin, child);
      const parent = flattenOrders(await reads.frontendOrders()).find((row) => row.cloid === child)?.parent;
      foundBy('attached-waiting', found, { ...markerOf(child), listedUnderLevel: parent === placed.cloid });
      const before = await reads.status(placed.cloid);
      const ended = await cancelLevel(market.coin, placed.cloid);
      if (before.filled > 0 || ended.filled > 0 || OPEN.has(ended.state)) return;
      const gone = await until(async () => { const row = await reads.status(child); return !OPEN.has(row.state) && row; }, SETTLE_MS) || await reads.status(child);
      const listed = flattenOrders(await reads.frontendOrders()).some((row) => row.cloid === child);
      settle('cancel-unfilled', OPEN.has(gone.state) || listed ? 'failed' : 'shown',
        OPEN.has(gone.state) || listed ? `the stop stayed (${gone.state})` : `the stop went with it (${gone.state})`, { level: ended, stop: gone, listed });
    },

    async ladder(market) {
      const quoted = await quote(market);
      const half = sizeFor(MIN_NOTIONAL * 1.1, quoted.bid.price, market.szDecimals);
      const before = await reads.rateLimit();
      await openPosition(quoted, sum(half, half, market.szDecimals));
      const levels = [];
      for (const step of [0.05, 0.06, 0.07]) levels.push(await place(level(quoted, down(quoted, step), down(quoted, 0.1), MIN_NOTIONAL)));
      const closes = [];
      for (const step of [0.05, 0.06]) closes.push(await place({ coin: market.coin, type: 'limit', side: 'sell', amount: half, reduceOnly: true,
        price: priceUp(quoted.ask.price * (1 + step), market.szDecimals), timeInForce: 'PostOnly' }));
      const expected = [...levels.flatMap((row) => [row.cloid, childOf(row)]), ...closes.map((row) => row.cloid)];
      let raw, rows;
      const all = await until(async () => {
        raw = await reads.frontendOrders();
        rows = flattenOrders(raw).filter(ours);
        return expected.every((cloid) => rows.some((row) => row.cloid === cloid));
      }, SETTLE_MS, HEAVY_READ_MS);
      const missing = expected.filter((cloid) => !rows.some((row) => row.cloid === cloid)).length;
      settle('several-levels', all ? 'shown' : 'failed', all ? '3 levels, 3 waiting stops and 2 closing orders rest together'
        : `${missing} of ${expected.length} orders are missing`, { rows });
      const plain = (await reads.openOrders()).length, after = await reads.rateLimit();
      // Only the venue's refusal at its cap (1,000 or more orders) would prove what counts.
      settle('order-limit-count', 'unproven', `8 orders show as ${raw.length} rows in frontendOpenOrders and ${plain} in openOrders. `
        + 'What the venue counts at its cap was not tested: count each level as two',
      { frontendRows: raw.length, openRows: plain, requests: Number(after.nRequestsUsed) - Number(before.nRequestsUsed) });
    },

    async fills(market) {
      const watch = async (quoted, price, notional) => {
        const placed = await place(level(quoted, price, down(quoted, 0.04), notional));
        if (placed.reply === 'rejected' || placed.reply === 'notSent') return;
        const child = childOf(placed);
        await port.stop();
        const connected = () => port.connected;
        const filled = await until(async () => {
          const row = await reads.status(placed.cloid);
          if (row.filled > 0 && row.filled < row.size && wants('stop-after-partial')) {
            const stop = await childState(child), again = await reads.status(placed.cloid);
            // The level must still be part-filled after the stop was read.
            if (OPEN.has(again.state) && again.filled < again.size) settle('stop-after-partial', 'shown',
              OPEN.has(stop.state) && stop.state !== 'waitingForFill' ? `open for ${stop.size === row.size ? "the level's full size" : 'another size'}`
                : `not live (${stop.state})`, { level: again, stop, connected: connected() });
          }
          return !OPEN.has(row.state) && row;
        }, waitMs);
        if (filled?.state === 'filled') {
          const stop = await childState(child);
          const lives = OPEN.has(stop.state) && stop.state !== 'waitingForFill';
          settle('stop-after-full', lives ? 'shown' : 'failed', lives ? `open for ${stop.size === filled.size ? "the level's full size" : 'another size'}`
            : `not live (${stop.state})`, { level: filled, stop, connected: connected() });
          await port.start();
          if (lives) {
            foundBy('attached-live', await lookups(quoted.coin, child), markerOf(child));
            if (wants('cancel-live-stop')) {
              const ended = await cancelLevel(quoted.coin, child);
              const still = await positionOn(quoted.coin);
              settle('cancel-live-stop', OPEN.has(ended.state) ? 'failed' : 'shown', OPEN.has(ended.state) ? 'the stop stayed' : `cancelled (${ended.state})`,
                { stop: ended, position: still });
            } else if (wants('flat-attached')) {
              const size = await positionOn(quoted.coin);
              if (size > 0) {
                await place({ coin: quoted.coin, type: 'market', side: 'sell', amount: size, near: quoted.bid.price, reduceOnly: true });
                await flatStops('flat-attached', quoted, [child]);
              }
            }
          }
        }
      };
      const others = CASES.fills.filter((id) => id !== 'stop-after-partial');
      for (let attempt = 0; attempt < attempts && wants(...others); attempt++) {
        const quoted = await quote(market);
        await watch(quoted, quoted.bid.price, MIN_NOTIONAL * 2);
        if (!await clean(market)) refuse('cleanup-incomplete');
      }
      // A busy market fills a level this small in one trade. A quiet one trades in smaller pieces.
      await forced((rows, tries) => { const quiet = quietBids(rows); return quiet[tries % quiet.length]; },
        () => wants('stop-after-partial'), (quiet) => watch(quiet, quiet.level, PARTIAL_NOTIONAL));
    },

    'partial-cancel': () => forced((rows) => thinAsk(rows), () => wants('cancel-partial'), async (market) => {
      const placed = await place(crossing(market, down(market, 0.04)));
      // When the ask has gone the level rests at the best bid, where it can still part-fill.
      const part = await until(async () => { const row = await reads.status(placed.cloid); return (row.filled > 0 || !OPEN.has(row.state)) && row; }, 60_000, 500);
      if (!part || !OPEN.has(part.state) || part.filled >= part.size) { record('no-partial', { level: part }); return; }
      const ended = await cancelLevel(market.coin, placed.cloid);
      if (OPEN.has(ended.state) || ended.state === 'filled') { record('no-partial', { level: ended }); return; }
      await pause(3_000);
      const stop = await reads.status(childOf(placed)), size = await positionOn(market.coin);
      if (size > 0) settle('cancel-partial', 'shown', OPEN.has(stop.state) ? `the stop stays (${stop.state})`
        : `the stop is removed (${stop.state}); the filled part is unprotected`, { level: ended, stop, position: size });
    }),

    'stop-fires': () => forced((rows) => thinAsk(rows, { stopBelowAsk: true }), () => wants('remainder-when-stop-fires'), async (market) => {
      const tick = tickOf(market.ask.price, market.szDecimals);
      const placed = await place(crossing(market, priceDown(market.ask.price - tick, market.szDecimals)));
      const child = childOf(placed);
      const fired = await until(async () => { const row = await reads.status(child); return ['triggered', 'filled'].includes(row.state) && row; }, 20_000, 500);
      if (!fired) { record('stop-not-fired', { level: await reads.status(placed.cloid), stop: await reads.status(child) }); return; }
      const atFire = await reads.traded((await reads.status(placed.cloid)).oid);
      settle('attached-fires', 'shown', 'it fires', { stop: fired, levelTraded: atFire });
      await pause(3_000);
      const rest = await reads.status(placed.cloid), traded = await reads.traded(rest.oid);
      // The venue ends a remainder with a state of its own, and its `sz` then hides the partial
      // fill, so the fills decide. A remainder that filled says nothing about what was done to it.
      if (traded > 0 && traded < rest.size && rest.state !== 'filled') settle('remainder-when-stop-fires', 'shown',
        OPEN.has(rest.state) ? 'the remainder keeps resting with no stop' : `the venue ends the remainder (${rest.state})`,
        { level: rest, traded, stop: await reads.status(child), position: await positionOn(market.coin) });
      else record('no-partial-at-fire', { level: rest, traded });
    }),

    'late-fill': () => forced(wideSpread, () => wants('late-fill-stop'), async (market) => {
      const placed = await place(level(market, market.level, market.stop, MIN_NOTIONAL));
      if (placed.reply === 'rejected' || placed.reply === 'notSent') return;
      const child = childOf(placed);
      let passed = false;
      const first = await until(async () => {
        const mark = await reads.mark(market.coin), row = await reads.status(placed.cloid);
        if (row.filled > 0 || !OPEN.has(row.state)) return row;
        passed = mark <= market.stop;
        return undefined;
      }, waitMs, HEAVY_READ_MS);
      if (!(first?.filled > 0 && passed)) { record('no-late-fill', { level: first ?? await reads.status(placed.cloid), passed }); return; }
      let held = 0;
      const fired = await until(async () => {
        const stop = await reads.status(child);
        if (['triggered', 'filled'].includes(stop.state)) return stop;
        held = await reads.mark(market.coin) <= market.stop ? held + 1 : 0;
        return held >= 5 && stop;
      }, 40_000, HEAVY_READ_MS);
      const stop = fired || await reads.status(child);
      if (['triggered', 'filled'].includes(stop.state)) settle('late-fill-stop', 'shown', `the stop appears and fires, ${stop.at - first.at} ms after the fill`, { level: first, stop });
      else if (held >= 5) settle('late-fill-stop', 'failed', `the stop did not fire (${stop.state})`, { level: first, stop });
      else record('mark-recovered', { level: first, stop });
    }),
  };
  /** Takes the whole best ask and leaves a remainder. Not post-only: a post-only level cannot be made to part-fill on demand. */
  const crossing = (market, stop) => ({ coin: market.coin, type: 'limit', side: 'buy', price: market.ask.price, stopLoss: stop,
    amount: sizeFor(PARTIAL_NOTIONAL, market.ask.price, market.szDecimals) });
  const flatStops = async (id, market, cloids) => {
    if (!await until(async () => await positionOn(market.coin) === 0, SETTLE_MS)) return;
    await until(async () => (await Promise.all(cloids.map(reads.status))).every((row) => !OPEN.has(row.state)), SETTLE_MS);
    const stops = await Promise.all(cloids.map(reads.status));
    const states = [...new Set(stops.map((row) => row.state))].join(', ');
    settle(id, 'shown', stops.every((row) => !OPEN.has(row.state)) ? `the venue removes them (${states})` : `they stay (${states})`, { stops });
  };

  /** Runs `attempt` on a chosen market until its checks are settled, cleaning up after each. */
  const forced = async (pick, wanted, attempt) => {
    for (let tries = 0, empty = 0; tries < attempts && empty < EMPTY_SCANS && wanted();) {
      const market = await choose(reads, (rows) => pick(rows, tries), 100);
      if (!market) { empty++; await pause(SCAN_MS); continue; }
      tries++;
      active = market;
      await attempt(market);
      if (!await clean(market)) refuse('cleanup-incomplete');
    }
  };

  let active, reason, cleaned = true;
  try {
    if ((await reads.positions()).length || (await reads.frontendOrders()).length) refuse('account-not-empty');
    const main = await marketOf(coin);
    for (const name of cases) {
      live();
      record('case', { name });
      active = main;
      await port.start();
      try { await runs[name](main); }
      catch (error) {
        if (!(error instanceof ProofRefusal) || ['interrupted', 'cleanup-incomplete'].includes(error.message)) throw error;
        record('case-stopped', { name, reason: error.message });
        for (const id of CASES[name]) if (results.get(id).status === 'unproven' && results.get(id).answer === 'not observed') results.get(id).answer = `stopped: ${error.message}`;
      }
      if (!await clean(active)) refuse('cleanup-incomplete');
    }
  } catch (error) {
    reason = error instanceof ProofRefusal ? error.message : 'engine-or-transport-failed';
    if (wrote) try { cleaned = await clean(active); } catch { cleaned = false; }
  } finally { await port.stop(); }
  const checks = [...results.values()];
  const summary = { complete: !reason && checks.every((row) => row.status === 'shown'), ...(reason ? { reason } : {}), cleaned, checks };
  record('result', summary);
  return summary;
}

/** The marker, then random bytes: one ID per order and none reused. */
export const mintCloid = () => `${MARKER}${randomBytes(12).toString('hex')}`;

/** Public reads only: what a live run would trade right now. */
export async function planGridProof({ reads, coin = 'ETH' }) {
  const market = (await reads.markets()).find((row) => row.coin === coin && !row.delisted) ?? refuse('market-not-found');
  const { bid, ask } = await reads.book(coin);
  const rows = await busyBooks(reads, 100);
  const brief = (row) => row && { coin: row.coin, bid: row.bid, ask: row.ask, mark: row.mark };
  return { coin, bid, ask, mark: market.mark, minimumSize: sizeFor(MIN_NOTIONAL, bid.price, market.szDecimals),
    caps: { order: MAX_ORDER_NOTIONAL, case: MAX_CASE_NOTIONAL },
    'partial-cancel': brief(thinAsk(rows)), 'stop-fires': brief(thinAsk(rows, { stopBelowAsk: true })), 'late-fill': brief(wideSpread(rows)), 'post-only partial': brief(quietBids(rows)[0]) };
}

export function report({ checks, cleaned, reason }) {
  const cell = (text) => String(text).replaceAll('|', '\\|');
  return ['| Check | Result | What happened |', '| --- | --- | --- |',
    ...checks.map((row) => `| ${cell(row.requirement)} | ${row.status} | ${cell(row.answer)} |`), '',
    `Cleanup: ${cleaned ? 'no position and none of our orders left' : 'INCOMPLETE. Check the account by hand now'}.`,
    ...(reason ? [`Stopped early: ${reason}.`] : [])].join('\n');
}

export function proofArgs(args) {
  const { values } = parseArgs({ args, options: {
    live: { type: 'boolean' }, mainnet: { type: 'boolean' }, testnet: { type: 'boolean' }, 'credentials-stdin': { type: 'boolean' },
    coin: { type: 'string', default: 'ETH' }, case: { type: 'string', multiple: true }, attempts: { type: 'string', default: '10' },
    'wait-seconds': { type: 'string', default: '120' }, out: { type: 'string' }, help: { type: 'boolean' },
  } });
  if (values.help) return { help: true };
  if (Boolean(values.mainnet) === Boolean(values.testnet)) refuse('choose-mainnet-or-testnet');
  const cases = values.case ?? Object.keys(CASES);
  if (cases.some((name) => !Object.hasOwn(CASES, name)) || new Set(cases).size !== cases.length) refuse('unknown-case');
  const attempts = Number(values.attempts), wait = Number(values['wait-seconds']);
  if (!Number.isInteger(attempts) || attempts < 1 || attempts > 20) refuse('invalid-attempts');
  if (!Number.isInteger(wait) || wait < 10 || wait > 900) refuse('invalid-wait');
  return { live: Boolean(values.live), mode: values.mainnet ? 'mainnet' : 'testnet', credentialsStdin: Boolean(values['credentials-stdin']),
    coin: values.coin, cases, attempts, waitMs: wait * 1_000, out: values.out };
}

/** Removes supplied credentials and the account address from anything written. */
export function scrubber(secretValues) {
  const values = secretValues.filter((value) => typeof value === 'string' && value.length >= 4)
    .flatMap((value) => [value, value.replace(/^0x/i, '')]).filter((value) => value.length >= 4);
  return (text) => values.reduce((safe, value) =>
    safe.replace(new RegExp(value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'), 'gi'), '[redacted]'), text);
}

const HELP = `yarn rust:grid-proof-hyperliquid (--mainnet|--testnet) [--live] [--credentials-stdin]
  [--coin ETH] [--case <name>]... [--attempts 10] [--wait-seconds 120] [--out <private.jsonl>]
Without --live it only reads public data and prints what it would trade.
Cases: ${Object.keys(CASES).join(', ')}
Exit: 0 all shown, 1 failed or refused, 2 cleanup incomplete, 3 something stayed unproven.`;

export async function main(args = process.argv.slice(2), env = process.env, stdin = process.stdin) {
  const controller = new AbortController(), interrupt = () => controller.abort();
  let fd;
  try {
    const values = proofArgs(args);
    if (values.help) { console.log(HELP); return 0; }
    const credentials = values.credentialsStdin ? await readCredentials(stdin) : undefined;
    const profile = liveSmokeProfile('hyperliquid', values.mode, env, { credentials, allowMissing: !values.live });
    const network = gateTransport();
    network.prepareHttp = (request) => prepareFetch({ ...request, timeoutMs: Math.min(request.timeoutMs ?? 20_000, 20_000) });
    network.request = async ({ method, url, headers, body }) => {
      const response = await fetch(url, { method, headers, body, redirect: 'error', signal: AbortSignal.timeout(20_000) });
      return { status: response.status, headers: '', body: new Uint8Array(await response.arrayBuffer()) };
    };
    const transport = fencedTransport(network, profile);
    const origin = values.mode === 'mainnet' ? 'https://api.hyperliquid.xyz' : 'https://api.hyperliquid-testnet.xyz';
    const user = profile.options.vault ?? profile.options.applicationId ?? profile.options.key;
    const reads = createReads({ request: (request) => transport.request(request), origin, user });
    if (!values.live) {
      console.log(JSON.stringify(await planGridProof({ reads, coin: values.coin }), null, 2));
      return 0;
    }
    const { WasmEngine } = await loadEngine();
    const out = values.out ?? `sdk-rs/harness/tapes/grid-proof-hyperliquid-${Date.now()}.jsonl`;
    mkdirSync(dirname(out), { recursive: true });
    fd = openSync(out, 'wx', 0o600);
    const scrub = scrubber(profile.secretValues);
    process.on('SIGINT', interrupt);
    process.on('SIGTERM', interrupt);
    const result = await runGridProof({ ...values, reads, signal: controller.signal,
      port: createEnginePort({ transport, options: profile.options, WasmEngine }),
      write: (row) => writeSync(fd, `${scrub(JSON.stringify(row))}\n`) });
    console.log(scrub(report(result)));
    console.log(`Evidence: ${out}`);
    if (!result.cleaned) return 2;
    if (result.reason || result.checks.some((row) => row.status === 'failed')) return 1;
    return result.complete ? 0 : 3;
  } catch (error) {
    // Only this tool's own codes are safe to print.
    console.error(`Grid proof refused or failed: ${error instanceof ProofRefusal ? error.message : 'check the environment, credential names and engine build'}`);
    return 1;
  } finally {
    process.off('SIGINT', interrupt);
    process.off('SIGTERM', interrupt);
    if (fd !== undefined) closeSync(fd);
  }
}

if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) process.exitCode = await main();
