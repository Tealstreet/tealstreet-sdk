import type { EngineCapabilities, OptionCapabilities, QuantityUnits } from './capabilities.mjs';
export type { EngineCapabilities, OptionCapabilities, QuantityUnits } from './capabilities.mjs';
import type { StoreData } from '../../../../packages/safe-cex/src/generated/StoreData.js';
import type { Balance } from '../../../../packages/safe-cex/src/generated/Balance.js';
export type { Balance } from '../../../../packages/safe-cex/src/generated/Balance.js';
export type { CoinBalance } from '../../../../packages/safe-cex/src/generated/CoinBalance.js';
/** Reader for the engine's flush frame. See wire.mjs and docs/plans/RUST_REWRITE.md. */
export const SECTION: {
  STRINGS: 1;
  MARKETS: 2;
  TICKERS: 3;
  TICKER_DELTAS: 4;
  BOOK: 5;
  CANDLES: 6;
  ORDERS: 7;
  POSITIONS: 8;
  BALANCE: 9;
  STATUS: 10;
  FILLS: 11;
  SETTINGS: 12;
  PREDICTION_MARKETS: 13;
  PREDICTION_HOLDINGS: 14;
  BOOK_DELTA: 15;
  INSTRUMENT_CLASSIFICATIONS: 16;
  DERIVATIVE_PRODUCTS: 17;
  POSITION_GREEKS: 18;
  CAPABILITIES: 19;
  UNDERLYING_TOKENS: 20;
  ACCOUNT_READ: 21;
  VENUE_STATE: 22;
  ORDERS_READ: 23;
  TICKER_OBSERVATIONS: 24;
  MESSAGE_HANDLER_STATS: 25;
  SOCKET_HEALTH: 26;
  ACTIVE_CHASERS: 27;
  ACTIVE_TWAPS: 28;
  ORDERS_RISK: 29;
  DISPLAYED_POSITIONS: 30;
  DISPLAYED_MARGIN: 31;
  BALANCE_INFO: 32;
  MANAGED_ORDERS: 33;
  PUBLIC_MESSAGE_HANDLER_STATS: 34;
  REQUEST_STATS: 35;
  ORDERS_READ_TOKEN: 36;
  OPTION_TICKERS: 37;
  TICKER_RECEIPTS: 38;
  POSITIONS_COMPLETE_EXCEPT: 39;
  TICKER_REFERENCES: 40;
  ACTIVE_GRIDS: 41;
  ORDERS_STALE_SYMBOLS: 42;
};
export const NONE: number;
/** `wire::ticker_receipt_flag`: last is a trade print, and last itself was reported. */
export const TICKER_RECEIPT: Readonly<{ LAST_IS_TRADE: 1; LAST_REPORTED: 2 }>;
export const TICKER_FIELDS: readonly [
  'bid', 'ask', 'last', 'mark', 'index', 'percentage',
  'openInterest', 'fundingRate', 'fundingTime', 'volume', 'quoteVolume', 'midPrice',
];
export type TickerField = (typeof TICKER_FIELDS)[number];
export const MARKET_COLUMNS: readonly [
  'precisionAmount', 'precisionPrice', 'minAmount', 'maxAmount', 'minLeverage',
  'maxLeverage', 'minPrice', 'contractSize', 'takerFee', 'makerFee',
];
export type MarketColumn = (typeof MARKET_COLUMNS)[number];
export const ORDER_TRIGGER_WORD: {
  TP_SHIFT: 0;
  SL_SHIFT: 8;
  TRIGGER_MASK: 255;
  NATIVE_ALGO: 65536;
  STOP_SCOPE_SHIFT: 17;
  STOP_SCOPE_MASK: 3;
  STOP_LOSS_ABSENT: 524288;
  POSITION_SIDE_SHIFT: 20;
  POSITION_SIDE_MASK: 3;
};
export const MARKET_FLAG: { ACTIVE: 1; INVERSE: 2; SPOT: 4; PERPETUAL: 8; EXPIRING: 16; READ_ONLY: 32; ISOLATED_ONLY: 64; REDUCE_ONLY_MARKET: 128 };
export const QUANTITY_UNITS: readonly QuantityUnits[];
/** A market's quantity convention, from its MARKETS flags. */
export function marketQuantityUnits(flags: number): QuantityUnits;

export const LOADED_FLAG: { BALANCE: 1; ORDERS: 2; MARKETS: 4; TICKERS: 8; POSITIONS: 16; POSITIONS_COMPLETE: 32; ORDERS_STALE: 64; POSITIONS_STALE: 128 };
export const STATUS_FLAG: { HEDGED: 1; LATENCY_MEASURED: 2 };
export const ORDER_COLUMNS: readonly ['price', 'amount', 'filled', 'remaining', 'lastUpdate', 'takeProfit', 'stopLoss'];
export type OrderColumn = (typeof ORDER_COLUMNS)[number];
export const POSITION_COLUMNS: readonly [
  'entryPrice', 'notional', 'leverage', 'unrealizedPnl', 'realizedPnl',
  'contracts', 'liquidationPrice', 'marginSize', 'lastUpdate', 'contractsNative', 'unrealizedPnlNative',
];
export type PositionColumn = (typeof POSITION_COLUMNS)[number];

export interface OrderEnums {
  status: 'open' | 'closed' | 'canceled' | 'creating' | 'updating' | 'canceling' | undefined;
  type: 'market' | 'limit' | 'conditional' | 'stop_market' | 'take_profit_market' | 'trailing_stop_market' | undefined;
  side: 'buy' | 'sell' | undefined;
  reduceOnly: boolean;
  close: boolean | undefined;
  rejectReason: 'PostOnly' | 'InsufficientBalance' | 'ReduceOnly' | undefined;
  timeInForce: 'GoodTillCancel' | 'ImmediateOrCancel' | 'FillOrKill' | 'PostOnly' | undefined;
  triggerType: 'mark_price' | 'last_price' | 'index_price' | undefined;
}
export function orderEnums(word: number): OrderEnums;

export interface PositionEnums {
  side: 'long' | 'short' | undefined;
  marginType: 'isolated' | 'cross' | undefined;
  positionMode: 'hedged' | 'oneway' | undefined;
}
export function positionEnums(word: number): PositionEnums;
export const ORDER_STATUS: ReadonlyArray<OrderEnums['status']>;
export const ORDER_TYPE: ReadonlyArray<OrderEnums['type']>;
export const ORDER_SIDE: ReadonlyArray<OrderEnums['side']>;
export const TIME_IN_FORCE: ReadonlyArray<OrderEnums['timeInForce']>;
export const TRIGGER_TYPE: ReadonlyArray<OrderEnums['triggerType']>;
export const REJECT_REASON: ReadonlyArray<OrderEnums['rejectReason']>;
export const POSITION_SIDE: ReadonlyArray<PositionEnums['side']>;
export const MARGIN_TYPE: ReadonlyArray<PositionEnums['marginType']>;
export const POSITION_MODE: ReadonlyArray<PositionEnums['positionMode']>;

export type Columns<K extends string> = { [column in K]: Float64Array };

export type MarketTable = { count: number; flags: Uint32Array } & Columns<MarketColumn> & {
  id(i: number): string;
  symbol(i: number): string;
  base(i: number): string;
  quote(i: number): string;
  prettySymbol?(i: number): string | undefined;
};
export interface MessageHandlerStatsTable {
  count: number;
  /** False updates only the named topics; true replaces the complete snapshot. */
  replace: boolean;
  /** 0 public, 1 business, 2 futures, 3 private. */
  group(i: number): number;
  topic(i: number): string;
  subscribed(i: number): boolean;
  active(i: number): boolean;
  /** NaN until the subscription first delivers data. */
  ageMs(i: number): number;
}
export interface InstrumentClassificationTable {
  count: number;
  market: Uint32Array;
  symbolType(i: number): string | undefined;
  marketRegion(i: number): string | undefined;
  underlyingTicker(i: number): string | undefined;
}
export interface UnderlyingTokenTable {
  count: number;
  market: Uint32Array;
  name(i: number): string;
  fullName(i: number): string | undefined;
}
export interface DerivativeProductTable {
  count: number;
  market: Uint32Array;
  kind: Uint32Array;
  expiry: Float64Array;
  strike: Float64Array;
  /** NaN until published; absent when the producer predates the option chain columns. */
  settlementPrice: Float64Array | undefined;
  underlying(i: number): string;
  settleAsset(i: number): string | undefined;
  premiumAsset(i: number): string | undefined;
  style(i: number): string | undefined;
  settlement(i: number): string | undefined;
  chain(i: number): string | undefined;
  index(i: number): string | undefined;
}
export interface PositionGreekTable {
  count: number;
  delta: Float64Array;
  gamma: Float64Array;
  vega: Float64Array;
  theta: Float64Array;
  /** NaN is unpublished, in every greek column. */
  rho: Float64Array;
  positionId(i: number): string;
  units(i: number): string;
  convention(i: number): 'bsQuote' | 'paPremium' | 'unmeasured';
}
export interface PredictionMarketTable {
  count: number;
  market: Uint32Array;
  flags: Uint32Array;
  tickSize: Float64Array;
  conditionId(i: number): string;
  outcome(i: number): string;
  question(i: number): string;
  description(i: number): string;
  endDate(i: number): string;
  slug(i: number): string;
}
export interface PredictionHoldingTable {
  count: number;
  market: Uint32Array;
  flags: Uint32Array;
}
export interface TickerIdentity { id: string; symbol: string }
export type TickerTable = {
  count: number;
  market: Uint32Array;
  identity?(i: number): TickerIdentity;
  midPrice?: Float64Array;
} & Columns<Exclude<TickerField, 'midPrice'>>;
export interface BookRows {
  market: number;
  /** `[price, amount, total]` per level, best first. */
  bids: Float64Array;
  asks: Float64Array;
}
export interface BookDeltaRows {
  market: number;
  /** Changed `[price, amount]` pairs; zero amount deletes a price. */
  bids: Float64Array;
  asks: Float64Array;
}
export interface CandleRows {
  count: number;
  market: Uint32Array;
  interval(i: number): string;
  /** `[time, open, high, low, close, volume]` per candle. */
  rows: Float64Array;
}
export type OrderTable = { count: number; market: Uint32Array; enums: Uint32Array } & Columns<OrderColumn> & {
  /** Optional trailing column; absent in legacy frames, NaN for rows without native units. */
  remainingNative?: Float64Array;
  filledInPlacementUnits?: Float64Array;
  remainingNotional?: Float64Array;
  conditionalOrderPrice?: Float64Array;
  stopScope?(i: number): 'position' | 'standalone' | undefined;
  /** The venue's own row says the order has no stop-loss, as opposed to not saying (TEAL-963). */
  stopLossAbsent?(i: number): boolean;
  /** The hedge leg the venue's own row names; undefined on a one-way or unknown row (TEAL-487). */
  positionSide?(i: number): 'long' | 'short' | undefined;
  tpTriggerType?(i: number): OrderEnums['triggerType'];
  slTriggerType?(i: number): OrderEnums['triggerType'];
  symbol?(i: number): string | undefined;
  id(i: number): string;
  clientOrderId(i: number): string | undefined;
  parentId(i: number): string | undefined;
};
export type PositionTable = {
  count: number;
  market: Uint32Array;
  enums: Uint32Array;
  id(i: number): string;
  symbol(i: number): string;
  liquidationPrice: Array<number | null>;
  realizedPnl: Array<number | undefined>;
  marginSize: Array<number | undefined>;
  lastUpdate: Array<number | undefined>;
  contractsNative: Array<number | undefined>;
  unrealizedPnlNative: Array<number | undefined>;
} & Columns<'entryPrice' | 'notional' | 'leverage' | 'unrealizedPnl' | 'contracts'>;
export type CurrencyBalance = { -readonly [K in 'used' | 'free' | 'total' | 'upnl']: Balance[K] };
export interface Status {
  loaded: number;
  hedged: boolean;
  latency: number | null;
}
export interface SettingTable {
  count: number;
  market: Uint32Array;
  leverage: Float64Array;
  buyLeverage?: Float64Array;
  sellLeverage?: Float64Array;
  symbol?(i: number): string | undefined;
  marginType(i: number): 'isolated' | 'cross' | undefined;
}
export interface FillRows {
  count: number;
  market: Uint32Array;
  side: Uint32Array;
  /** `[price, amount]` per execution. */
  rows: Float64Array;
  symbol?(i: number): string | undefined;
  /** Native execution identity; absent in legacy frames or when unreported. */
  fillId?(i: number): string | undefined;
  /** Optional financial tails; NaN means unreported, including legacy rows. */
  realizedPnl?: Float64Array;
  fee?: Float64Array;
  orderId(i: number): string;
}

export type ManagedOrderOwnership = Pick<NonNullable<StoreData['orders'][number]['extra']>,
  'isFromChaser' | 'chaserId' | 'chaserAttempts' | 'chaserMaxAttempts'> & {
  isFromTwap?: boolean;
  twapId?: string;
};
/** The source's orders read covers, on the source's clock (ms). */
export interface OrdersRead {
  /** Send time of the last complete account-wide read; it speaks for every symbol. */
  account: number | undefined;
  /** Symbols read more recently than the account, and their send times. */
  symbols: ReadonlyMap<string, number>;
}
export class Frame {
  constructor(buffer: ArrayBuffer);
  readonly buffer: ArrayBuffer;
  /** Engine time of the flush, ms. */
  readonly time: number;
  /** NONE is absent; other references require a valid STRINGS entry. */
  string(index: number): string | undefined;
  first(kind: number): { kind: number; revision: number; offset: number; length: number } | undefined;
  of(kind: number): IterableIterator<{ kind: number; revision: number; offset: number; length: number }>;
  accountRead(): boolean;
  /** VENUE_STATE in the venue's own encoding, copied out of the frame. */
  venueState(): Uint8Array | undefined;
  /** ORDERS_READ revision 1; undefined when absent, malformed or another revision. */
  ordersRead(): OrdersRead | undefined;
  ordersReadToken(): { token: string; account: boolean; symbols: ReadonlySet<string> } | undefined;
  ordersReadTokens(): { token: string; account: boolean; symbols: ReadonlySet<string> }[];
  markets(): MarketTable | undefined;
  predictionMarkets(): PredictionMarketTable | undefined;
  instrumentClassifications(): InstrumentClassificationTable | undefined;
  underlyingTokens(): UnderlyingTokenTable | undefined;
  derivativeProducts(): DerivativeProductTable | undefined;
  positionGreeks(): PositionGreekTable | undefined;
  predictionHoldings(): PredictionHoldingTable | undefined;
  /** Owned copies survive source transfer; identities remain lazily decoded. */
  tickers(owned?: boolean): TickerTable | undefined;
  tickerDeltas(): Float64Array | undefined;
  optionTickers(): Array<[number, {
    markIv: number | null;
    bidIv: number | null;
    askIv: number | null;
    bidSize: number | null;
    askSize: number | null;
    underlyingPrice: number | null;
    forwardPrice: number | null;
    minPrice: number | null;
    maxPrice: number | null;
    greeks: {
      delta: number | null;
      gamma: number | null;
      theta: number | null;
      vega: number | null;
      rho: number | null;
      convention: 'unmeasured' | 'bsQuote' | 'paPremium';
      units: string;
    } | null;
  }]> | undefined;
  messageHandlerStats(): MessageHandlerStatsTable | undefined;
  publicMessageHandlerStats(): MessageHandlerStatsTable | undefined;
  /** Watched rows the venue delivered since the last frame, changed or not: [row, TICKER_RECEIPT flags]. */
  tickerReceipts(): Uint32Array | undefined;
  tickerObservations(): Float64Array | undefined;
  books(): Generator<BookRows>;
  bookDeltas(): Generator<BookDeltaRows>;
  candles(): CandleRows | undefined;
  orders(): OrderTable | undefined;
  positions(): PositionTable | undefined;
  balance(): Balance | undefined;
  /**
   * Complete replacement of the named section; undefined means absent/unchanged.
   * A revision-2 patch applies to what `state` holds; without it only a whole
   * revision-2 section reads.
   */
  socketHealth(state?: NativeSectionState): StoreData['socketHealth'] | undefined;
  activeChasers(state?: NativeSectionState): StoreData['activeChasers'] | undefined;
  activeTWAPs(state?: NativeSectionState): StoreData['activeTWAPs'] | undefined;
  /** Absent until the account has had a grid. */
  activeGrids(state?: NativeSectionState): StoreData['activeGrids'] | undefined;
  ordersRisk(state?: NativeSectionState): StoreData['ordersRisk'] | undefined;
  displayedPositions(state?: NativeSectionState): StoreData['displayedPositions'] | undefined;
  displayedMargin(state?: NativeSectionState): StoreData['displayedMargin'] | undefined;
  /** null explicitly clears info; undefined means the section is absent. */
  balanceInfo(state?: NativeSectionState): Balance['info'] | undefined;
  managedOrders(state?: NativeSectionState): Readonly<Record<string, ManagedOrderOwnership>> | undefined;
  requestStats(): StoreData['requestStats'] | undefined;
  status(): Status | undefined;
  /** The only symbols a STATUS with ORDERS_STALE is stale for; undefined means the whole account. */
  ordersStaleSymbols(): string[] | undefined;
  /** The venue's names for the only symbols a STATUS without POSITIONS_COMPLETE misses; undefined proves nothing. */
  positionsCompleteExcept(): string[] | undefined;
  capabilities(): EngineCapabilities | undefined;
  /** The fields `capabilities()` read as not available because their number is newer than this reader. */
  unknownCapabilities(): Array<{ field: string; value: number }>;
  settings(): SettingTable | undefined;
  fills(): FillRows | undefined;
}

/** POSITION_GREEKS convention codes; NaN greek columns are unpublished. */
export const GREEK_CONVENTIONS: readonly ['unmeasured', 'bsQuote', 'paPremium'];
/** The revision native-store sections take as keyed patches (TEAL-406). */
export const NATIVE_DELTA_REVISION: 2;
/**
 * One stream's native-store sections for revision-2 patches. Read every frame
 * of the stream through it, in order, and `reset()` it on each snapshot. A patch
 * it cannot apply throws: ask for a snapshot.
 */
export class NativeSectionState {
  reset(): void;
  read(frame: Frame, kind: number): unknown;
}

/** Owned ticker columns and identities remain valid after transferring source frames. */
export class TickerState {
  count: number;
  market: Uint32Array;
  columns: Partial<Columns<TickerField>>;
  identity?: (i: number) => TickerIdentity;
  apply(frame: Frame): void;
}

/**
 * Decoded ORDERS rows kept across one stream's frames (TEAL-388): a row byte-identical
 * to one of the last table keeps that row, and one whose text is identical reuses its
 * strings. Every row equals what decoding the frame afresh gives.
 */
export class OrderRows<Row> {
  clear(): void;
  /**
   * Undefined without an ORDERS section. `decode` builds row `i`, taking its strings from
   * `text`, an earlier row with byte-identical text, when given. Returns the previous
   * array when every row is unchanged and in place and the caller left it as it was.
   * Revision-0 rows name their market by index, so they are reused only against the
   * same `context` (the market catalogue).
   */
  read(
    frame: Frame,
    decode: (table: OrderTable, i: number, text: Row | undefined) => Row,
    context?: unknown,
  ): Row[] | undefined;
}

/** The fields of a record received as JSON whose value this reader does not know and need not refuse. */
export function unknownCapabilityFields(record: Partial<EngineCapabilities>): string[];
