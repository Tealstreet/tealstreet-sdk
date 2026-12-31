// The derived account sections at the mobile torture load (TEAL-329/TEAL-388):
// 200 orders' risk, 25 displayed positions, margin, 20 chasers, 20 TWAPs and
// their managed-order owners. Every value moves each frame, as in the torture
// stream, so no frame repeats an earlier payload.
import { frameOf, nativeValue } from './encode.mjs';

const PRICE = 0.0105;
const SYMBOL = '1000PEPEUSDT';
const ACCOUNT = 'Render Cost';

export function derivedSections(n, { orders = 200, positions = 25, algos = 20 } = {}) {
  const p = PRICE + Math.sin(n / 7) * PRICE * 0.001;
  const time = 1765180800000 + n * 60;
  const ordersRisk = {};
  for (let i = 0; i < orders; i++) {
    const price = PRICE * (i % 2 ? 1.1 + i / 10000 : 0.9 - i / 10000);
    ordersRisk[`perf-order-${i}`] = [
      { orderPnl: (price - p) * 0.001, positionSize: 0.01, fee: p * 0.000001, isLookingLikeAFullStop: false },
    ];
  }
  const displayedPositions = Array.from({ length: positions }, (_, i) => ({
    id: `perf-position-${i}`,
    symbol: i ? `MARKET${i}USDT` : SYMBOL,
    side: i % 2 ? 'short' : 'long',
    contracts: 0.01,
    entryPrice: PRICE,
    notional: p * 0.01,
    unrealizedPnl: (p - PRICE) * 0.01,
    realizedPnl: 0,
    leverage: 10,
    marginType: 'cross',
    marginSize: p * 0.001,
    liquidationPrice: null,
    lastUpdate: time,
    account: ACCOUNT,
    exchangeName: 'bybit',
    hasFullStop: true,
    hasFullTP: true,
    hasActiveChaser: true,
    hasActiveTWAP: true,
  }));
  const activeChasers = Array.from({ length: algos }, (_, i) => ({
    id: `perf-chase-${i}`,
    symbol: SYMBOL,
    size: 0.01,
    side: i % 2 ? 'sell' : 'buy',
    attempts: n,
    maxAttempts: 100000,
    isStopped: false,
  }));
  const activeTWAPs = Array.from({ length: algos }, (_, i) => ({
    id: `perf-twap-${i}`,
    accountName: ACCOUNT,
    symbol: SYMBOL,
    size: 0.1,
    side: i % 2 ? 'sell' : 'buy',
    status: 'running',
    ordersExecuted: n % 100,
    ordersCount: 100,
    ordersSizes: [0.001],
    duration: 10,
    nextOrderAt: time + 1000,
  }));
  const managedOrders = {};
  for (let i = 0; i < algos; i++) {
    managedOrders[`perf-order-${i}`] = { isFromChaser: true, chaserId: `perf-chase-${i}`, chaserAttempts: n, chaserMaxAttempts: 100000 };
    managedOrders[`perf-order-${algos + i}`] = { isFromTwap: true, twapId: `perf-twap-${i}` };
  }
  return [
    [27, activeChasers],
    [28, activeTWAPs],
    [29, ordersRisk],
    [30, displayedPositions],
    [31, { longExposure: p, shortExposure: p / 2, totalNotional: p * 1.5 }],
    [33, managedOrders],
  ];
}

/** `frames` account frames of derived sections in the given text revision. */
export function derivedStream({ frames = 300, revision = 1, ...load } = {}) {
  return Array.from({ length: frames }, (_, n) =>
    frameOf(derivedSections(n, load).map(([kind, value]) => ({ kind, revision, bytes: nativeValue(value, revision) })), n),
  );
}
