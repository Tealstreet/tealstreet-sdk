// A small Hyperliquid for the grid proof's tests: orders, attached stops, fills and `/info`
// reads for one account. It encodes one plausible behaviour, chosen per test; it is not
// evidence of what the venue does. No network primitive is used.
export const PROOF_USER = '0x14791697260e4c9a71f18484c9f997b308e59325';

export function fakeHyperliquid({ coin = 'ETH', szDecimals = 4, bid = 2000, ask = 2000.1, bidSize = 50, askSize = 50, mark = 2000,
  // Behaviour switches, each a way the real venue might differ.
  partial = true, fillLevels = true, cancelKeepsStop = false, flatRemovesStops = true, waitingHasCloid = true,
  stopFires = true, remainderSurvives = true, dropStops = false, orphanStops = false, lateMark } = {}) {
  const orders = new Map(), fills = [];
  let nextOid = 1_000, position = 0, requests = 0;
  const market = { coin, szDecimals, bid, ask, bidSize, askSize, mark };
  const open = (order) => ['open', 'waitingForFill'].includes(order.state);
  const round = (value) => Number(value.toFixed(szDecimals));
  const end = (order, state) => { order.state = state; };
  const flat = () => {
    if (position !== 0 || !flatRemovesStops) return;
    for (const order of orders.values()) if (open(order) && order.reduceOnly && order.state === 'open') end(order, 'reduceOnlyCanceled');
  };
  const fill = (order, size) => {
    fills.push({ oid: order.oid, sz: String(size), coin });
    order.left = round(order.left - size);
    position = round(position + (order.buy ? size : -size));
    if (order.left === 0) end(order, 'filled');
    for (const child of orders.values()) if (child.parent === order.oid && child.state === 'waitingForFill' && !dropStops) child.state = 'open';
    flat();
  };
  const triggers = () => {
    if (!stopFires) return;
    for (const order of orders.values()) {
      if (!order.trigger || order.state !== 'open' || position <= 0 || market.mark > order.trigger) continue;
      const size = Math.min(order.size, position);
      position = round(position - size);
      order.left = 0;
      end(order, 'filled');
      const parent = orders.get(order.parent);
      if (parent && open(parent) && !remainderSurvives) end(parent, 'siblingFilledCanceled');
      flat();
    }
  };
  /** What other traders do between two reads. */
  const step = () => {
    if (fillLevels) for (const order of orders.values()) {
      if (order.trigger || order.reduceOnly || order.state !== 'open' || !order.buy || order.price < market.bid) continue;
      order.reads = (order.reads ?? 0) + 1;
      if (lateMark !== undefined && order.reads === 6) market.mark = lateMark;
      if (order.reads === 3 && partial) fill(order, round(order.left / 2));
      else if (order.reads === 12) fill(order, order.left);
    }
    triggers();
  };
  // As seen live, an order the venue ended reports its whole size as untraded.
  const left = (order) => order.state.endsWith('anceled') ? order.size : order.left;
  const row = (order) => ({ coin, oid: order.oid, cloid: order.state === 'waitingForFill' && !waitingHasCloid ? null : order.cloid,
    side: order.buy ? 'B' : 'A', limitPx: String(order.price), sz: String(left(order)), origSz: String(order.size),
    reduceOnly: order.reduceOnly, isTrigger: order.trigger !== undefined, triggerPx: String(order.trigger ?? 0), isPositionTpsl: false,
    orderType: order.trigger === undefined ? 'Limit' : 'Stop Market', tif: order.tif ?? null, timestamp: 1, triggerCondition: 'N/A',
    children: [...orders.values()].filter((child) => child.parent === order.oid && open(child)).map(row) });
  const place = (wire, parent) => {
    const order = { oid: ++nextOid, cloid: wire.c, buy: wire.b, price: Number(wire.p), size: Number(wire.s), left: Number(wire.s),
      reduceOnly: wire.r, tif: wire.t.limit?.tif, trigger: wire.t.trigger && Number(wire.t.trigger.triggerPx), parent, state: 'open' };
    orders.set(order.oid, order);
    if (parent !== undefined) {
      const touched = orders.get(parent).left < orders.get(parent).size;
      order.state = touched && !dropStops ? 'open' : 'waitingForFill';
      return touched ? 'waitingForTrigger' : 'waitingForFill';
    }
    if (order.trigger !== undefined) return 'waitingForTrigger';
    const crosses = order.buy ? order.price >= market.ask : order.price <= market.bid;
    if (crosses && order.tif === 'Alo') { end(order, 'badAloPxRejected'); return { error: 'Post only order would have immediately matched' }; }
    if (crosses) {
      fill(order, Math.min(order.left, order.buy ? market.askSize : market.bidSize));
      if (order.left === 0) return { filled: { oid: order.oid, totalSz: String(order.size), avgPx: String(order.price) } };
      market.bid = order.price;
      market.ask = order.price * 1.001;
    }
    if (order.tif === 'Ioc') {
      const filled = order.size - order.left;
      end(order, filled ? 'filled' : 'iocCancelRejected');
      return filled ? { filled: { oid: order.oid, totalSz: String(filled), avgPx: String(order.price) } }
        : { error: 'Order could not immediately match against any resting orders.' };
    }
    return { resting: { oid: order.oid } };
  };
  const cancel = (oid) => {
    const order = orders.get(oid);
    if (!order || !open(order)) return { error: 'Order was never placed, already canceled, or filled.' };
    end(order, 'canceled');
    for (const child of orders.values()) if (child.parent === oid && open(child) && !orphanStops &&
      (child.state === 'waitingForFill' || !cancelKeepsStop)) end(child, 'canceled');
    return 'success';
  };
  const context = () => ({ midPx: String((market.bid + market.ask) / 2), markPx: String(market.mark), oraclePx: String(market.mark),
    prevDayPx: String(market.mark), funding: '0.0001', dayNtlVlm: '90000000', dayBaseVlm: '45000', openInterest: '100' });
  const state = () => ({ time: Date.now(), withdrawable: '1000', crossMaintenanceMarginUsed: '0',
    marginSummary: { accountValue: '1000', totalMarginUsed: '0', totalNtlPos: '0', totalRawUsd: '1000' },
    crossMarginSummary: { accountValue: '1000', totalMarginUsed: '0', totalNtlPos: '0', totalRawUsd: '1000' },
    assetPositions: position === 0 ? [] : [{ type: 'oneWay', position: { coin, szi: String(position), entryPx: String(market.mark),
      positionValue: String(Math.abs(position) * market.mark), unrealizedPnl: '0', liquidationPx: null, marginUsed: '1', maxLeverage: 50,
      leverage: { type: 'cross', value: 10 }, cumFunding: { allTime: '0', sinceChange: '0', sinceOpen: '0' }, returnOnEquity: '0' } }] });
  const info = (body) => {
    switch (body.type) {
      case 'metaAndAssetCtxs': return [{ universe: body.dex ? [] : [{ name: coin, szDecimals, maxLeverage: 50 }] }, body.dex ? [] : [context()]];
      case 'orderStatus': {
        step();
        const order = [...orders.values()].findLast((item) => item.cloid === body.oid && (waitingHasCloid || item.state !== 'waitingForFill'));
        return order ? { status: 'order', order: { order: row(order), status: order.state, statusTimestamp: 1 } } : { status: 'unknownOid' };
      }
      // Waiting children are listed only inside their level.
      case 'frontendOpenOrders': case 'openOrders': return body.dex ? [] : [...orders.values()].filter((order) => order.state === 'open').map(row);
      case 'clearinghouseState': return body.dex ? { ...state(), assetPositions: [] } : state();
      case 'l2Book': return { coin, time: Date.now(), levels: [[{ px: String(market.bid), sz: String(bidSize), n: 1 }], [{ px: String(market.ask), sz: String(askSize), n: 1 }]] };
      case 'activeAssetData': return { user: body.user, coin, markPx: String(market.mark), leverage: { type: 'cross', value: 10 }, maxTradeSzs: ['100', '100'], availableToTrade: ['1000', '1000'] };
      case 'userFills': return fills;
      case 'userRateLimit': return { cumVlm: '0', nRequestsUsed: requests, nRequestsCap: 10_000 };
      case 'perpDexs': return [null];
      case 'spotMetaAndAssetCtxs': return [{ universe: [], tokens: [] }, []];
      case 'spotMeta': return { universe: [], tokens: [] };
      case 'userRole': return { role: 'user' };
      case 'userAbstraction': return 'disabled';
      case 'userFees': return { userCrossRate: '0.00045', userAddRate: '0.00015' };
      case 'maxBuilderFee': return 0;
      case 'spotClearinghouseState': return { balances: [] };
      default: throw new Error(`Unscripted info read: ${body.type}`);
    }
  };
  const exchange = ({ action }) => {
    if (action.type === 'order') {
      requests += action.orders.length;
      const statuses = [];
      let parent;
      for (const wire of action.orders) {
        const refused = parent !== undefined && !open(orders.get(parent)) && orders.get(parent).state.endsWith('Rejected');
        if (refused) { statuses.push({ error: 'Parent order was rejected' }); continue; }
        statuses.push(place(wire, parent));
        if (action.grouping === 'normalTpsl') parent ??= nextOid;
      }
      triggers();
      return { status: 'ok', response: { type: 'order', data: { statuses } } };
    }
    if (action.type === 'cancel') return { status: 'ok', response: { type: 'cancel', data: { statuses: action.cancels.map(({ o }) => cancel(o)) } } };
    // Of several open orders with one client ID the venue ends the newest (seen live 2027-01-02).
    if (action.type === 'cancelByCloid') {
      const named = ({ cloid }) => [...orders.values()].findLast((order) => open(order) && order.cloid === cloid)?.oid;
      return { status: 'ok', response: { type: 'cancel', data: { statuses: action.cancels.map((row) => cancel(named(row))) } } };
    }
    throw new Error(`Unscripted write: ${action.type}`);
  };
  return {
    market, orders,
    get position() { return position; },
    answer: (path, body) => path === '/info' ? info(body) : exchange(body),
    updates: () => [...orders.values()].filter((order) => order.state !== 'waitingForFill')
      .map((order) => ({ order: row(order), status: order.state, statusTimestamp: Date.now() })),
    live: () => [...orders.values()].filter(open),
  };
}
