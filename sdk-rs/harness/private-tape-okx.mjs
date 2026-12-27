// Deterministic examples of OKX v5 instruments, account-position-risk,
// positions, orders, algo orders and command responses. Sizes are contracts;
// execution fillSz converts to base units using ctVal, not lotSz.
// Schemas: https://www.okx.com/docs-v5/en/#order-book-trading-trade
//         https://www.okx.com/docs-v5/en/#trading-account-rest-api
// Run: corepack yarn rust:private-tape-okx --out <file> [--venue okxeudemo]
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';
import { parseArgs } from 'node:util';
import { venueOf } from './venues.mjs';

const { values } = parseArgs({ options: {
  out: { type: 'string' },
  venue: { type: 'string', default: 'okx' },
  'legs-only': { type: 'boolean', default: false },
} });
venueOf(values.venue);
if (!['okx', 'okxeu', 'okxdemo', 'okxeudemo'].includes(values.venue)) throw new Error('Expected an OKX venue');
const legsOnly = values['legs-only'];
const out = values.out ?? `sdk-rs/harness/tapes/${values.venue}${legsOnly ? '-legs' : ''}-private.jsonl`;
const eea = values.venue.startsWith('okxeu');
const demo = values.venue.endsWith('demo');
const REST = eea ? 'https://eea.okx.com' : demo ? 'https://openapi.okx.com' : 'https://www.okx.com';
const WS = `wss://${eea ? (demo ? 'wseeapap' : 'wseea') : (demo ? 'wspap' : 'ws')}.okx.com/ws/v5`;
const BROKER = '4415b2ef965e42BC';
const GENERATED = `${BROKER}0000000000000000`;
const BTC = 'BTC-USDT-SWAP';
const ETH = 'ETH-USDC-SWAP';
const INVERSE = 'BTC-USD-SWAP';
const XPERP = 'BTC-USD_UM_XPERP-310404';
// Pin the retention clock: the archive window is eight days old, while its
// recent overlap and unfilled cancellation are still within two hours.
const historyNow = 1761571200000;
const records = [{ t: 0, type: 'meta', epoch: historyNow }];
let clock = 0;
let commandCount = 0;
const envelope = (data) => ({ code: '0', msg: '', data });
const http = (method, path, response, requestBody, metadata = {}) => {
  const record = (path, data) => records.push({
    t: 0, type: 'http', method, url: `${REST}${path}`, status: 200,
    ...metadata, ...(requestBody === undefined ? {} : { requestBody }), body: JSON.stringify(envelope(data)),
  });
  if (eea && method === 'GET' && /^\/api\/v5\/(account\/(account-position-risk|positions)|trade\/(orders-pending|orders-algo-pending))\?/.test(path)) {
    const native = new URL(REST + path);
    // Collateral is account currency scope; both readers use the SWAP risk read.
    if (native.pathname.endsWith('/account-position-risk')) {
      if (native.searchParams.get('instType') !== 'SWAP') throw new Error(`Unexpected OKX collateral scope ${path}`);
      record(path, response);
      return;
    }
    // Retain each native product request exactly; unfiltered requests must fail.
    if (response.some((row) => !['SWAP', 'FUTURES'].includes(row.instType)))
      throw new Error(`Missing native OKX product in ${path}`);
    for (const instType of ['SWAP', 'FUTURES']) {
      native.searchParams.set('instType', instType);
      record(native.pathname + native.search, response.filter((row) => row.instType === instType));
    }
    return;
  }
  record(path, response);
};
const ws = (socket, event) => records.push({ t: clock += 400, type: 'ws', url: `${WS}/${socket}`, text: JSON.stringify(event) });
const command = (args) => {
  records.push({ t: clock += 400, type: 'command', ...args });
  return ++commandCount;
};
// OKX confirms each subscription; orders stay stale until both sockets' order topics are (TEAL-935).
// The acknowledgements share the login's time, so every later record keeps its time and the
// declared replay divergences stay pinned to the same checkpoints.
const login = (socket) => {
  ws(socket, { event: 'login', code: '0', msg: '' });
  for (const channel of socket === 'private' ? ['orders'] : ['orders-algo', 'algo-advance'])
    for (const instType of eea ? ['SWAP', 'FUTURES'] : ['SWAP'])
      records.push({ t: clock, type: 'ws', url: `${WS}/${socket}`, text: JSON.stringify({ event: 'subscribe', arg: { channel, instType } }) });
};
const push = (socket, channel, rows) => {
  if (channel === 'account') return ws(socket, { arg: { channel }, data: rows });
  if (socket === 'public') {
    for (const row of rows) ws(socket, { arg: { channel, instId: row.instId }, data: [row] });
    return;
  }
  for (const instType of ['SWAP', 'FUTURES']) {
    const product = rows.filter((row) => row.instType === instType);
    if (product.length) ws(socket, { arg: { channel, instType }, data: product });
  }
  if (rows.some((row) => !['SWAP', 'FUTURES'].includes(row.instType))) throw new Error(`Missing native OKX product in ${channel}`);
};
const instrument = (instId, base, quote, ctVal, tickSz) => ({
  instType: 'SWAP', instId, uly: `${base}-${quote}`, instFamily: `${base}-${quote}`,
  ctType: 'linear', ctVal, ctValCcy: base, settleCcy: quote, baseCcy: '', quoteCcy: '',
  state: 'live', lotSz: '0.01', minSz: '0.01', tickSz, lever: '100',
  maxIcebergSz: '1000', maxLmtSz: '1000', maxMktSz: '1000', maxStopSz: '1000', maxTriggerSz: '1000', maxTwapSz: '1000',
});
const inverseInstrument = { ...instrument(INVERSE, 'BTC', 'USD', '100', '0.1'), ctType: 'inverse', ctValCcy: 'USD', settleCcy: 'BTC' };
const xperpInstrument = { ...instrument(XPERP, 'BTC', 'USD', '0.0001', '0.1'), instType: 'FUTURES', ruleType: 'xperp' };
const instruments = [instrument(BTC, 'BTC', 'USDT', '0.01', '0.1'), instrument(ETH, 'ETH', 'USDC', '0.1', '0.01'), inverseInstrument];
http('GET', `/api/v5/${eea ? 'account' : 'public'}/instruments?instType=SWAP`, instruments);
if (eea) http('GET', '/api/v5/account/instruments?instType=FUTURES', [xperpInstrument,
  { ...xperpInstrument, instId: 'BTC-USD-261225', ruleType: 'normal' }]);
http('GET', '/api/v5/market/tickers?instType=SWAP', [
  { instId: INVERSE, last: '40000', open24h: '40000', bidPx: '39999.9', askPx: '40000.1', volCcy24h: '100', vol24h: '10000' },
  { instId: BTC, last: '40000', open24h: '40000', bidPx: '39999.9', askPx: '40000.1', volCcy24h: '100', vol24h: '10000' },
  { instId: ETH, last: '3000', open24h: '3000', bidPx: '2999.99', askPx: '3000.01', volCcy24h: '1000', vol24h: '10000' },
]);
if (eea) http('GET', '/api/v5/market/tickers?instType=FUTURES', [{ instId: XPERP, last: '40000', open24h: '40000', bidPx: '39999.9', askPx: '40000.1', volCcy24h: '100', vol24h: '10000' }]);
http('GET', '/api/v5/account/config', [{ posMode: 'net_mode', acctLv: '2', uid: '123456', autoLoan: false }]);
http('GET', '/api/v5/account/account-position-risk?instType=SWAP', [{
  ts: '1760880000000',
  balData: [{ ccy: 'USDT', eq: '4000', cashBal: '3950', disEq: '4000' }, { ccy: 'USDC', eq: '1000', cashBal: '970', disEq: '1000' }, { ccy: 'BTC', eq: '1', cashBal: '1', disEq: '40000' }, ...(eea ? [{ ccy: 'USD', eq: '100', cashBal: '100', disEq: '100' }] : [])],
  posData: [],
}]);
const position = (instId, pos, avgPx, lever, upl, imr, mmr, ccy) => ({
  instType: 'SWAP', instId, posId: `${instId}-position`, posSide: 'net', pos, avgPx, lever, upl, imr, mmr, ccy,
  markPx: instId === ETH ? '3000' : '40000', liqPx: instId === ETH ? '2000' : '30000',
  mgnMode: 'cross', margin: '', notionalUsd: instId === BTC ? '2000' : '3000', uTime: '1760880000000',
});
const inversePosition = { ...position(INVERSE, '5', '39000', '10', '0.0003205128205128205', '0.00125', '0.000125', 'BTC'), markPx: '40000', liqPx: '30000', notionalUsd: '500' };
const xperpPosition = { ...position(XPERP, '10', '39000', '10', '1', '4', '0.4', 'USD'), instType: 'FUTURES', markPx: '40000', liqPx: '30000', notionalUsd: '40' };
const productPositions = [inversePosition, ...(eea ? [xperpPosition] : [])];
const positions = [position(BTC, '5', '39000', '10', '50', '200', '20', 'USDT'), position(ETH, '10', '2900', '20', '100', '150', '15', 'USDC'), ...productPositions];
http('GET', '/api/v5/account/positions?instType=SWAP', positions);
const order = (fields) => ({
  instType: 'SWAP', instId: BTC, ordId: '101', algoId: '', clOrdId: 'resting101', tag: BROKER,
  ordType: 'limit', side: 'buy', posSide: 'net', tdMode: 'cross', state: 'live',
  sz: '4', accFillSz: '1', px: '38000', avgPx: '38000', lever: '10', ccy: 'USDT', reduceOnly: 'false',
  fillSz: '0', fillPx: '', tradeId: '', fillTime: '', uTime: '1760880000000', ...fields,
});
const algo = (fields) => ({
  instType: 'SWAP', instId: ETH, algoId: '201', algoClOrdId: 'website', ordId: '',
  ordType: 'conditional', side: 'sell', posSide: 'net', tdMode: 'cross', state: 'live',
  sz: '2', reduceOnly: 'true', lever: '20', ccy: 'USDC', last: '3000',
  tpTriggerPx: '', slTriggerPx: '', tpOrdPx: '-1', slOrdPx: '-1',
  tpTriggerPxType: 'last', slTriggerPxType: 'mark', cTime: '1760880000000', uTime: '1760880000000', ...fields,
});
const oco = algo({ algoId: '201', ordType: 'oco', tpTriggerPx: '3200', slTriggerPx: '2800' });
const stop = algo({ algoId: '202', slTriggerPx: '2850' });
const trigger = algo({ algoId: '203', ordType: 'trigger', side: 'buy', reduceOnly: 'false', triggerPx: '3100', triggerPxType: 'last', ordPx: '-1' });
const trailing = algo({ algoId: '204', ordType: 'move_order_stop', callbackSpread: '100', moveTriggerPx: '100' });

if (legsOnly) {
  // TEAL-231: joining a lone full-position TP to the held full SL, and deleting one
  // leg of the result, both go through amend-algos, whose ack moves no row. The
  // private socket stays silent, so only the census each ack asks for (250 ms, then
  // 2 s) moves the legs: without the join's census the SL cancel would not be a leg
  // deletion, and without the deletion's census the SL would stay. The TS reference
  // never joined or deleted a leg (AGT-68/AGT-98), so Rust replays alone.
  const held = algo({ instId: BTC, algoId: '501', algoClOrdId: '', sz: '', closeFraction: '1', lever: '10', ccy: 'USDT', last: '40000', slTriggerPx: '36000' });
  const joined = { ...held, ordType: 'oco', tpTriggerPx: '42000', tpTriggerPxType: 'last', uTime: '1760880001000' };
  const kept = { ...joined, ordType: 'conditional', slTriggerPx: '', slOrdPx: '', uTime: '1760880002000' };
  const legsCensus = (rows, metadata) => {
    http('GET', '/api/v5/trade/orders-pending?instType=SWAP', [], undefined, metadata);
    for (const kind of ['oco', 'conditional', 'trigger', 'move_order_stop'])
      http('GET', `/api/v5/trade/orders-algo-pending?instType=SWAP&ordType=${kind}`, rows.filter((row) => row.ordType === kind), undefined, metadata);
  };
  legsCensus([held]);
  login('private');
  login('business');
  let stage = command({ op: 'placeOrders', orders: [{ symbol: 'BTCUSDT', type: 'take_profit_market', side: 'sell', amount: 0, price: 42000 }] });
  http('POST', '/api/v5/trade/amend-algos', [{ algoId: '501', algoClOrdId: '', sCode: '0', sMsg: '' }],
    { instId: BTC, algoId: '501', cxlOnFail: false, newTpTriggerPx: '42000', newTpOrdPx: '-1', newTpTriggerPxType: 'last' });
  legsCensus([joined], { afterCommand: stage });
  clock += 2400;
  stage = command({ op: 'cancelOrders', ids: ['501_sl'] });
  http('POST', '/api/v5/trade/amend-algos', [{ algoId: '501', algoClOrdId: '', sCode: '0', sMsg: '' }],
    { instId: BTC, algoId: '501', cxlOnFail: false, newSlTriggerPx: '0', newSlOrdPx: '0' });
  legsCensus([kept], { afterCommand: stage });
  records.push({ t: clock += 2400, type: 'wait' });
  records[0].oracle = 'rust-only';
  // Balance, positions and settings are the shared startup seed's; only the TP leg
  // stays, and only because both censuses landed.
  const long = (symbol, entryPrice, contracts, notional, leverage, unrealizedPnl) => ({
    symbol, side: 'long', entryPrice, contracts, notional, leverage, unrealizedPnl, realizedPnl: null,
    liquidationPrice: symbol === 'ETHUSDC' ? 2000 : 30000, marginType: 'cross', positionMode: 'oneway', marginSize: null,
  });
  records[0].expected = {
    commands: [{ ok: ['501'] }, { ok: [] }],
    account: {
      hedged: false,
      balance: {
        currencies: {
          USDT: { free: 3800, used: 200, total: 3950, upnl: 50 },
          USDC: { free: 850, used: 150, total: 900, upnl: 100 },
          BTC: { free: 0.99875, used: 0.00125, total: 0.9996794871794872, upnl: 0.0003205128205128205 },
        },
        free: 44600, total: 44837.18, upnl: 162.82, used: 400,
      },
      orders: [{
        id: '501_tp', clientOrderId: null, symbol: 'BTCUSDT', status: 'open', type: 'take_profit_market', side: 'sell',
        price: 42000, takeProfit: null, stopLoss: null, conditionalOrderPrice: null, parentId: null,
        amount: 0, filled: 0, remaining: 0, reduceOnly: true, close: false,
        trigger: 'last_price', takeProfitTrigger: 'last_price', stopLossTrigger: null, rejectReason: null,
      }],
      positions: [
        long('BTCUSD', 39000, 0.0125, 500, 10, 12.8),
        long('BTCUSDT', 39000, 0.05, 2000, 10, 50),
        long('ETHUSDC', 2900, 1, 3000, 20, 100),
      ],
      flatPositionPnl: [],
      settings: [
        { symbol: 'BTCUSD', marginType: 'cross', leverage: 10 },
        { symbol: 'BTCUSDT', marginType: 'cross', leverage: 10 },
        { symbol: 'ETHUSDC', marginType: 'cross', leverage: 20 },
      ],
      fills: [],
    },
  };
  records.sort((a, b) => a.t - b.t);
  mkdirSync(dirname(out), { recursive: true });
  writeFileSync(out, `${records.map((r) => JSON.stringify(r)).join('\n')}\n`);
  console.log(JSON.stringify({ out, venue: values.venue, records: records.length }));
  process.exit(0);
}
const inverseOrder = order({ instId: INVERSE, ordId: 'inverse-101', clOrdId: 'inverse101', sz: '4', accFillSz: '1', px: '40000', avgPx: '40000', ccy: 'BTC' });
const xperpOrder = order({ instType: 'FUTURES', instId: XPERP, ordId: 'xperp-101', clOrdId: 'xperp101', sz: '10', accFillSz: '2', px: '40000', avgPx: '40000', ccy: 'USD' });
const productOrders = [inverseOrder, ...(eea ? [xperpOrder] : [])];
http('GET', '/api/v5/trade/orders-pending?instType=SWAP', [order({}), ...productOrders]);
for (const [kind, rows] of [['oco', [oco]], ['conditional', [stop]], ['trigger', [trigger]], ['move_order_stop', [trailing]]]) {
  http('GET', `/api/v5/trade/orders-algo-pending?instType=SWAP&ordType=${kind}`, rows);
}

login('private');
login('business');
push('public', 'mark-price', [{ instId: BTC, markPx: '40000' }, { instId: ETH, markPx: '3000' }, { instId: INVERSE, markPx: '40000' }, ...(eea ? [{ instId: XPERP, markPx: '40000' }] : [])]);
push('business', 'orders-algo', [oco, stop]);
push('business', 'algo-advance', [trigger, trailing]);

// Every amend runs before any order ends: each ack asks Rust for an order census at
// 250 ms and 2 s (TEAL-226), and a census replaces the order list, so a terminal row
// interleaved with the amends would leave Rust's list while TS keeps it. Each staged
// census answer is the venue's open set after that amend; TS never reads it again.
const placedLimit = order({ ordId: '301', clOrdId: 'OKXCaller123', sz: '2.1', accFillSz: '0', px: '38500.1' });
const amendedLimit = { ...placedLimit, sz: '3.2', px: '38600.1', uTime: '1760880003000' };
const placedTrigger = algo({ algoId: '302', ordType: 'trigger', side: 'buy', reduceOnly: 'false', triggerPx: '3100', triggerPxType: 'last', ordPx: '-1', sz: '2' });
const amendedTrigger = { ...placedTrigger, triggerPx: '3150', sz: '3', uTime: '1760880005000' };
// Native contract-count writes and per-execution base conversion on products
// formerly filtered from the Rust lane. Caller IDs remain exact on the wire.
const products = [
  { instId: INVERSE, symbol: 'BTCUSD', id: '1301', clientOrderId: 'OKXInverse123', ccy: 'BTC', instType: 'SWAP' },
  ...(eea ? [{ instId: XPERP, symbol: 'BTCUSD_UM_XPERP310404', id: '2301', clientOrderId: 'OKXXperp123', ccy: 'USD', instType: 'FUTURES' }] : []),
].map((product) => {
  const { instId, id, clientOrderId, ccy, instType } = product;
  const row = order({ instId, instType, ordId: id, clOrdId: clientOrderId, sz: '2', accFillSz: '0', px: '40000', avgPx: '40000', ccy, uTime: '1760880011000' });
  return { ...product, row, amended: { ...row, sz: '3', px: '40100', uTime: '1760880011500' } };
});
const census = (afterCommand, limits, triggers) => {
  http('GET', '/api/v5/trade/orders-pending?instType=SWAP', [order({}), ...productOrders, ...limits], undefined, { afterCommand });
  for (const [kind, rows] of [['oco', [oco]], ['conditional', [stop]], ['trigger', [trigger, ...triggers]], ['move_order_stop', [trailing]]]) {
    http('GET', `/api/v5/trade/orders-algo-pending?instType=SWAP&ordType=${kind}`, rows, undefined, { afterCommand });
  }
};

command({ op: 'placeOrders', orders: [{ symbol: 'BTCUSDT', type: 'limit', side: 'buy', amount: 2.1, price: 38500.06, clientOrderId: 'OKXCaller123' }] });
http('POST', '/api/v5/trade/batch-orders', [{ ordId: '301', clOrdId: 'OKXCaller123', sCode: '0', sMsg: '' }], [
  { instId: BTC, tag: BROKER, tdMode: 'cross', side: 'buy', ordType: 'limit', px: '38500.1', clOrdId: 'OKXCaller123', sz: '2.1' },
]);
push('private', 'orders', [placedLimit]);
command({ op: 'placeOrders', orders: [{ symbol: 'ETHUSDC', type: 'conditional', side: 'buy', amount: 2, triggerPrice: 3100, triggerType: 'last_price' }] });
http('POST', '/api/v5/trade/order-algo', [{ algoId: '302', algoClOrdId: GENERATED, sCode: '0', sMsg: '' }], {
  instId: ETH, tdMode: 'cross', algoClOrdId: GENERATED, tag: BROKER, side: 'buy', ordType: 'trigger',
  sz: '2', triggerPx: '3100', orderPx: '-1', triggerPxType: 'last',
});
push('business', 'algo-advance', [placedTrigger]);
for (const { instId, symbol, id, clientOrderId, row } of products) {
  command({ op: 'placeOrders', orders: [{ symbol, type: 'limit', side: 'buy', amount: 2, price: 40000, clientOrderId }] });
  http('POST', '/api/v5/trade/batch-orders', [{ ordId: id, clOrdId: clientOrderId, sCode: '0', sMsg: '' }], [
    { instId, tag: BROKER, tdMode: 'cross', side: 'buy', ordType: 'limit', px: '40000', clOrdId: clientOrderId, sz: '2' },
  ]);
  push('private', 'orders', [row]);
}

let stage = command({ op: 'amendOrder', id: '301', price: 38600.1, amount: 3.2 });
http('POST', '/api/v5/trade/amend-order', [{ ordId: '301', sCode: '0', sMsg: '' }], { instId: BTC, ordId: '301', newPx: '38600.1', newSz: '3.2' });
census(stage, [amendedLimit, ...products.map((p) => p.row)], [placedTrigger]);
push('private', 'orders', [amendedLimit]);
stage = command({ op: 'amendOrder', id: '302', price: 3150, amount: 3 });
const legacyTriggerAmend = {
  instId: ETH, algoId: '302', newTriggerPx: '3150', newOrdPx: '-1', newTriggerPxType: 'last', newSz: '3',
};
// Rust explicitly retains the original on failure; TS sends the implicit-false default.
// Match each exact body so a cancel-on-failure request cannot borrow this ACK.
http('POST', '/api/v5/trade/amend-algos', [{ algoId: '302', sCode: '0', sMsg: '' }],
  { ...legacyTriggerAmend, cxlOnFail: false }, { tsRequestBody: legacyTriggerAmend });
census(stage, [amendedLimit, ...products.map((p) => p.row)], [amendedTrigger]);
push('business', 'orders-algo', [amendedTrigger]);
for (const [index, { instId, id }] of products.entries()) {
  stage = command({ op: 'amendOrder', id, price: 40100, amount: 3 });
  http('POST', '/api/v5/trade/amend-order', [{ ordId: id, sCode: '0', sMsg: '' }], { instId, ordId: id, newPx: '40100', newSz: '3' });
  census(stage, [amendedLimit, ...products.map((p, i) => (i <= index ? p.amended : p.row))], [amendedTrigger]);
}
// Both censuses of the last amend land before anything below.
clock += 2400;

for (const { id, amended } of products) {
  const partial = { ...amended, avgPx: '40000', state: 'partially_filled', accFillSz: '1', fillSz: '1', fillPx: '40000', fillTime: '1760880012000', tradeId: `${id}1`, uTime: '1760880012000' };
  push('private', 'orders', [partial]);
}
command({ op: 'cancelOrders', ids: ['301'] });
http('POST', '/api/v5/trade/cancel-batch-orders', [{ ordId: '301', sCode: '0', sMsg: '' }], [{ instId: BTC, ordId: '301' }]);
push('private', 'orders', [{ ...amendedLimit, state: 'canceled', uTime: '1760880004000' }]);
command({ op: 'cancelOrders', ids: ['302'] });
http('POST', '/api/v5/trade/cancel-algos', [{ algoId: '302', sCode: '0', sMsg: '' }], [{ instId: ETH, algoId: '302' }]);
push('business', 'orders-algo', [{ ...amendedTrigger, state: 'canceled', uTime: '1760880006000' }]);
for (const { instId, id, amended } of products) {
  command({ op: 'cancelOrders', ids: [id] });
  http('POST', '/api/v5/trade/cancel-batch-orders', [{ ordId: id, sCode: '0', sMsg: '' }], [{ instId, ordId: id }]);
  push('private', 'orders', [{ ...amended, avgPx: '40000', state: 'canceled', accFillSz: '1', fillSz: '0', fillPx: '40000', fillTime: '1760880012000', tradeId: `${id}1`, uTime: '1760880013000' }]);
}

// Two executions, each delivered twice: expected amounts are 0.01 and 0.02 BTC.
const partial = order({ state: 'partially_filled', accFillSz: '2', fillSz: '1', fillPx: '38000', tradeId: '7001', fillTime: '1760880001000', uTime: '1760880001000' });
const filled = order({ state: 'filled', accFillSz: '4', fillSz: '2', fillPx: '37999.9', tradeId: '7002', fillTime: '1760880002000', uTime: '1760880002000' });
for (const row of [partial, partial, filled, filled]) push('private', 'orders', [row]);

command({ op: 'fetchPublicTrades', symbol: 'BTCUSDT', limit: 2 });
http('GET', '/api/v5/market/trades?instId=BTC-USDT-SWAP&limit=2', [
  { instId: BTC, tradeId: '8001', px: '40000', sz: '5', ts: '1760880007000', side: 'buy' },
  { instId: BTC, tradeId: '8002', px: '39999.9', sz: '2', ts: '1760880007001', side: 'sell' },
]);

// A later positions snapshot must not leak into startup or the login resync.
const leverageCommand = command({ op: 'setLeverage', symbol: 'BTCUSDT', leverage: 12 });
http('POST', '/api/v5/account/set-leverage', [{ instId: BTC, lever: '12', mgnMode: 'cross', posSide: 'net' }],
  { instId: BTC, lever: '12', mgnMode: 'cross' });
http('GET', '/api/v5/account/positions?instType=SWAP', [
  { ...positions[0], lever: '12', imr: '166.66666666666666', uTime: '1760880007000' }, positions[1], ...productPositions,
], undefined, { afterCommand: leverageCommand });

// Fills exercise the recent/history overlap, distinct executions of one order,
// seconds input bounds, contract-to-base conversion and optional fee/PnL fields.
const historicalFill = {
  instId: BTC, tradeId: '9001', billId: '9101', ordId: '101', side: 'buy',
  fillPx: '38000', fillSz: '1', fillTime: '1760880001000', ts: '1760880001001',
  fee: '-0.38', feeCcy: 'USDT', fillPnl: '0', execType: 'T', posSide: 'net',
};
command({ op: 'fetchFills', symbol: 'BTCUSDT', from: 1760879999, to: 1760880100, limit: 3 });
const fillsQuery = 'instType=SWAP&instId=BTC-USDT-SWAP&begin=1760879999000&end=1760880100000&limit=3';
http('GET', `/api/v5/trade/fills?${fillsQuery}`, [historicalFill]);
http('GET', `/api/v5/trade/fills-history?${fillsQuery}`, [historicalFill, {
  ...historicalFill, tradeId: '9002', billId: '9102', fillSz: '2', fillPx: '37999.9',
  fillTime: '1760880002000', fee: '-0.759998', fillPnl: '1', execType: 'M',
}]);

command({ op: 'fetchOrderHistory', symbol: 'BTCUSDT', from: 1760879999000, to: historyNow, limit: 3 });
const orderQuery = `instType=SWAP&instId=BTC-USDT-SWAP&begin=1760879999000&end=${historyNow}&limit=100`;
const recentFilled = order({ state: 'filled', cTime: String(historyNow - 2000), uTime: String(historyNow - 1000), accFillSz: '4' });
http('GET', `/api/v5/trade/orders-history?${orderQuery}`, [
  recentFilled,
  order({ ordId: '303', state: 'canceled', cTime: String(historyNow - 1000), uTime: String(historyNow), sz: '2', accFillSz: '0', avgPx: '', px: '39000' }),
]);
http('GET', `/api/v5/trade/orders-history-archive?${orderQuery}`, [
  { ...recentFilled, state: 'canceled', accFillSz: '1' },
  order({ ordId: 'archive-304', state: 'filled', cTime: '1760880000000', uTime: '1760880002000', accFillSz: '4' }),
]);

command({ op: 'fetchIncome', from: 1760879999000, to: 1760880100000, limit: 2 });
http('GET', '/api/v5/account/bills-archive?instType=SWAP&begin=1760879999000&end=1760880100000&limit=100', [
  { instId: BTC, billId: '9201', tradeId: '9002', type: '2', pnl: '1', fee: '-0.759998', balChg: '2.240002', ccy: 'USDT', ts: '1760880003000' },
  { instId: ETH, billId: '9202', tradeId: '', type: '8', pnl: '0', fee: '0', balChg: '-0.2', ccy: 'USDC', ts: '1760880004000' },
]);

if (eea) http('GET', '/api/v5/account/bills-archive?instType=FUTURES&begin=1760879999000&end=1760880100000&limit=100', [
  { instId: XPERP, billId: '9203', tradeId: 'future-fill', type: '2', pnl: '2', fee: '-0.1', balChg: '1.9', ccy: 'USD', ts: '1760880005000' },
]);

// The retained products use the same real TS native lot/control paths.
for (const [index, row] of productOrders.entries()) {
  const native = row.instId, symbol = native.replace(/-SWAP$/, '').replaceAll('-', '');
  const client = `ProductCaller${index}`, id = String(401 + index), instType = row.instType;
  const price = index === 0 ? 50000 : 40000;
  command({ op: 'placeOrders', orders: [{ symbol, type: 'limit', side: 'buy', amount: 3, price, clientOrderId: client }] });
  http('POST', '/api/v5/trade/batch-orders', [{ ordId: id, clOrdId: client, sCode: '0', sMsg: '' }], [
    { instId: native, tag: BROKER, tdMode: 'cross', side: 'buy', ordType: 'limit', px: String(price), clOrdId: client, sz: '3' },
  ]);
  const live = order({ ...row, ordId: id, clOrdId: client, sz: '3', accFillSz: '0', px: String(price), avgPx: '', uTime: '1760880007000' });
  push('private', 'orders', [live]);
  command({ op: 'cancelOrders', ids: [id] });
  http('POST', '/api/v5/trade/cancel-batch-orders', [{ ordId: id, sCode: '0', sMsg: '' }], [{ instId: native, ordId: id }]);
  push('private', 'orders', [{ ...live, state: 'canceled', uTime: '1760880008000' }]);
  const fill = { ...historicalFill, instId: native, tradeId: `product-execution-${index}`, billId: `930${index}`, fillPx: String(price), fillSz: '1', feeCcy: row.ccy, fee: '-0.001', fillPnl: '0.002' };
  command({ op: 'fetchFills', symbol, from: 1760879999, to: 1760880100, limit: 1 });
  http('GET', `/api/v5/trade/fills?instType=${instType}&instId=${native}&begin=1760879999000&end=1760880100000&limit=1`, [fill]);
  command({ op: 'fetchOrderHistory', symbol, from: 1760879999000, to: historyNow, limit: 1 });
  const productHistory = { ...live, state: 'canceled', cTime: String(historyNow - 1000), avgPx: String(price), accFillSz: '1' };
  for (const endpoint of ['orders-history', 'orders-history-archive']) {
    http('GET', `/api/v5/trade/${endpoint}?instType=${instType}&instId=${native}&begin=1760879999000&end=${historyNow}&limit=100`, [productHistory]);
  }
  command({ op: 'fetchIncome', symbol, from: 1760879999000, to: 1760880100000, limit: 1 });
  http('GET', `/api/v5/account/bills-archive?instType=${instType}&instId=${native}&begin=1760879999000&end=1760880100000&limit=100`, [
    { instId: native, billId: `940${index}`, tradeId: fill.tradeId, type: '2', pnl: '0.002', fee: '-0.001', balChg: '0.001', ccy: row.ccy, ts: '1760880009000' },
  ]);
}

// The fixed old end requires the historical route even if recent returns rows.
command({ op: 'fetchCandles', symbol: 'BTCUSDT', interval: '1m', from: 1760879940000, to: 1760880120000, limit: 2 });
const candlesQuery = 'instId=BTC-USDT-SWAP&bar=1m&limit=2&before=1760880000000&after=1760880120000';
const candleRows = [
  ['1760880060000', '40000', '40100', '39900', '40050', '10', '0.1', '4000', '1'],
  ['1760880000000', '39900', '40000', '39800', '40000', '20', '0.2', '8000', '1'],
];
http('GET', `/api/v5/market/candles?${candlesQuery}`, candleRows.slice(0, 1));
http('GET', `/api/v5/market/history-candles?${candlesQuery}`, candleRows);

// Both private pushes now differ from every REST seed: ignoring either handler
// changes the final balance/position tables and fails parity.
push('private', 'positions', [
  { ...position(BTC, '6', '39100', '12', '54', '200', '24', 'USDT'), notionalUsd: '2400', uTime: '1760880010000' },
  { ...position(ETH, '8', '2910', '20', '72', '120', '12', 'USDC'), notionalUsd: '2400', uTime: '1760880010000' },
  ...productPositions,
]);
push('private', 'account', [{ totalEq: eea ? '45400' : '45300', details: [{ ccy: 'USDT', eq: '4100' }, { ccy: 'USDC', eq: '1200' }, { ccy: 'BTC', eq: '1' }, ...(eea ? [{ ccy: 'USD', eq: '100' }] : [])] }]);
mkdirSync(dirname(out), { recursive: true });
records.sort((a, b) => a.t - b.t);
writeFileSync(out, `${records.map((r) => JSON.stringify(r)).join('\n')}\n`);
console.log(JSON.stringify({ out, venue: values.venue, records: records.length, executions: eea ? 4 : 3, fillBaseAmounts: [0.01, 0.02, 0.0025, ...(eea ? [0.0001] : [])] }));
