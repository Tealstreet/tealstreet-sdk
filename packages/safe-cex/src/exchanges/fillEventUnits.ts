import type { ExchangeName, Market, OrderFillEvent } from '../types';

/**
 * The unit of `OrderFillEvent.amount`, for venues whose fill event is VERIFIED
 * to report one execution: `native` = the unit orders are placed in, `base` =
 * base-asset quantity. A venue absent here is unverified — it emits a running
 * total, a terminal total, two events per execution, or a unit nobody checked —
 * and must not drive anything that adds fills up (provisional positions).
 */
const FILL_EVENT_UNITS: Partial<Record<ExchangeName, 'native' | 'base'>> = {
  bybit: 'native',
  bybitdemo: 'native',
  bybitinverse: 'native',
  bybitspot: 'native',
  hyrotrader: 'native',
  paper: 'native',
  bitrue: 'native',
  binance: 'native',
  binancepm: 'native',
  binancespot: 'native',
  hyperliquid: 'native',
  hyperliquidspot: 'native',
  grvt: 'native',
  asterdex: 'native',
  weex: 'native',
  backpack: 'native',
  // each `fills.ALL` row is one execution in base units, contract size 1; seen live on a two-part fill (TEAL-1181)
  paradex: 'native',
  okx: 'base',
  okxeu: 'base',
  okxspot: 'base',
  okxdemospot: 'base',
  okxdemo: 'base',
  okxeudemo: 'base',
  kucoin: 'base',
  blofin: 'base',
  mexc: 'base',
};

export const fillEventUnits = (exchangeName: string): 'native' | 'base' | undefined =>
  FILL_EVENT_UNITS[exchangeName as ExchangeName];

export interface FillNativeSize {
  /** In the unit orders are placed in; 0 when nothing says how much filled. */
  readonly size: number;
  /** False when a stand-in sized it, or nothing could: it holds only until the position is read. */
  readonly exact: boolean;
}

const isPrice = (price: number | undefined): price is number =>
  price !== undefined && Number.isFinite(price) && price > 0;

/**
 * A fill's size in the unit orders are placed in; undefined for a venue whose fill event is unverified. A fill in
 * coins on an inverse market takes a price to size: its own, else the first valid of `known`. That stand-in is for the
 * size alone, never the fill's price. A fill without a price still happened, so it never counts as nothing.
 */
export const fillNativeSize = (
  exchangeName: string,
  market: Pick<Market, 'contractSize' | 'isInverse'>,
  fill: Pick<OrderFillEvent, 'amount' | 'price'>,
  known: readonly (number | undefined)[],
): FillNativeSize | undefined => {
  const units = fillEventUnits(exchangeName);
  if (!units || !(Number.isFinite(fill.amount) && fill.amount > 0)) return undefined;
  if (units === 'native') return { size: fill.amount, exact: true };
  const contractSize = market.contractSize || 1;
  if (!market.isInverse) return { size: fill.amount / contractSize, exact: true };
  const exact = isPrice(fill.price);
  const price = exact ? fill.price : known.find(isPrice);
  return { size: price === undefined ? 0 : (fill.amount * price) / contractSize, exact };
};

export const FILL_EVENT_UNIT_VENUES = Object.keys(FILL_EVENT_UNITS);
