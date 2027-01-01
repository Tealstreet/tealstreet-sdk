/**
 * CoreApi — the portable, runtime-agnostic surface every script sees.
 * See docs/custom-scripts/SPEC.md §2.1.
 *
 * Phase 1 ships the FULL type contract (read-side getters + exchange-actions
 * + io + storage + utils + constants + meta). Only the read-side has
 * runtime impls in Phase 1; actions/io/storage are types-only until later
 * phases (see SPEC §11).
 *
 * Async-first, POJO-only — every method returns Promise<T> even when the
 * v1 impl is synchronous-under-the-hood, and every input/output must
 * survive structuredClone() per SPEC §3.
 */
import type {
  Balance,
  Candle,
  ExchangeName,
  Market,
  MarginType,
  Order,
  OrderBook,
  OrderSide,
  OrderStatus,
  OrderStopTriggerType,
  OrderTimeInForce,
  OrderType,
  Position,
  PositionMode,
  PositionSide,
  Ticker,
  Timeframe,
} from '@tealstreet/safe-cex/src/types';

import type { Capabilities, TargetName } from './capabilities.types';

// ───────────────────────────────────────────────────────────────────────────
// Re-exports
// ───────────────────────────────────────────────────────────────────────────

export type {
  Balance,
  Candle,
  ExchangeName,
  Market,
  Order,
  OrderBook,
  Position,
  Ticker,
  Timeframe,
  UpdateOrderOpts,
} from '@tealstreet/safe-cex/src/types';

export {
  MarginType,
  OrderSide,
  OrderStatus,
  OrderStopTriggerType,
  OrderTimeInForce,
  OrderType,
  PositionMode,
  PositionSide,
} from '@tealstreet/safe-cex/src/types';

// ───────────────────────────────────────────────────────────────────────────
// NEW POJOs defined in core (all structured-clone-safe)
// ───────────────────────────────────────────────────────────────────────────

/**
 * Minimal account descriptor surfaced to scripts. Never includes API keys
 * or other secret material — the script-api-core boundary intentionally
 * hides credential-shaped fields.
 */
export interface AccountInfo {
  readonly name: string;
  readonly exchange: ExchangeName;
  readonly isStreaming: boolean;
}

/**
 * Cross-account aggregated balance summary. All values are denominated in
 * the host's configured display currency (USD by default).
 */
export interface CombinedBalance {
  readonly totalEquity: number;
  readonly totalAvailable: number;
  readonly totalUsed: number;
  readonly totalUpnl: number;
  readonly longExposure: number;
  readonly shortExposure: number;
  readonly currency: string;
}

/**
 * Historical (closed) position record. Flattened from the web's
 * positionsHistory selectors. Pure data — no methods.
 */
export interface HistoricalPosition {
  readonly account: string;
  readonly symbol: string;
  readonly side: 'long' | 'short';
  readonly contracts: number;
  readonly entryPrice: number;
  readonly unrealizedPnl: number;
  readonly fees: number;
  /** Epoch ms when the historical record was last updated. */
  readonly timestamp: number;
}

/** SPEC §7.4 — print severity. */
export type PrintKind = 'print' | 'success' | 'info' | 'warn' | 'error';

/** SPEC §2.7 — formatPnl options (text-only). */
export interface FormatPnlOpts {
  readonly currency?: string;
  readonly precision?: number;
  readonly signed?: boolean;
  readonly abbreviated?: boolean;
}

/** SPEC §2.7 — runCommand return shape. */
export interface RunCommandResult {
  readonly ok: boolean;
  readonly capturedIds: readonly string[];
  readonly output: ReadonlyArray<{ readonly text: string; readonly kind: PrintKind }>;
  readonly error?: string;
}

/**
 * Output shape for the future `utils.calculateOrdersRisk` helper — risk
 * amount + breakeven distance. The method itself is omitted from the
 * v1.0.0 `CoreUtils` surface (see `src/utils/index.ts`); this type
 * stays exported so the impl can land without a types-only breaking
 * change.
 */
export interface RiskResult {
  /** Quote-currency risk if the worst-case stop fills. */
  readonly riskAmount: number;
  /** Risk as a fraction of position notional. */
  readonly riskPercent: number;
  /**
   * Computed breakeven price for the order set vs. the open position.
   * DECLARED, NOT IMPLEMENTED — nothing computes this today, and
   * `calculateOrdersRisk` is deliberately absent from `CORE_UTILS`. The
   * single-position answer is `order/breakevenPrice.ts`; whoever implements
   * this should build on it rather than state the arithmetic a sixth time.
   */
  readonly breakeven: number;
  /** Absolute price distance from current to breakeven. */
  readonly distance: number;
}

/** Output of utils.calculateReturns — ROE / ROI on the open position. */
export interface ReturnsResult {
  readonly roe: number;
  readonly roi: number;
}

// ───────────────────────────────────────────────────────────────────────────
// Action surface — types only in Phase 1, impls land Phase 2
// ───────────────────────────────────────────────────────────────────────────

export interface PlaceOrderOptions {
  readonly symbol: string;
  readonly side: OrderSide;
  readonly type: OrderType;
  readonly amount: number;
  readonly price?: number;
  readonly reduceOnly?: boolean;
  readonly timeInForce?: OrderTimeInForce;
  readonly stopLoss?: number;
  readonly takeProfit?: number;
  readonly slTriggerType?: OrderStopTriggerType;
  readonly tpTriggerType?: OrderStopTriggerType;
  /**
   * Trigger for a stop-like order (`StopLoss` / `TakeProfit` /
   * `TrailingStopLoss`) placed as an order in its own right, rather than as
   * the `stopLoss` / `takeProfit` leg attached to an entry.
   *
   * Absent until 1.3.0, and its absence was not a design decision — safe-cex's
   * `PlaceOrderOpts` has carried both fields all along, so a caller that
   * needed a standalone stop had to bypass this surface entirely. The CLI's
   * `stop` command did exactly that, which is why it also applied no rounding.
   * `triggerPrice` is rounded to the venue tick like `price`.
   */
  readonly triggerPrice?: number;
  readonly triggerType?: OrderStopTriggerType;
  /**
   * Bybit V5 book-priced limit order. Valid only for plain Bybit linear or
   * inverse limit orders without an explicit price, trigger, or attached TP/SL.
   */
  readonly bybitBbo?: {
    readonly sideType: 'Queue' | 'Counterparty';
    readonly level: 1 | 2 | 3 | 4 | 5;
  };
  /** Bybit V5 market-order slippage tolerance, expressed as an integer number of ticks (1..10000). */
  readonly bybitSlippageToleranceTicks?: number;
  readonly account?: string;
}

export interface CancelOrdersResult {
  readonly canceled: number;
  /** How many matching stops and take profits stayed because their entry is still waiting. Absent when none did. */
  readonly keptAttached?: number;
}

/**
 * With `side` or `reduceOnly`, the stop and take profit attached to an entry that is still waiting stay, unless that entry
 * is cancelled by the same call: a waiting short's stop is a buy order of its own.
 */
export interface CancelFilter {
  readonly symbol?: string;
  readonly side?: OrderSide;
  readonly reduceOnly?: boolean;
  /**
   * Cancel exactly these order ids and nothing else. When present the other
   * fields are ignored, because a caller that already enumerated the orders
   * has answered the question the filter exists to ask.
   *
   * Without it a caller that means "these 25 of the 40 resting" can only
   * describe them by symbol and side, and cancels all 40 — which is how a
   * preview stops matching what executes. Ids come from `getOrders`.
   */
  readonly ids?: readonly string[];
}

/**
 * An amend. `order` is accepted for callers that already hold the row, and
 * IGNORED — every adapter re-resolves the live order by id before amending,
 * because the caller's copy is a snapshot and the venue's is not. It is
 * optional so a caller holding only an id need not fabricate an `Order` whose
 * every field is discarded.
 *
 * `amount` is the order's new TOTAL in native units, filled part included. An
 * order's `remaining` is base, so doubling it on a contract venue misstates the
 * size by the contract size: convert with `convertBaseToNative` and add the fill.
 */
export interface UpdateOrderPatch {
  readonly order?: Order;
  readonly update: { readonly amount: number } | { readonly price: number };
}

export interface PositionCloseSkipped {
  readonly id: string;
  readonly symbol: string;
  readonly side: PositionSide;
  readonly reason: 'locked' | 'locked-group';
}

/**
 * Enforced risk mode sized an opening order down to fit the max loss rather than refusing it (Sam,
 * 2026-12-11; every entry point). Present only when that happened: without it the order went out at the
 * size asked for. Sizes are NATIVE, like `PlaceOrderOptions.amount`.
 */
export interface OpeningOrderSizing {
  readonly symbol: string;
  readonly requestedSize: number;
  /** Rounded down to the lot step, so never above what fits. */
  readonly sentSize: number;
  /** Absent only when nothing of the new size could be priced. */
  readonly maxLoss?: number;
  /** The currency `maxLoss` is in (the account's risk currency for this market). */
  readonly currency: string;
  /** "Sized down from 1 to 0.089 to fit the max loss of 100 USDT." */
  readonly reason: string;
}

/**
 * Resting orders, or earlier orders of the same `placeOrders` call, cut a reduce-only order, so it went out smaller
 * than asked. Sizes are NATIVE.
 */
export interface ReducedOrderCut {
  readonly symbol: string;
  readonly requestedSize: number;
  /** 0 when the earlier orders left nothing for it: it was not sent and has no ID. */
  readonly sentSize: number;
  /** "Reduced from 1 to 0.5: 0.5 of your BTCUSDT position is reserved by 1 open close order" */
  readonly reason: string;
}

export interface UpdateOrderResult {
  /** The order's new total as sent, fills included, in the unit the edit's `amount` is in. An edit rounds a size to the
   *  market's step, so it can differ from the one asked for. Absent when the edit changed no size. */
  readonly sentSize?: number;
}

export interface PlaceOrderResult {
  readonly orderIds: readonly string[];
  readonly sizing?: OpeningOrderSizing;
  /** Present only when a reduce-only order was sent smaller than asked. */
  readonly cut?: ReducedOrderCut;
  /** Present under an acknowledged host policy; a flip reports its close and opening separately. */
  readonly parts?: readonly OrderPartResult[];
}

/** A dispatched or withheld native part; a venue failure is never inferred to be notSent. */
export interface OrderPartResult {
  readonly kind: 'closing' | 'opening';
  /** Native size of the attempted or withheld part. */
  readonly amount: number;
  readonly outcome: 'accepted' | 'notSent' | 'rejected' | 'unknown';
  readonly orderIds: readonly string[];
  readonly error?: string;
  readonly sizing?: OpeningOrderSizing;
}

export interface BatchOrderResult {
  /** Index in the original program batch, including orders with no accepted parts. */
  readonly index: number;
  readonly parts: readonly OrderPartResult[];
}

export interface PlaceOrdersResult {
  readonly orderIds: readonly string[];
  /** One per sized-down group: a same-symbol, same-side ladder is sized as one. */
  readonly sizing?: readonly OpeningOrderSizing[];
  /** One per reduce-only order sent smaller than asked, or not sent because the orders before it took the size. */
  readonly cuts?: readonly ReducedOrderCut[];
  /** Present under an acknowledged host policy. Includes every input in its original order. */
  readonly results?: readonly BatchOrderResult[];
}

export interface ClosePositionResult {
  readonly orderIds: readonly string[];
  readonly skipped?: readonly PositionCloseSkipped[];
}

export interface ClosePositionOpts {
  /** Matches this id in addition to symbol and optional side; never falls back. */
  readonly id?: string;
  readonly symbol: string;
  readonly side?: PositionSide;
  /** Explicit native contracts; mutually exclusive with percent. */
  readonly amount?: number;
  /** Core API 1.4.0+: (0, 100]; partial closes floor to the native step; 100 preserves the full size. */
  readonly percent?: number;
  readonly account?: string;
}

// ───────────────────────────────────────────────────────────────────────────
// Frozen string-literal enums on api.constants.*
// ───────────────────────────────────────────────────────────────────────────

/**
 * The full ExchangeName union as a frozen literal-map. ExchangeName itself
 * is a TS union (not an enum), so api.constants.ExchangeName ships a
 * plain frozen object whose keys mirror the union members.
 * Kept in step with @tealstreet/safe-cex/src/types ExchangeName.
 */
export type ExchangeNameMap = Readonly<Record<ExchangeName, ExchangeName>>;

/** The bundle exposed as api.constants.* — frozen at construction. */
export interface CoreConstants {
  readonly ExchangeName: ExchangeNameMap;
  readonly OrderSide: typeof OrderSide;
  readonly OrderType: typeof OrderType;
  readonly OrderStatus: typeof OrderStatus;
  readonly OrderTimeInForce: typeof OrderTimeInForce;
  readonly OrderStopTriggerType: typeof OrderStopTriggerType;
  readonly PositionSide: typeof PositionSide;
  readonly PositionMode: typeof PositionMode;
  readonly MarginType: typeof MarginType;
}

// ───────────────────────────────────────────────────────────────────────────
// utils.* — pure helpers exposed under api.utils
// ───────────────────────────────────────────────────────────────────────────

export interface CoreUtils {
  sleep(ms: number): Promise<void>;
  uuid(): string;
  adjust(value: number, step: number): number;

  formatPnl(value: number, opts?: FormatPnlOpts): string;
  // `calculateOrdersRisk` is omitted from the v1.0.0 surface — see
  // `src/utils/index.ts` for why. Re-add once shape discrepancy is resolved.
  calculateReturns(
    position: Pick<Position, 'contracts' | 'leverage' | 'unrealizedPnl' | 'entryPrice'>,
    overrideUPNL?: number,
  ): ReturnsResult;
  getMarginCurrency(market: Market): string;
  convertSymbol(symbol: string, from: ExchangeName, to: ExchangeName): string;

  getTickerPredictedBestBid(ticker: Ticker): number;
  getTickerPredictedBestAsk(ticker: Ticker): number;
  getBBOMid(ticker: Ticker): number;
  getNearTouchPrice(side: OrderSide, ticker: Ticker): number;
  getFarTouchPrice(side: OrderSide, ticker: Ticker): number;

  getCandleStartTime(timeframe: Timeframe, epoch: number): number;
  getCandleEndTime(timeframe: Timeframe, epoch: number): number;
  getNumCandlesInRange(timeframe: Timeframe, from: number, to: number): number;
  normalizeEpochToSeconds(epoch: number): number;
}

// ───────────────────────────────────────────────────────────────────────────
// meta — script identity & runtime context per SPEC §2.7
// ───────────────────────────────────────────────────────────────────────────

export type InvokedFrom = 'cli' | 'hotkey' | 'webhook' | 'inline';

export interface CoreMeta {
  /** Stable per-script UUID — used for storage namespacing. Never changes on rename. */
  readonly scriptId: string;
  /** User-set; may change. */
  readonly scriptName: string;
  readonly invokedFrom: InvokedFrom;
  readonly targets: readonly TargetName[];
  /** Full frozen capability struct — see SPEC §2.7. */
  readonly capabilities: Readonly<Capabilities>;
  /** Populated when invoked via `loop <variant>: myScript`. See SPEC §7.5. */
  readonly loopSymbol?: string;
}

// ───────────────────────────────────────────────────────────────────────────
// io / storage / exchange — types only in Phase 1
// ───────────────────────────────────────────────────────────────────────────

export interface CoreIo {
  /** Emit a line to the host's output sink (REPL on standalone, console panel on web). */
  print(text: string, kind?: PrintKind): void;
  /**
   * Capture-syntax writeback (see SPEC §7.4). The arg shapes:
   *   string                          → captured as-is
   *   string[]                        → comma-joined
   *   number / boolean                → stringified
   *   object / nested arr / anything  → JSON-stringified, sibling .json set
   */
  return(value: unknown): void;
}

export interface CoreStorage {
  get<T>(key: string): Promise<T | undefined>;
  set<T>(key: string, value: T): Promise<void>;
  delete(key: string): Promise<void>;
  list(): Promise<readonly string[]>;
}

export interface CoreExchange {
  placeOrder(opts: PlaceOrderOptions): Promise<PlaceOrderResult>;
  placeOrders(opts: readonly PlaceOrderOptions[]): Promise<PlaceOrdersResult>;
  /** On AsterDEX, Binance, BingX, Bitget, Bitunix, BloFin, Bybit, Hyperliquid, Kraken futures, OKX, Paradex and
   *  Phemex, an order the exchange says is already gone resolves only once it is proven cancelled: one that filled
   *  just before the cancel rejects (`causeCode: 'ORDER_GONE'`), and one whose end the venue cannot confirm
   *  rejects with an unknown outcome (TEAL-1262). Other venues may still resolve for an order that had filled.
   *  Part of a cancelled order may have filled first, so read its fills before placing it again. */
  cancelOrder(orderId: string, opts?: { account?: string; symbol?: string }): Promise<void>;
  /** As `cancelOrder`: any order that filled first, or whose end is unconfirmed, rejects the whole call. */
  cancelOrders(filter: CancelFilter, opts?: { account?: string }): Promise<CancelOrdersResult>;
  /** A new size on an order that opens rounds down to the market's step, on one that only closes to the nearest;
   *  `sentSize` is what went out. */
  updateOrder(orderId: string, patch: UpdateOrderPatch, opts?: { account?: string }): Promise<UpdateOrderResult>;
  /** Move the stop loss attached to a resting entry (TEAL-541). It is an `updateOrder` of the attached stop's own
   *  row, so the host's amend checks apply; refused when the entry carries no attached stop (adding one is not
   *  supported). */
  amendEntryStop(entryOrderId: string, stopPrice: number, opts?: { account?: string }): Promise<void>;
  closePosition(opts: ClosePositionOpts): Promise<ClosePositionResult>;
  /** `side` targets one leg of a hedge-mode position; omitted means the
   *  venue's default, which on one-way accounts is the only leg there is. */
  setLeverage(symbol: string, leverage: number, opts?: { account?: string; side?: PositionSide }): Promise<void>;
  setPositionMode(mode: PositionMode, opts?: { account?: string }): Promise<void>;
  setMarginType(symbol: string, marginType: MarginType, opts?: { account?: string }): Promise<void>;
  /** Escape hatch — runs any allowlisted REPL verb. See SPEC §4.2. */
  runCommand(command: string, opts?: { account?: string; symbol?: string }): Promise<RunCommandResult>;
}

// ───────────────────────────────────────────────────────────────────────────
// CoreApi — the contract every script sees as `api`
// ───────────────────────────────────────────────────────────────────────────

/** Optional account-scoping accepted by most read-side getters. */
export interface AccountOpts {
  readonly account?: string;
}

export interface CandleOpts extends AccountOpts {
  readonly from?: number;
  readonly to?: number;
  readonly limit?: number;
}

export interface OrderbookOpts extends AccountOpts {
  readonly depth?: number;
}

export interface PositionOpts extends AccountOpts {
  readonly symbol?: string;
}

export interface OrderQueryOpts extends AccountOpts {
  readonly symbol?: string;
}

export interface CombinedBalanceOpts {
  /** When omitted, all streaming accounts are aggregated. The demo account is left out beside a real one. */
  readonly accounts?: readonly string[];
}

export interface HistoricalPositionQuery {
  readonly account: string;
  readonly symbol: string;
}

export interface CoreApi {
  // ── Snapshot getters ───────────────────────────────────────────────────
  getActiveAccount(): Promise<string>;
  getActiveAccounts(): Promise<readonly string[]>;
  getActiveSymbol(): Promise<string>;
  getActiveExchange(): Promise<ExchangeName>;
  getAccounts(): Promise<readonly AccountInfo[]>;

  getMarkets(opts?: AccountOpts): Promise<readonly Market[]>;
  getMarket(symbol: string, opts?: AccountOpts): Promise<Market | undefined>;

  getTicker(symbol: string, opts?: AccountOpts): Promise<Ticker | undefined>;
  getTickers(symbols: readonly string[], opts?: AccountOpts): Promise<readonly Ticker[]>;

  getPositions(opts?: PositionOpts): Promise<readonly Position[]>;
  getHistoricalPosition(query: HistoricalPositionQuery): Promise<HistoricalPosition | undefined>;

  getOrders(opts?: OrderQueryOpts): Promise<readonly Order[]>;

  getBalance(opts?: AccountOpts): Promise<Balance | undefined>;
  getCombinedBalance(opts?: CombinedBalanceOpts): Promise<CombinedBalance>;

  getOrderbook(symbol: string, opts?: OrderbookOpts): Promise<OrderBook | undefined>;
  getCandles(symbol: string, timeframe: Timeframe, opts?: CandleOpts): Promise<readonly Candle[]>;

  // ── Action surface (types only in Phase 1; impls Phase 2) ──────────────
  readonly exchange: CoreExchange;

  // ── I/O (types only in Phase 1; impl wired Phase 2) ────────────────────
  readonly io: CoreIo;

  // ── Persistence (types only in Phase 1; impl Phase 3) ──────────────────
  readonly storage: CoreStorage;

  // ── Pure helpers ───────────────────────────────────────────────────────
  readonly utils: CoreUtils;

  // ── Constants ──────────────────────────────────────────────────────────
  readonly constants: CoreConstants;

  // ── Identity & metadata ────────────────────────────────────────────────
  /** CORE_API_VERSION at the time the api object was constructed. */
  readonly version: string;
  readonly meta: CoreMeta;
}
