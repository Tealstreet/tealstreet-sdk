/** Shared native capability types; keep host declarations independent of SDK store/browser sources. */
export type QuantityUnits = 'base' | 'nativePlacement' | 'inverseNative' | 'contractCount' | 'inverseContractSized';

/** What a venue accepts on an option market (`safe_cex_engine::OptionCapabilities`). */
export interface OptionCapabilities {
  /** `fetchOptionChains` and `fetchOptionChain` answer. */
  chain: boolean;
  /** `derived`: the venue reports position greeks only, for hosts to sum. A newer engine's value reads `none`. */
  accountGreeks: 'none' | 'venue' | 'derived';
  /** Limit orders priced by `impliedVolatility`. */
  ivOrders: boolean;
  marketOrders: boolean;
  /** Trigger orders and attached stop-loss / take-profit legs. */
  triggerOrders: boolean;
  /** Reduce-only on a GTC or post-only limit; otherwise only on market, IOC and FOK. */
  restingReduceOnly: boolean;
  /** Amends change the order in place rather than cancelling and placing. */
  nativeAmend: boolean;
  /** The time-in-force values a limit option order may carry. */
  timeInForce: Array<'GoodTillCancel' | 'ImmediateOrCancel' | 'FillOrKill' | 'PostOnly'>;
  /** A newer engine's value reads `none` from a frame and arrives as it is in JSON, so test for `taker`. */
  rfq: 'none' | 'taker';
}

/** What a venue answers beyond the common commands (`safe_cex_engine::Capabilities`). */
export interface EngineCapabilities {
  account: 'unsupported' | 'query' | 'afterLoad';
  clientOrderLookup: boolean;
  fillHistory: boolean;
  orderHistory: boolean;
  incomeHistory: boolean;
  fillsByOrderId: boolean;
  cancelAll: 'eachOpenSymbol' | 'eachPlacedSymbol' | 'native';
  leverageQuery: 'settings' | 'onRead' | 'onMetadata' | 'onReadAndMetadata';
  maxLeverage: 'market' | 'query' | 'rails' | 'unsupported';
  accountLeverage: boolean;
  accountMarginType: boolean;
  cancelWithSymbols: boolean;
  amendWithSymbol: boolean;
  orderBookQuery: boolean;
  /** True exactly when `optionCapabilities` is a record; kept for clients that validate it. */
  options: boolean;
  /** Null without options; absent from engines that predate the record. */
  optionCapabilities?: OptionCapabilities | null;
  quantityUnits: QuantityUnits;
  accountTier: boolean;
  closedPositions: boolean;
  balanceInfo: boolean;
  marketRefresh: boolean;
  positionHistory:
    'unsupported' | 'fillsAccount' | 'fillsSymbol' | 'bybit' | 'okx' | 'blofin' | 'wooOrders' | 'bitunix' | 'bybitLifecycles';
  closedPositionFormat: 'unsupported' | 'bybit' | 'okx' | 'blofin' | 'bitunix';
  /** `unknown`: the engine is newer than this reader, so its fills window cannot be built. Never sent by an engine. */
  fillHistoryTime: 'asProvided' | 'secondsOrMilliseconds' | 'nonnegativeSecondsOrMilliseconds' | 'unknown';
  stpControls: boolean;
  bybitExecutionControls: boolean;
  rejectClientSlippage: boolean;
  finiteCommandNumbers: boolean;
  finiteHistoryBounds: boolean;
  rejectOrderHistoryFilters: boolean;
  publicCatalogueValidation: boolean;
  isolatedBookSubscriptions: boolean;
  inverseClosedPositions: boolean;
  scheduleCancel: boolean;
  orderHistoryNeedsSymbol: boolean;
  freshPositions: boolean;
  /** The `cancelAccountOrders` op, which only a nuke sends. */
  nukeAccountCancel: boolean;
  /** A symbol cancel can miss an order the store has not seen yet. */
  symbolCancelMissesUnseen: boolean;
  /** The source writes read covers; a frame-fed page lifts fences on them (Rust ingest only). */
  orderReadCovers: boolean;
  /**
   * The venue itself refuses or clips a reduce-only order that would open or increase a
   * position (TEAL-486). False for any venue not verified, and absent from older engines.
   * It describes derivative markets: for a spot symbol on `hyperliquid`, whose perp engine
   * also lists spot markets, rely on each order's own recorded `reduceOnly` (false there).
   */
  enforcesReduceOnly: boolean;
  /** Conservative default for reduce-only MARKET support; individual Market records take precedence. */
  reduceOnlyMarket: boolean;
  /**
   * The engine refuses, unsent, a limit order that may rest with a stop-loss or take-profit attached:
   * the venue cannot tie one to the entry (TEAL-1181). Market, IOC and FOK entries still carry legs.
   */
  refusesRestingEntryLegs: boolean;
  /**
   * An entry's attached stop works only once the entry has filled whole, and goes with a part-filled
   * entry that is cancelled (TEAL-1267). A cancel therefore first gives the filled part its own stop.
   */
  attachedStopStartsWhenWhole: boolean;
  /**
   * One `conditional` sell with a `stopLoss` and a `takeProfit`, and no `price` or `triggerPrice`, is
   * placed as one linked pair: the venue cancels one side when the other triggers (TEAL-1285).
   * Elsewhere the engine refuses it unsent, never as two orders.
   */
  linkedSellExits: boolean;
  /**
   * That pair may name a resting stop-loss or take-profit in `replacesOrderId`: the resting order
   * becomes one side of the pair (TEAL-1285). A venue that must cancel it first puts it back if the
   * pair is refused, and sends nothing more once an answer is unknown.
   */
  linksRestingExits: boolean;
  /**
   * A plain market, limit, stop-loss or take-profit order marked reduce-only can only close here, in
   * every position mode this venue offers (TEAL-1409). Narrower than `enforcesReduceOnly`: a trailing
   * stop, or a stop attached to an entry, is not covered.
   */
  closingOrdersOnlyClose: boolean;
  /** The same of a plain stop-loss or take-profit alone (TEAL-1409): market and limit closes are not covered. */
  closingStopsOnlyClose: boolean;
  /**
   * The same of a plain stop-loss or take-profit that names its size (TEAL-1409): one of amount 0, which
   * covers the whole position, is not covered.
   */
  closingSizedStopsOnlyClose: boolean;
  /**
   * The `ensureReferrer` op (Hyperliquid perps): sets Tealstreet's referral code on an account
   * with none. Only the engine that reads and signs for the account asks, again while it answers `pending`.
   */
  referrer: boolean;
}
