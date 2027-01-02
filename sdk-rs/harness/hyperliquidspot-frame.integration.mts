import test from 'node:test';
import assert from 'node:assert/strict';
import { HYPERLIQUID_SPOT_REPLAY, validateHyperliquidSpotRequest } from './hyperliquidspot.mjs';
import { hyperliquidSpotMeta, hyperliquidSpotBalance } from './private-tape-hyperliquidspot.mjs';
import { spotRig, spotResponse } from './spot-host-rig.mjs';
function rig({ nativePurr = false, mismatchedStatusCoin = false } = {}) {
  // PURR's native id is the literal pair; other pairs use the catalogue's @index.
  // https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint#perpetuals-vs-spot
  const coin = nativePurr ? 'PURR/USDC' : '@1';
  const meta = structuredClone(hyperliquidSpotMeta);
  if (nativePurr) {
    meta[0].universe[0].name = coin;
    meta[0].universe[0].index = 0;
    meta[1][0].coin = coin;
  }
  let oid = 900;
  let rejectCancel = false;
  // What the venue lists: a read after the ack must show the order it just accepted.
  const open = new Map();
  // An ended order leaves the listing, but `orderStatus` still answers for it.
  const ended = new Map();
  const cancel = (id) => { ended.set(id, open.get(id)); open.delete(id); };
  const r = spotRig('hyperliquidspot', HYPERLIQUID_SPOT_REPLAY, (request) => {
    validateHyperliquidSpotRequest({ ...request, now: 1792454400000 });
    const body = JSON.parse(request.body);
    if (body.type === 'spotMetaAndAssetCtxs') return spotResponse(meta);
    if (body.type === 'spotClearinghouseState') return spotResponse(hyperliquidSpotBalance);
    if (body.type === 'frontendOpenOrders') return spotResponse([...open.values()]);
    if (body.type === 'orderStatus') return spotResponse({ status: 'order', order: { status: open.has(body.oid) ? 'open' : 'canceled', statusTimestamp: 1792454400000, order: { ...(open.get(body.oid) ?? ended.get(body.oid)), ...(mismatchedStatusCoin && { coin: 'HYPE/USDC' }) } } });
    assert(new URL(request.url).pathname === '/exchange');
    // Every order here has its own client ID, so a cancel names that (TEAL-1596).
    if (body.action.type === 'cancelByCloid' && !rejectCancel) for (const { cloid } of body.action.cancels) cancel([...open.values()].find((row) => row.cloid === cloid).oid);
    if (body.action.type === 'cancelByCloid') return spotResponse({ status: 'ok', response: { type: 'cancel', data: { statuses: rejectCancel ? [{ error: 'Order was never placed' }] : ['success'] } } });
    // An accepted modify cancels the original and rests the new order under a new oid (TEAL-29).
    if (body.action.type === 'batchModify') {
      const statuses = body.action.modifies.map(({ oid: original, order }) => {
        const row = open.get(original);
        cancel(original);
        const moved = { ...row, oid: ++oid, limitPx: order.p, sz: order.s, origSz: order.s, tif: 'Alo', cloid: order.c ?? null };
        open.set(moved.oid, moved);
        return { resting: { oid: moved.oid, ...(order.c && { cloid: order.c }) } };
      });
      return spotResponse({ status: 'ok', response: { type: 'order', data: { statuses } } });
    }
    assert.equal(body.action.type, 'order');
    // HL lists each order with the cloid it was placed with, or null.
    const statuses = body.action.orders.map(() => ({ resting: { oid: ++oid } }));
    statuses.forEach(({ resting }, index) => open.set(resting.oid, { coin, side: 'B', limitPx: '90', sz: '0.25', origSz: '0.25', oid: resting.oid, cloid: body.action.orders[index].c ?? null, timestamp: 1792454400000, orderType: 'Limit', tif: 'Gtc', reduceOnly: false, isTrigger: false, isPositionTpsl: false, triggerPx: '0', triggerCondition: 'N/A', children: [] }));
    return spotResponse({ status: 'ok', response: { type: 'order', data: { statuses } } });
  });
  return {
    ...r,
    async quote() {
      await r.command({ op: 'subscribeOrderBook', symbol: 'PURR/USDC' });
      await r.send(r.sockets.find(socket => !socket.closed), {
        channel: 'l2Book', data: { coin, time: 1792454400000,
          levels: [[{ px: '99.12', sz: '1' }], [{ px: '101.12', sz: '1' }]] },
      });
    },
    rejectCancel() { rejectCancel = true; },
  };
}
test('compiled Hyperliquid Spot keeps accepted native IDs for cancel and validates the cancel ACK', async () => {
  const r = rig();
  try {
    await r.start(); r.assertLoaded();
    const ids = await r.command({ op: 'placeOrders', orders: [{ symbol: 'PURR/USDC', type: 'limit', side: 'buy', amount: 0.25, price: 90 }] });
    assert.deepEqual(ids, ['901']);
    await r.command({ op: 'cancelOrders', ids });
    const writes = r.requests.filter((request) => new URL(request.url).pathname === '/exchange').map((request) => JSON.parse(request.body).action);
    assert.deepEqual(writes[1], { type: 'cancelByCloid', cancels: [{ asset: 10001, cloid: writes[0].orders[0].c }] });
    assert.equal(writes[0].orders[0].r, false);
    // A spot order never needs the approval, and this account confirms none (TEAL-950).
    assert.equal(writes[0].builder, undefined);
  } finally { r.dispose(); }
});
// A sell only reduces, and a standalone spot account never confirms an approval at startup.
test('compiled Hyperliquid Spot sells without the builder', async () => {
  const r = rig();
  try {
    await r.start();
    await r.command({ op: 'placeOrders', orders: [{ symbol: 'PURR/USDC', type: 'limit', side: 'sell', amount: 0.25, price: 110 }] });
    const [write] = r.requests.filter((request) => new URL(request.url).pathname === '/exchange').map((request) => JSON.parse(request.body).action);
    assert.equal(write.orders[0].b, false);
    assert.equal(write.builder, undefined);
  } finally { r.dispose(); }
});
// A spot buy's cancel-then-replace amend reads no approval and is never refused for one.
test('compiled Hyperliquid Spot amends an unapproved buy without the builder', async () => {
  const r = rig();
  try {
    await r.start();
    await r.command({ op: 'placeOrders', orders: [{ symbol: 'PURR/USDC', type: 'limit', side: 'buy', amount: 0.25, price: 90 }] });
    await r.command({ op: 'amendOrder', id: '901', price: 101 });
    const writes = r.requests.filter((request) => new URL(request.url).pathname === '/exchange').map((request) => JSON.parse(request.body).action);
    assert.deepEqual(writes.map((action) => action.type), ['order', 'cancelByCloid', 'order']);
    assert.equal(writes[2].builder, undefined);
    assert.equal(r.requests.some((request) => request.body?.includes('maxBuilderFee')), false);
  } finally { r.dispose(); }
});
// Above the 100 mid an amend may execute, so it cancels then replaces.
test('compiled Hyperliquid Spot failed cancel cannot authorize amend replacement', async () => {
  const r = rig();
  try {
    await r.start();
    await r.command({ op: 'placeOrders', orders: [{ symbol: 'PURR/USDC', type: 'limit', side: 'buy', amount: 0.25, price: 90 }] });
    r.rejectCancel();
    await assert.rejects(r.command({ op: 'amendOrder', id: '901', price: 101 }), {
      message: 'We couldn’t confirm this change. Check your open orders before trying again.',
      outcome: 'unknown',
    });
    const actions = r.requests.filter((request) => new URL(request.url).pathname === '/exchange').map((request) => JSON.parse(request.body).action.type);
    assert.deepEqual(actions, ['order', 'cancelByCloid']);
  } finally { r.dispose(); }
});
test('compiled Hyperliquid Spot amends a passive limit with one batchModify and adopts the new oid', async () => {
  const r = rig();
  try {
    await r.start();
    await r.command({ op: 'placeOrders', orders: [{ symbol: 'PURR/USDC', type: 'limit', side: 'buy', amount: 0.25, price: 90 }] });
    await r.quote();
    const result = await r.command({ op: 'amendOrder', id: '901', price: 91 });
    const writes = r.requests.filter((request) => new URL(request.url).pathname === '/exchange').map((request) => JSON.parse(request.body).action);
    assert.deepEqual(writes.map((action) => action.type), ['order', 'batchModify']);
    const [modify] = writes[1].modifies;
    assert.equal(modify.oid, 901);
    assert.equal(modify.order.a, 10001);
    assert.equal(modify.order.p, '91');
    assert.equal(modify.order.r, false);
    assert.equal(modify.order.c, writes[0].orders[0].c);
    assert.equal('a' in writes[1], false);
    assert.deepEqual(result.orderIds, ['902']);
    assert.equal(result.clientOrderId, writes[0].orders[0].c);
  } finally { r.dispose(); }
});
test('compiled Hyperliquid Spot unsupported standalone protections reject before exchange writes', async () => {
  const r = rig();
  try {
    await r.start();
    for (const type of ['stop_market', 'take_profit_market', 'trailing_stop_market'])
      await assert.rejects(r.command({ op: 'placeOrders', orders: [{ symbol: 'PURR/USDC', type, side: 'sell', amount: 1, price: 80 }] }));
    assert.equal(r.requests.filter((request) => new URL(request.url).pathname === '/exchange').length, 0);
  } finally { r.dispose(); }
});


test('compiled Hyperliquid Spot accepts the documented native PURR pair in amend sizing', async () => {
  const r = rig({ nativePurr: true });
  try {
    await r.start();
    await r.command({ op: 'placeOrders', orders: [{ symbol: 'PURR/USDC', type: 'limit', side: 'buy', amount: 0.25, price: 90 }] });
    r.rejectCancel();
    await assert.rejects(r.command({ op: 'amendOrder', id: '901', price: 101 }), {
      message: 'We couldn’t confirm this change. Check your open orders before trying again.',
      outcome: 'unknown',
    });
    const actions = r.requests.filter((request) => new URL(request.url).pathname === '/exchange').map((request) => JSON.parse(request.body).action);
    assert.deepEqual(actions.map(action => action.type), ['order', 'cancelByCloid']);
    assert.deepEqual(actions[1].cancels, [{ asset: 10000, cloid: actions[0].orders[0].c }]);
  } finally { r.dispose(); }
});

test('compiled Hyperliquid Spot refuses a different sizing coin before cancel', async () => {
  const r = rig({ mismatchedStatusCoin: true });
  try {
    await r.start();
    await r.command({ op: 'placeOrders', orders: [{ symbol: 'PURR/USDC', type: 'limit', side: 'buy', amount: 0.25, price: 90 }] });
    await r.quote();
    await assert.rejects(r.command({ op: 'amendOrder', id: '901', price: 91 }), /sizing response does not identify the amended order/);
    const actions = r.requests.filter((request) => new URL(request.url).pathname === '/exchange').map((request) => JSON.parse(request.body).action.type);
    assert.deepEqual(actions, ['order']);
  } finally { r.dispose(); }
});


test('compiled Hyperliquid Spot refuses a passive amend without quote evidence before any modify', async () => {
  const r = rig();
  try {
    await r.start();
    await r.command({ op: 'placeOrders', orders: [{ symbol: 'PURR/USDC', type: 'limit', side: 'buy', amount: 0.25, price: 90 }] });
    await assert.rejects(r.command({ op: 'amendOrder', id: '901', price: 91 }), {
      message: /fresh opposing quote is unavailable/, outcome: 'notSent',
    });
    const writes = r.requests.filter(request => new URL(request.url).pathname === '/exchange');
    assert.deepEqual(writes.map(request => JSON.parse(request.body).action.type), ['order']);
  } finally { r.dispose(); }
});
