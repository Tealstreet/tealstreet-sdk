import type { Frame } from '@tealstreet/safe-cex-wasm/wire';
import type { Ticker } from '../generated/Ticker';
import type { Market } from '../types';
export type PackedTickerDelta = [index: number, mask: number, ...values: number[]];
export type TickerObservations = Array<[number, NonNullable<Ticker['observedAt']>]>;

import { TICKER_FIELDS, TICKER_RECEIPT } from '@tealstreet/safe-cex-wasm/wire';

/** One delivery of a watched ticker by its venue, whether or not anything changed. */
export type TickerReceipt = Readonly<{
  symbol: string;
  last: number;
  /** False while `last` is a mid or mark standing in for a trade print. */
  lastIsTrade: boolean;
  /** The delivery reported `last`; false when it carried other fields and `last` was kept. */
  lastReported: boolean;
}>;

/** Decode native columns; NaN is the packed absence marker only for midpoint. */
export function readTickerFrame(
  table: ReturnType<Frame['tickers']>,
  marketAt: (index: number) => Pick<Market, 'id' | 'symbol'> | undefined,
): Ticker[] | undefined {
  if (!table) return undefined;
  const rows: Ticker[] = [];
  for (let i = 0; i < table.count; i++) {
    const market = marketAt(table.market[i]);
    const identity = market ?? table.identity?.(i);
    if (!identity) throw new Error('Missing native ticker identity');
    const midPrice = table.midPrice?.[i];
    rows.push({
      id: identity.id,
      symbol: identity.symbol,
      bid: table.bid[i],
      ask: table.ask[i],
      last: table.last[i],
      mark: table.mark[i],
      index: table.index[i],
      ...(midPrice !== undefined && !Number.isNaN(midPrice) && { midPrice }),
      percentage: table.percentage[i],
      openInterest: table.openInterest[i],
      fundingRate: table.fundingRate[i],
      fundingTime: table.fundingTime[i],
      volume: table.volume[i],
      quoteVolume: table.quoteVolume[i],
    });
  }
  return rows;
}

export function readTickerDeltaFrame(frame: Frame, count: number, hasSnapshot = false): PackedTickerDelta[] | undefined {
  const deltas = frame.tickerDeltas();
  if (!deltas || hasSnapshot) return undefined;
  const packed: PackedTickerDelta[] = [];
  for (let i = 0; i < deltas.length;) {
    const row = deltas[i];
    const mask = deltas[i + 1];
    if (!Number.isInteger(row) || row < 0 || row >= count || !Number.isInteger(mask) || mask <= 0 || mask >= 1 << TICKER_FIELDS.length) {
      throw new Error('Invalid ticker delta row or mask');
    }
    let width = 0;
    for (let field = 0; field < TICKER_FIELDS.length; field++) if (mask & (1 << field)) width++;
    if (i + 2 + width > deltas.length) throw new Error('Truncated ticker delta');
    // An indexed copy: spreading a typed-array view runs its iterator per value on Hermes.
    const entry: PackedTickerDelta = [row, mask];
    for (let value = i + 2; value < i + 2 + width; value++) entry.push(deltas[value]);
    packed.push(entry);
    i += 2 + width;
  }
  return packed;
}

export function readTickerObservationFrame(frame: Frame, rows: readonly Ticker[]): TickerObservations | undefined {
  const observations = frame.tickerObservations();
  if (!observations) return undefined;
  const times: TickerObservations = [];
  for (let i = 0; i < observations.length; i += 4) {
    const row = observations[i];
    if (!rows[row]) throw new Error('Invalid ticker observation row');
    times.push([row, [
      Number.isFinite(observations[i + 1]) ? observations[i + 1] : null,
      Number.isFinite(observations[i + 2]) ? observations[i + 2] : null,
      Number.isFinite(observations[i + 3]) ? observations[i + 3] : null,
    ]]);
  }
  return times;
}

export function readTickerReceiptFrame(frame: Frame, rows: readonly Ticker[]): TickerReceipt[] {
  // Optional: a wire reader older than the section has no method for it.
  const packed = frame.tickerReceipts?.();
  const receipts: TickerReceipt[] = [];
  for (let i = 0; packed && i < packed.length; i += 2) {
    const row = rows[packed[i]];
    if (!row) throw new Error('Invalid ticker receipt row');
    receipts.push({
      symbol: row.symbol,
      last: row.last,
      lastIsTrade: (packed[i + 1] & TICKER_RECEIPT.LAST_IS_TRADE) !== 0,
      lastReported: (packed[i + 1] & TICKER_RECEIPT.LAST_REPORTED) !== 0,
    });
  }
  return receipts;
}
