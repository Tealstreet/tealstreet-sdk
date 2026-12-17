// FrameStore ORDERS ingest benchmark (TEAL-388): 200 open orders, the mobile torture
// harness's account load. Run `yarn bench:orders` from packages/safe-cex; with
// NODE_OPTIONS=--jitless it approximates Hermes, an interpreter, the number that matters.
import type { Order } from '../../generated/Order';

import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import { OrderSide } from '../../generated/OrderSide';
import { OrderStatus } from '../../generated/OrderStatus';
import { OrderTimeInForce } from '../../generated/OrderTimeInForce';
import { OrderType } from '../../generated/OrderType';
import { FrameStore } from '../../store/frameStore';
import { nativeStoreFrame } from '../cutover/nativeFixture';

const ORDERS = 200;
const FRAMES = 1000;
const ROUNDS = 7;
const SYMBOL = 'SYM0USDT';
const START = Date.UTC(2026, 11, 8);

const order = (i: number, lastUpdate: number, filled = 0): Order => ({
  id: `torture-9f2c-order-${i}`,
  clientOrderId: `torture-9f2c-client-${i}`,
  symbol: SYMBOL,
  status: OrderStatus.Open,
  type: OrderType.Limit,
  side: i % 2 ? OrderSide.Sell : OrderSide.Buy,
  price: 0.0123 * (i % 2 ? 1.1 + i / 10000 : 0.9 - i / 10000),
  amount: 0.001,
  filled,
  remaining: 0.001 - filled,
  reduceOnly: false,
  timeInForce: OrderTimeInForce.PostOnly,
  lastUpdate,
});

/** Each case is the ORDERS census of one account frame, `n` counting 60 ms native flushes. */
const CASES: Record<string, (n: number) => Order[]> = {
  // An equal census: a periodic orders read, or any frame re-sending unchanged orders.
  unchanged: () => Array.from({ length: ORDERS }, (_, i) => order(i, START)),
  // One fill per frame: the production shape of a busy account.
  'one order changed': (n) =>
    Array.from({ length: ORDERS }, (_, i) =>
      i === n % ORDERS ? order(i, START + n * 60, 0.0001 * (1 + (n % 9))) : order(i, START),
    ),
  // The torture harness stamps every row with Date.now(): every row changes.
  'every lastUpdate changed': (n) => Array.from({ length: ORDERS }, (_, i) => order(i, START + n * 60)),
};

const now = () => performance.now();
const median = (values: number[]) => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)];

for (const [name, census] of Object.entries(CASES)) {
  const stream = Array.from({ length: FRAMES }, (_, n) => nativeStoreFrame({ orders: census(n) }, [SYMBOL]));
  const timings: number[] = [];
  for (let round = -2; round < ROUNDS; round++) {
    const store = new FrameStore();
    const start = now();
    for (const buffer of stream) store.ingest(new Frame(buffer));
    if (round >= 0) timings.push(now() - start);
    if (store.orders.length !== ORDERS) throw new Error('benchmark store lost orders');
  }
  const ms = median(timings);
  console.log(`${name}: ${((ms / FRAMES) * 1000).toFixed(1)} µs per frame (${ms.toFixed(1)} ms per ${FRAMES} frames)`);
}
