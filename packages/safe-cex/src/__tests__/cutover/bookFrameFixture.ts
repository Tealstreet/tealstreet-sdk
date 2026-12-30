import type { Market } from '../../generated/Market';

import { nativeStoreFrame } from './nativeFixture';

export type FixtureLevel = readonly [price: number, amount: number];
type Side = readonly FixtureLevel[];

const BOOK = 5;
const BOOK_DELTA = 15;

/** Append one BOOK or BOOK_DELTA section, for the market at `index`, to real frame bytes. */
function withBook(base: ArrayBuffer, kind: number, index: number, bids: Side, asks: Side): ArrayBuffer {
  const full = kind === BOOK;
  const length = 16 + (bids.length + asks.length) * (full ? 24 : 16);
  const result = new ArrayBuffer(base.byteLength + 8 + length);
  new Uint8Array(result).set(new Uint8Array(base));
  const view = new DataView(result);
  view.setUint16(6, view.getUint16(6, true) + 1, true);
  let at = base.byteLength;
  view.setUint16(at, kind, true);
  view.setUint32(at + 4, length, true);
  at += 8;
  for (const value of [index, bids.length, asks.length, 0]) {
    view.setUint32(at, value, true);
    at += 4;
  }
  for (const side of [bids, asks]) {
    let total = 0;
    for (const [price, amount] of side) {
      total += amount;
      for (const value of full ? [price, amount, total] : [price, amount]) {
        view.setFloat64(at, value, true);
        at += 8;
      }
    }
  }
  return result;
}

/** A snapshot frame carrying one market and its full book. Levels must be sorted, best first. */
export const bookSnapshotFrame = (market: Market, bids: Side, asks: Side): ArrayBuffer =>
  withBook(nativeStoreFrame({ markets: [market] }), BOOK, 0, bids, asks);

/** A frame with changed levels only; an amount of 0 deletes that price. */
export const bookDeltaFrame = (market: Market, bids: Side, asks: Side): ArrayBuffer =>
  withBook(nativeStoreFrame({}, [market.symbol]), BOOK_DELTA, 0, bids, asks);

export const bookMarket = (symbol: string, contractSize?: number, isInverse?: boolean): Market => ({
  id: symbol,
  symbol,
  base: 'BTC',
  quote: 'USD',
  active: true,
  precision: { amount: 1, price: 0.1 },
  limits: { amount: { min: 1, max: 1_000_000 }, leverage: { min: 1, max: 100 } },
  contractSize,
  isInverse,
  reduceOnlyMarket: true,
});
