// Native OKX v5 cash-spot replay with an expected-state oracle.
// Run gate.mjs with --correctness-only --venue <venue> --books '' on the generated tape.
import { writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

export function buildOkxSpotTape(venue) {
  const demo = venue === 'okxdemospot';
  const rest = demo ? 'https://openapi.okx.com' : 'https://www.okx.com';
  const socket = `wss://${demo ? 'wspap' : 'ws'}.okx.com/ws/v5`;
  const epoch = 1761571200000;
  const instId = 'BTC-USDT';
  const symbol = 'BTCUSDT';
  const tag = '4415b2ef965e42BC';
  const records = [{ t: 0, type: 'meta', private: true, epoch }];
  let t = 0;
  let commands = 0;
  const http = (method, path, data, requestBody, afterCommand) => records.push({
    t: 0, type: 'http', method, url: `${rest}/api/v5/${path}`, status: 200,
    requestBody, afterCommand, body: JSON.stringify({ code: '0', data }),
  });
  const ws = (role, payload) => records.push({
    t: t += 400, type: 'ws', url: `${socket}/${role}`, text: JSON.stringify(payload),
  });
  const command = (op, fields) => {
    records.push({ t: t += 400, type: 'command', op, ...fields });
    return ++commands;
  };
  const detail = (ccy, cashBal, eqUsd) => ({ ccy, cashBal, availBal: cashBal, eq: cashBal, eqUsd });
  const start = { details: [detail('USDT', '100', '100')] };
  http('GET', 'public/instruments?instType=SPOT', [{
    instId, instType: 'SPOT', baseCcy: 'BTC', quoteCcy: 'USDT', state: 'live',
    lotSz: '0.00001', minSz: '0.0001', tickSz: '0.1', maxLmtSz: '100', maxMktSz: '1000000',
  }]);
  http('GET', 'market/tickers?instType=SPOT', [{
    instId, last: '40000', open24h: '39000', bidPx: '39999.9', askPx: '40000.1',
    vol24h: '1.25', volCcy24h: '50000',
  }]);
  http('GET', 'account/config', [{ posMode: 'long_short_mode', acctLv: '2' }]);
  http('GET', 'account/balance', [start]);
  http('GET', 'trade/orders-pending?instType=SPOT', []);
  for (const kind of ['oco', 'conditional', 'trigger', 'move_order_stop']) {
    http('GET', `trade/orders-algo-pending?instType=SPOT&ordType=${kind}`, []);
  }
  // OKX confirms each order topic; orders stay stale until it does (TEAL-935).
  for (const [role, channels] of [['private', ['orders']], ['business', ['orders-algo', 'algo-advance']]]) {
    ws(role, { event: 'login', code: '0' });
    for (const channel of channels) records.push({ t, type: 'ws', url: `${socket}/${role}`,
      text: JSON.stringify({ event: 'subscribe', arg: { channel, instType: 'SPOT' } }) });
  }
  ws('public', { arg: { channel: 'tickers', instId }, data: [{
    instId, instType: 'SPOT', last: '40000', open24h: '39000', bidPx: '39999.9', askPx: '40000.1',
    vol24h: '1.25', volCcy24h: '50000',
  }] });
  records.push({ t, type: 'ws', url: `${socket}/business`, text: 'pong' });

  const order = { instId, instType: 'SPOT', tdMode: 'cash', side: 'buy', sz: '0.001' };
  const push = (row) => ws('private', { arg: { channel: 'orders', instType: 'SPOT' }, data: [row] });
  const limit = { ...order, ordId: '1', ordType: 'post_only', clOrdId: 'SpotLimit', px: '39000', accFillSz: '0', state: 'live' };
  command('placeOrders', { orders: [{ symbol, type: 'limit', side: 'buy', amount: 0.001,
    price: 39000, timeInForce: 'PostOnly', clientOrderId: limit.clOrdId }] });
  http('POST', 'trade/batch-orders', [{ ordId: '1', clOrdId: limit.clOrdId, sCode: '0' }], [{
    instId, tdMode: 'cash', tag, side: 'buy', ordType: 'post_only', clOrdId: limit.clOrdId, sz: '0.001', px: '39000',
  }]);
  push(limit);
  const amendStage = command('amendOrder', { id: '1', price: 38900, amount: 0.001 });
  http('POST', 'trade/amend-order', [{ ordId: '1', sCode: '0' }], { instId, ordId: '1', newPx: '38900', newSz: '0.001' });
  const amended = { ...limit, px: '38900' };
  http('GET', 'trade/orders-pending?instType=SPOT', [amended], undefined, amendStage);
  push(amended);
  const cancelStage = command('cancelOrders', { ids: ['1'] });
  http('POST', 'trade/cancel-batch-orders', [{ ordId: '1', sCode: '0' }], [{ instId, ordId: '1' }]);
  http('GET', 'trade/orders-pending?instType=SPOT', [], undefined, cancelStage);
  push({ ...amended, state: 'canceled' });

  command('placeOrders', { orders: [{ symbol, type: 'market', side: 'buy', amount: 0.001, clientOrderId: 'SpotMarket' }] });
  http('POST', 'trade/batch-orders', [{ ordId: '2', clOrdId: 'SpotMarket', sCode: '0' }], [{
    instId, tdMode: 'cash', tag, side: 'buy', ordType: 'market', clOrdId: 'SpotMarket', sz: '0.001',
    tgtCcy: 'base_ccy', banAmend: true,
  }]);
  const timestamp = String(epoch + t + 400);
  push({ ...order, ordType: 'market', ordId: '2', clOrdId: 'SpotMarket', state: 'filled', tgtCcy: 'base_ccy',
    fillPx: '40000', avgPx: '40000', accFillSz: '0.001', fillSz: '0.001', tradeId: '42', fillTime: timestamp });
  ws('private', { arg: { channel: 'account' }, data: [{ details: [detail('USDT', '60', '60'), detail('BTC', '0.001', '40')] }] });

  command('fetchFills', { symbol, limit: 1 });
  http('GET', `trade/fills?instType=SPOT&instId=${instId}&limit=1`, [{
    instId, instType: 'SPOT', tradeId: '42', billId: '102', ordId: '2', side: 'buy', fillPx: '40000',
    fillSz: '0.001', fillTime: timestamp, fee: '0', feeCcy: 'BTC', execType: 'T',
  }]);
  command('fetchOrderHistory', { symbol, limit: 1 });
  http('GET', `trade/orders-history?instType=SPOT&instId=${instId}&limit=100`, [{
    ...order, ordType: 'market', ordId: '2', state: 'filled', tgtCcy: 'base_ccy', avgPx: '40000',
    accFillSz: '0.001', cTime: timestamp, uTime: timestamp,
  }]);

  const cash = (total) => ({ free: total, used: 0, total, upnl: 0 });
  records[0].oracle = 'rust-only';
  records[0].expected = {
    account: {
      hedged: false,
      balance: { ...cash(100), currencies: { USDT: cash(60), BTC: cash(0.001) } },
      orders: [], positions: [], flatPositionPnl: [], settings: [],
      fills: [{ id: '2', symbol, side: 'buy', amount: 0.001, price: 40000, executionId: '42',
        fee: null, timestamp: null }],
    },
    commands: [
      { ok: ['1'] }, { ok: ['1'] }, { ok: [] }, { ok: ['2'] },
      { ok: [{ id: '42', timestamp: Number(timestamp) / 1000, symbol, orderId: '2', price: 40000,
        qty: 0.001, side: 'buy', commission: 0, commissionAsset: 'BTC', maker: false }] },
      { ok: [{ id: '2', symbol, side: 'buy', type: 'market', status: 'closed', averagePrice: 40000,
        amount: 0.001, filled: 0.001, reduceOnly: false, positionSide: 'both',
        createdTime: Number(timestamp), updatedTime: Number(timestamp) }] },
    ],
  };
  return records;
}

if (process.argv[1] && fileURLToPath(import.meta.url) === resolve(process.argv[1])) {
  const { values: { venue, out } } = parseArgs({ options: {
    venue: { type: 'string', default: 'okxspot' },
    out: { type: 'string' },
  } });
  if (!['okxspot', 'okxdemospot'].includes(venue) || !out) throw new Error('Expected a Spot venue and --out');
  writeFileSync(out, buildOkxSpotTape(venue).map(record => JSON.stringify(record)).join('\n') + '\n');
}
