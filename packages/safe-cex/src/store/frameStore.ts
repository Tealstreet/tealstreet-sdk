import type { Frame, OrdersRead } from '@tealstreet/safe-cex-wasm/wire';
import type { StoreData } from '../generated/StoreData';
import type { MessageHandlerStatsType, OrderFillEvent, Writable } from '../types';
import type { BookSizeMarket } from '../utils/bookSizes';
import type { FrameBook } from './bookFrames';
import type { FrameCandle } from './candleFrames';
import type { SecondPosition } from './secondPosition';

import { dequal } from 'dequal';

import { LOADED_FLAG, MARKET_FLAG, NativeSectionState, SECTION, TICKER_FIELDS } from '@tealstreet/safe-cex-wasm/wire';
import { initialStoreData } from '../generated/StoreData';
import { readBalanceFrame } from './balanceFrames';
import { BookFrames } from './bookFrames';
import { readCandleFrame } from './candleFrames';
import { readFillFrame } from './fillFrames';
import { readMarketFrame } from './marketFrames';
import { readNativeDerivedSections } from './nativeDerivedFrames';
import { OrderFrameReader } from './orderFrames';
import { readPositionFrame } from './positionFrames';
import { readStoreSettings, readStoreStatus } from './storeFrames';
import {
  readTickerDeltaFrame,
  readTickerFrame,
  readTickerObservationFrame,
  readTickerReceiptFrame,
  type TickerReceipt,
} from './tickerFrames';
import { WorkerFrameRecoveryScopes } from './workerFrameRecoveryScopes';

export type { FrameBook } from './bookFrames';
export type { FrameCandle } from './candleFrames';

/** Fresh symbol and ID indexes; a plain loop avoids one entry array per row. */
function indexRows<T extends { symbol: string; id: string }>(
  rows: readonly T[],
): [Record<string, T>, Record<string, T>] {
  const bySymbol: Record<string, T> = {};
  const byId: Record<string, T> = {};
  for (const row of rows) {
    // Object.fromEntries defined `__proto__` as data; plain assignment would set the prototype.
    if (row.symbol === '__proto__' || row.id === '__proto__')
      return [
        Object.fromEntries(rows.map((entry) => [entry.symbol, entry])),
        Object.fromEntries(rows.map((entry) => [entry.id, entry])),
      ];
    bySymbol[row.symbol] = row;
    byId[row.id] = row;
  }
  return [bySymbol, byId];
}

// Recent frame stamps estimate the source clock's offset from this realm's.
const SOURCE_CLOCK_SAMPLES = 20;

class FrameStoreObserverError extends AggregateError {}

export class FrameApplyError extends Error {
  constructor(
    message: string,
    readonly bookRejected = false,
    readonly otherRejected = !bookRejected,
  ) {
    super(message);
  }
}

/** Native SCXF state, with immutable section identities and versioned subscriptions. */
export type FrameSection = keyof StoreData;
export type FrameVersions = Readonly<Partial<Record<FrameSection, number>>>;
export type FrameListener = (data: StoreData, versions: FrameVersions) => void;

const NO_SECOND_POSITIONS: readonly SecondPosition[] = [];
const BLOFIN_SECOND_POSITIONS = 'second-positions:';
/**
 * Where an engine writes its second positions in VENUE_STATE (`export_venue_state` in `sdk-rs/venues/{okx,blofin}`).
 * OKX, version 1: behind the first two bytes. BloFin, version 2: the ID of the last fill, before its two numbers.
 */
const secondPositionsJson = (state: Uint8Array): string | undefined => {
  if (state[0] === 1) return new TextDecoder().decode(state.subarray(2));
  if (state[0] !== 2 || state.length <= 16) return undefined;
  const text = new TextDecoder().decode(state.subarray(0, -16));
  const at = text.lastIndexOf(BLOFIN_SECOND_POSITIONS);
  return at < 0 ? undefined : text.slice(at + BLOFIN_SECOND_POSITIONS.length);
};
/** Undefined where the source can't tell. A BloFin server from before version 2 also writes 1, and no JSON behind it. */
const readSecondPositions = (state: Uint8Array): readonly SecondPosition[] | undefined => {
  const json = secondPositionsJson(state);
  if (!json?.startsWith('[')) return undefined;
  try {
    return JSON.parse(json) as SecondPosition[];
  } catch {
    return undefined;
  }
};

export class FrameStore {
  private state: StoreData = { ...initialStoreData };
  private accountObservations: StoreData['updateIds'] = { ...initialStoreData.updateIds };
  /** Stream receipts are independent of UI mutation versions. */
  get observationIds(): Readonly<StoreData['updateIds']> {
    return this.accountObservations;
  }
  get latency(): StoreData['latency'] {
    return this.state.latency;
  }
  get balance(): StoreData['balance'] {
    return this.state.balance;
  }
  get markets(): StoreData['markets'] {
    return this.state.markets;
  }
  get tickers(): StoreData['tickers'] {
    return this.state.tickers;
  }
  get orders(): StoreData['orders'] {
    return this.state.orders;
  }
  get starkConfig(): StoreData['starkConfig'] {
    return this.state.starkConfig;
  }
  get zkLinkConfig(): StoreData['zkLinkConfig'] {
    return this.state.zkLinkConfig;
  }
  get userData(): StoreData['userData'] {
    return this.state.userData;
  }
  get positions(): StoreData['positions'] {
    return this.state.positions;
  }
  get positionSettings(): StoreData['positionSettings'] {
    return this.state.positionSettings;
  }
  get displayedPositions(): StoreData['displayedPositions'] {
    return this.state.displayedPositions;
  }
  get displayedMargin(): StoreData['displayedMargin'] {
    return this.state.displayedMargin;
  }
  get ordersRisk(): StoreData['ordersRisk'] {
    return this.state.ordersRisk;
  }
  get activeChasers(): StoreData['activeChasers'] {
    return this.state.activeChasers;
  }
  get activeTWAPs(): StoreData['activeTWAPs'] {
    return this.state.activeTWAPs;
  }
  get activeGrids(): StoreData['activeGrids'] {
    return this.state.activeGrids;
  }
  get loaded(): StoreData['loaded'] {
    return this.state.loaded;
  }
  get ordersStaleSymbols(): StoreData['ordersStaleSymbols'] {
    return this.state.ordersStaleSymbols;
  }
  get positionsCompleteExcept(): StoreData['positionsCompleteExcept'] {
    return this.state.positionsCompleteExcept;
  }
  get options(): StoreData['options'] {
    return this.state.options;
  }
  get updateIds(): StoreData['updateIds'] {
    return this.state.updateIds;
  }
  get messageHandlerStats(): StoreData['messageHandlerStats'] {
    return this.state.messageHandlerStats;
  }
  get requestStats(): StoreData['requestStats'] {
    return this.state.requestStats;
  }
  get fetchedLeverage(): StoreData['fetchedLeverage'] {
    return this.state.fetchedLeverage;
  }
  get socketHealth(): StoreData['socketHealth'] {
    return this.state.socketHealth;
  }
  private marketIndexRows = this.state.markets;
  private tickerIndexRows = this.state.tickers;
  private marketSymbolIndex: Record<string, StoreData['markets'][number]> = {};
  private marketIdIndex: Record<string, StoreData['markets'][number]> = {};
  private tickerSymbolIndex: Record<string, StoreData['tickers'][number]> = {};
  private tickerIdIndex: Record<string, StoreData['tickers'][number]> = {};
  get marketsBySymbol() {
    this.indexMarkets();
    return this.marketSymbolIndex;
  }
  get marketsById() {
    this.indexMarkets();
    return this.marketIdIndex;
  }
  get tickersBySymbol() {
    this.indexTickers();
    return this.tickerSymbolIndex;
  }
  get tickersById() {
    this.indexTickers();
    return this.tickerIdIndex;
  }
  private indexMarkets() {
    if (this.marketIndexRows === this.markets) return;
    this.marketIndexRows = this.markets;
    [this.marketSymbolIndex, this.marketIdIndex] = indexRows(this.markets);
  }
  private indexTickers() {
    if (this.tickerIndexRows === this.tickers) return;
    this.tickerIndexRows = this.tickers;
    [this.tickerSymbolIndex, this.tickerIdIndex] = indexRows(this.tickers);
  }
  getMarketsVersion() {
    return this.version('markets');
  }
  getTickersVersion() {
    return this.version('tickers');
  }

  /** One copy per changed row (Hermes pays per allocation); `fresh` records rows this frame owns. */
  private patchTickers(
    rows: StoreData['tickers'],
    deltas: readonly (readonly number[])[],
    fresh: Set<StoreData['tickers'][number]>,
  ): StoreData['tickers'] {
    const result = [...rows];
    for (const delta of deltas) {
      const index = delta[0];
      const mask = delta[1];
      let row: Writable<StoreData['tickers'][number]> = { ...result[index] };
      let offset = 2;
      for (let field = 0; field < TICKER_FIELDS.length; field++) {
        if (!(mask & (1 << field))) continue;
        const key = TICKER_FIELDS[field];
        const value = delta[offset++];
        if (key === 'midPrice' && Number.isNaN(value)) {
          const { midPrice: _, ...rest } = row;
          row = rest;
        } else row[key] = value;
      }
      result[index] = row;
      fresh.add(row);
    }
    return result;
  }

  private marketSymbols: string[] = [];
  private marketIds: string[] = [];
  /** What sizes each market's book, by the same index as `marketSymbols`. */
  private marketSizes: readonly BookSizeMarket[] = [];
  private readonly bookFrames = new BookFrames();
  private bookErrors = new WeakMap<Frame, unknown>();
  private frameBooks = new WeakMap<Frame, FrameBook[]>();
  private readonly frameMarkets = new WeakMap<
    Frame,
    { symbols: string[]; ids: string[]; sizes: readonly BookSizeMarket[] }
  >();
  private readonly invalidMarketFrames = new WeakSet<Frame>();
  private marketsNeedSnapshot = false;
  private appliedSections = 0;
  /** The source venue's own VENUE_STATE bytes; undefined until a frame carries them. */
  private venueState?: Uint8Array;
  private statusLoaded = initialStoreData.loaded;
  private statusStaleSymbols: StoreData['ordersStaleSymbols'];
  private statusPositionsExcept: StoreData['positionsCompleteExcept'];
  private managedOrders: NonNullable<ReturnType<Frame['managedOrders']>> = {};
  /** Decoded order rows kept across frames; unchanged rows keep their identity (TEAL-388). */
  private readonly orderRows = new OrderFrameReader();
  /** What revision-2 native-section patches apply to (TEAL-406); every snapshot resets it. */
  private readonly nativeSections = new NativeSectionState();
  /** The source's ORDERS_READ covers, committed with the ORDERS rows beside them. */
  private ordersRead: OrdersRead | undefined;
  private causalOrdersRead: ReturnType<Frame['ordersReadTokens']> | undefined;
  private ordersProofNeedsSnapshot = false;
  private ordersProofUpdates = 0;

  /** Hold proof until all synchronous consumers have accepted the frame. */
  withOrdersReadProof(update: () => boolean): boolean {
    this.ordersProofUpdates++;
    let accepted = false;
    try {
      accepted = update();
      return accepted;
    } catch (error) {
      accepted = error instanceof FrameStoreObserverError;
      throw error;
    } finally {
      this.ordersProofUpdates--;
      if (!accepted) this.invalidateOrdersReadProof();
    }
  }

  get needsOrdersProofSnapshot(): boolean {
    return this.ordersProofNeedsSnapshot;
  }

  /** Withdraw causal proof when the source stream loses its baseline. */
  invalidateOrdersReadProof(): void {
    this.causalOrdersRead = undefined;
    this.ordersProofNeedsSnapshot = true;
  }

  /** Token covering the accepted orders for this symbol (empty string for the account). */
  ordersReadToken(symbol: string): string | undefined {
    if (this.needsSnapshot || this.ordersProofUpdates > 0) return undefined;
    return this.causalOrdersRead?.find((cover) => cover.account || cover.symbols.has(symbol))?.token;
  }
  /** Whether the requested token proves coverage for this symbol. */
  hasOrdersReadCover(symbol: string, requested: string): boolean {
    if (this.needsSnapshot || this.ordersProofUpdates > 0) return false;
    return (
      this.causalOrdersRead?.some(({ account, symbols, token }) =>
        token === requested && (account || symbols.has(symbol)),
      ) ?? false
    );
  }

  /** (frame stamp - arrival) per frame: transit only delays, so the largest is closest. */
  private readonly sourceClockSamples = new Float64Array(SOURCE_CLOCK_SAMPLES).fill(Number.NaN);
  private sourceClockNext = 0;

  /**
   * When the source last sent an orders read that spoke for `symbol` (`''`: the whole account),
   * on this realm's `Date.now()`, late by at most the fastest recent frame's transit. Undefined
   * until a source advertising `orderReadCovers` has proven one beside the current orders.
   */
  ordersReadCover(symbol: string): number | undefined {
    const covers = this.ordersRead;
    let offset = Number.NEGATIVE_INFINITY;
    for (const sample of this.sourceClockSamples) if (sample > offset) offset = sample;
    if (!covers || offset === Number.NEGATIVE_INFINITY) return undefined;
    const own = symbol ? covers.symbols.get(symbol) : undefined;
    const sent = own === undefined ? covers.account : Math.max(own, covers.account ?? own);
    return sent === undefined ? undefined : sent - offset;
  }

  /** STATUS flags cannot prove that a section survived frame decoding. */
  get hasMarketIdentity(): boolean {
    return !this.marketsNeedSnapshot && (this.appliedSections & LOADED_FLAG.MARKETS) !== 0;
  }

  get hasAccountState(): boolean {
    const required = LOADED_FLAG.BALANCE | LOADED_FLAG.ORDERS | LOADED_FLAG.POSITIONS;
    return (this.appliedSections & required) === required;
  }

  get hasTickerState(): boolean {
    return (this.appliedSections & LOADED_FLAG.TICKERS) !== 0;
  }

  private nativeStatsGroups = new Set<MessageHandlerStatsType>();
  private publicStatsGroups = new Set<MessageHandlerStatsType>();

  private readonly listeners = new Set<FrameListener>();
  private readonly observationListeners = new Set<(ids: Readonly<StoreData['updateIds']>) => void>();
  /** Account logic can observe equal stream censuses without waking UI subscribers. */
  subscribeAccountObservations(listener: (ids: Readonly<StoreData['updateIds']>) => void): () => void {
    this.observationListeners.add(listener);
    return () => {
      this.observationListeners.delete(listener);
    };
  }
  private readonly tickerReceiptListeners = new Set<(receipts: readonly TickerReceipt[]) => void>();
  /**
   * Every delivery of the tickers named by `setTickerReceipts`, equal prices included, once the
   * frame that carried them is published. Nothing arrives for a kept row or a snapshot.
   */
  subscribeTickerReceipts(listener: (receipts: readonly TickerReceipt[]) => void): () => void {
    this.tickerReceiptListeners.add(listener);
    return () => {
      this.tickerReceiptListeners.delete(listener);
    };
  }
  private notifyTickerReceipts(receipts: readonly TickerReceipt[]): void {
    const errors: unknown[] = [];
    for (const listener of this.tickerReceiptListeners) {
      try {
        listener(receipts);
      } catch (error) {
        errors.push(error);
      }
    }
    if (errors.length) throw new FrameStoreObserverError(errors, 'FrameStore ticker receipt subscriber failed');
  }
  private notifyAccountObservations(): void {
    const errors: unknown[] = [];
    for (const listener of this.observationListeners) {
      try {
        listener(this.accountObservations);
      } catch (error) {
        errors.push(error);
      }
    }
    if (errors.length) throw new FrameStoreObserverError(errors, 'FrameStore observation subscriber failed');
  }

  private readonly sectionVersions: Partial<Record<FrameSection, number>> = {};
  readonly recovery = new WorkerFrameRecoveryScopes();
  private sequence: number | undefined;
  private needsSnapshot = false;
  private notifying = false;
  private readonly notifications: Array<{ data: StoreData; versions: FrameVersions }> = [];

  private clearBookBaselines(): void {
    this.bookFrames.clear();
    this.frameBooks = new WeakMap();
    this.bookErrors = new WeakMap();
  }

  get data(): StoreData {
    return this.state;
  }
  get seq(): number | undefined {
    return this.sequence;
  }
  get snapshotRequired(): boolean {
    return this.needsSnapshot;
  }
  /**
   * Bitget's account mode from the source's VENUE_STATE (`[version, flags]`, `sdk-rs/venues/bitget/src/venue_state.rs`).
   * Undefined until detected. Meaningful on a Bitget stream only: other venues encode their own bytes.
   */
  get bitgetAccountMode(): 'classic' | 'uta' | undefined {
    const [version, flags = 0] = this.venueState ?? [];
    if ((version !== 1 && version !== 2) || !(flags & 1)) return undefined;
    return flags & 2 ? 'uta' : 'classic';
  }
  /**
   * Whether `secondPositions` is all there is. False from an older server, which never writes them, and while the
   * position list is incomplete or out of date: rows already known stay, but there may be more.
   */
  get secondPositionsKnown(): boolean {
    const { positions, positionsComplete, positionsStale } = this.loaded;
    const isCurrent = positions && positionsComplete === true && positionsStale !== true;
    return isCurrent && this.writtenSecondPositions() !== undefined;
  }
  /**
   * The `SecondPosition` rows from VENUE_STATE. Meaningful on an OKX or BloFin stream only. Empty also for an engine
   * that does not write them: `secondPositionsKnown`.
   */
  get secondPositions(): readonly SecondPosition[] {
    return this.writtenSecondPositions() ?? NO_SECOND_POSITIONS;
  }
  private secondPositionsOf?: { state: Uint8Array; rows: readonly SecondPosition[] | undefined };
  private writtenSecondPositions(): readonly SecondPosition[] | undefined {
    const state = this.venueState;
    if (!state) return undefined;
    if (this.secondPositionsOf?.state !== state) {
      this.secondPositionsOf = { state, rows: readSecondPositions(state) };
    }
    return this.secondPositionsOf.rows;
  }

  version(section: FrameSection): number {
    return this.sectionVersions[section] ?? 0;
  }
  get versions(): FrameVersions {
    return { ...this.sectionVersions };
  }

  subscribe(listener: FrameListener): () => void;
  subscribe<K extends FrameSection>(
    section: K,
    listener: (value: StoreData[K], version: number, data: StoreData) => void,
  ): () => void;
  subscribe<K extends FrameSection>(
    section: K | FrameListener,
    listener?: (value: StoreData[K], version: number, data: StoreData) => void,
  ): () => void {
    const callback: FrameListener =
      typeof section === 'function'
        ? section
        : (data, versions) => {
            const version = versions[section] ?? 0;
            if (version !== previous) {
              previous = version;
              listener?.(data[section], version, data);
            }
          };
    let previous = typeof section === 'function' ? 0 : this.version(section);
    this.listeners.add(callback);
    return () => {
      this.listeners.delete(callback);
    };
  }

  private publish(changes: Partial<StoreData>, accountRead = false): void {
    let next = this.state;
    const replace = <K extends FrameSection>(key: K) => {
      const value = changes[key];
      if (dequal(this.state[key], value)) return;
      next = { ...next, [key]: value };
      this.sectionVersions[key] = this.version(key) + 1;
    };
    for (const key of Object.keys(changes)) if (key !== 'updateIds') replace(key as FrameSection);
    // Rule 5 / #3640 review: empty/equal censuses are receipts, not UI mutations.
    if (!accountRead && (changes.orders !== undefined || changes.positions !== undefined)) {
      this.accountObservations = {
        orders: this.accountObservations.orders + Number(changes.orders !== undefined),
        positions: this.accountObservations.positions + Number(changes.positions !== undefined),
      };
    }
    const ordersChanged = next.orders !== this.state.orders;
    const positionsChanged = next.positions !== this.state.positions;
    if (!accountRead && (ordersChanged || positionsChanged)) {
      next = {
        ...next,
        updateIds: {
          orders: this.state.updateIds.orders + Number(ordersChanged),
          positions: this.state.updateIds.positions + Number(positionsChanged),
        },
      };
      this.sectionVersions.updateIds = this.version('updateIds') + 1;
    }
    const observationOnly =
      !accountRead &&
      !ordersChanged &&
      !positionsChanged &&
      (changes.orders !== undefined || changes.positions !== undefined);
    if (next === this.state) {
      if (observationOnly) this.notifyAccountObservations();
      return;
    }
    this.state = next;
    // Queue accepted UI state before account callbacks can throw or reenter.
    this.notifications.push({ data: next, versions: this.versions });
    let observationError: unknown;
    if (observationOnly) {
      try {
        this.notifyAccountObservations();
      } catch (error) {
        observationError = error;
      }
    }
    if (this.notifying) {
      if (observationError) throw observationError;
      return;
    }
    const errors: unknown[] = [];
    this.notifying = true;
    try {
      for (let entry = this.notifications.shift(); entry; entry = this.notifications.shift()) {
        for (const listener of this.listeners) {
          try {
            listener(entry.data, entry.versions);
          } catch (error) {
            errors.push(error);
          }
        }
      }
    } finally {
      this.notifying = false;
    }
    if (errors.length)
      throw new FrameStoreObserverError(
        observationError ? [observationError, ...errors] : errors,
        'FrameStore subscriber failed',
      );
    // Preserve the existing caller diagnostic after every queued UI update drains.
    if (observationError) throw observationError;
  }

  /** A transport snapshot establishes a new sequence domain; gaps refuse deltas. */
  ingest(frame: Frame, { snapshot = false, seq }: { snapshot?: boolean; seq?: number } = {}): void {
    if (seq !== undefined && (!Number.isSafeInteger(seq) || seq < 0)) {
      this.needsSnapshot = true;
      this.invalidateOrdersReadProof();
      throw new FrameApplyError('Invalid frame sequence');
    }
    if (
      !snapshot &&
      (this.needsSnapshot || (seq !== undefined && this.sequence !== undefined && seq !== this.sequence + 1))
    ) {
      this.needsSnapshot = true;
      this.invalidateMarketIdentity();
      throw new FrameApplyError('Frame sequence gap requires snapshot');
    }
    if (snapshot) {
      this.clearBookBaselines();
      this.appliedSections = 0;
      this.statusLoaded = initialStoreData.loaded;
      this.statusStaleSymbols = undefined;
      this.statusPositionsExcept = undefined;
      this.managedOrders = {};
      this.marketSymbols = [];
      this.marketIds = [];
      this.marketSizes = [];
      this.marketsNeedSnapshot = false;
      this.recovery.clear();
    }
    this.sequence = seq;
    this.needsSnapshot = false;
    this.apply(frame, true, snapshot);
  }

  reset(): void {
    this.ordersRead = undefined;
    this.causalOrdersRead = undefined;
    this.ordersProofNeedsSnapshot = false;
    this.venueState = undefined;
    this.nativeSections.reset();
    this.sourceClockSamples.fill(Number.NaN);
    this.sequence = undefined;
    this.needsSnapshot = false;
    this.appliedSections = 0;
    this.statusLoaded = initialStoreData.loaded;
    this.statusStaleSymbols = undefined;
    this.statusPositionsExcept = undefined;
    this.managedOrders = {};
    this.orderRows.clear();
    this.marketSymbols = [];
    this.marketIds = [];
    this.marketSizes = [];
    this.marketsNeedSnapshot = false;
    this.nativeStatsGroups.clear();
    this.publicStatsGroups.clear();
    this.clearBookBaselines();
    this.recovery.clear();
    this.publish(initialStoreData, true);
  }

  /** A frame-fed trading engine does not own its source's subscription diagnostics. */
  applyMessageHandlerStats(frame: Frame, source: 'account' | 'public' = 'account'): void {
    const stats = this.readMessageHandlerStats(frame, source);
    if (stats) this.publish({ messageHandlerStats: stats });
  }

  private readMessageHandlerStats(
    frame: Frame,
    source: 'account' | 'public' = 'account',
    previous = this.messageHandlerStats,
    sharedSection = false,
  ): StoreData['messageHandlerStats'] {
    const stats = sharedSection ? frame.publicMessageHandlerStats?.() : frame.messageHandlerStats?.();
    if (!stats) return undefined;
    const groups: MessageHandlerStatsType[] = ['public', 'business', 'futures', 'private'];
    const buckets: NonNullable<StoreData['messageHandlerStats']> = {
      public: {},
      business: {},
      futures: {},
      private: {},
      ...previous,
    };
    const owned = new Set<MessageHandlerStatsType>();
    for (let i = 0; i < stats.count; i++) {
      const group = groups[stats.group(i)];
      if (source !== 'public' || group !== 'private') owned.add(group);
    }
    if (stats.replace) {
      for (const group of source === 'public' ? this.publicStatsGroups : this.nativeStatsGroups) buckets[group] = {};
      for (const group of owned) buckets[group] = {};
    }
    const copied = new Set<MessageHandlerStatsType>();
    const now = Date.now();
    for (let i = 0; i < stats.count; i++) {
      const group = groups[stats.group(i)];
      if (source === 'public' && group === 'private') continue;
      const age = stats.ageMs(i);
      if (!copied.has(group)) {
        buckets[group] = { ...buckets[group] };
        copied.add(group);
      }
      buckets[group]![stats.topic(i)] = {
        lastMessageTimestamp: Number.isFinite(age) ? now - age : 0,
        lastCallbacksCount: stats.subscribed(i) && Number.isFinite(age) ? 1 : 0,
        hadHandlers: true,
      };
    }
    if (stats.replace) {
      if (source === 'public') this.publicStatsGroups = owned;
      else this.nativeStatsGroups = owned;
    }
    return buckets;
  }

  /** Forwarding workers skip book reconstruction before transferring the frame. */
  apply(frame: Frame, applyBooks = true, snapshot = false): void {
    this.withOrdersReadProof(() => {
      this.applyFrame(frame, applyBooks, snapshot);
      return true;
    });
  }

  private applyFrame(frame: Frame, applyBooks: boolean, snapshot: boolean): void {
    if (this.needsSnapshot && !snapshot) throw new FrameApplyError('Frame sequence gap requires snapshot');
    let accountRead: boolean | undefined;
    try {
      accountRead = frame.accountRead?.();
    } catch (error) {
      this.invalidateOrdersReadProof();
      throw new FrameApplyError(String(error));
    }
    if (snapshot) {
      this.needsSnapshot = false;
      this.nativeSections.reset();
    }
    // A snapshot always carries it, so one without it is unknown again; a delta sends it only on change.
    this.venueState = frame.venueState?.() ?? (snapshot ? undefined : this.venueState);
    const clockSample = frame.time - Date.now();
    if (frame.time > 0 && Number.isFinite(clockSample)) {
      this.sourceClockSamples[this.sourceClockNext] = clockSample;
      this.sourceClockNext = (this.sourceClockNext + 1) % SOURCE_CLOCK_SAMPLES;
    }
    // A writer with covers sends them beside every ORDERS; ORDERS without them clears.
    let ordersRead = snapshot ? undefined : this.ordersRead;
    let causalOrdersRead = snapshot || frame.first?.(SECTION.ORDERS) ? undefined : this.causalOrdersRead;
    const update: { -readonly [K in keyof StoreData]?: StoreData[K] } = snapshot
      ? { ...initialStoreData, positionSettings: this.positionSettings }
      : {};

    const errors: unknown[] = [];
    let accepted = 0;
    let rejected = 0;
    let bookRejected = false;
    const attempt = (read: () => void, section = 0) => {
      try {
        read();
      } catch (error) {
        this.appliedSections &= ~section;
        accepted &= ~section;
        rejected |= section;
        errors.push(error);
      }
    };
    let markets: ReturnType<Frame['markets']>;
    let tickers: ReturnType<Frame['tickers']>;
    let symbols = this.marketSymbols;
    let ids = this.marketIds;
    let sizes = this.marketSizes;
    const resolveSymbol = (market: number, fallback?: string) => symbols[market] ?? fallback ?? '';
    attempt(() => {
      markets = frame.markets();
    }, LOADED_FLAG.MARKETS);
    attempt(() => {
      if (markets) {
        const rows = readMarketFrame(frame, markets);
        if (rows === undefined) throw new Error('Missing Market output');
        const nextSymbols = rows.map((row) => row.symbol);
        update.markets = rows;
        accepted |= LOADED_FLAG.MARKETS;
        symbols = nextSymbols;
        ids = rows.map((row) => row.id);
        sizes = rows;
      }
    }, LOADED_FLAG.MARKETS);

    const marketsFailed = errors.length > 0 || (this.marketsNeedSnapshot && !(accepted & LOADED_FLAG.MARKETS));
    attempt(() => {
      const stats = this.readMessageHandlerStats(frame);
      if (stats) update.messageHandlerStats = stats;
      const shared = this.readMessageHandlerStats(frame, 'public', update.messageHandlerStats, true);
      if (shared) update.messageHandlerStats = shared;
    });

    this.marketsNeedSnapshot = marketsFailed;
    if (marketsFailed) {
      attempt(() => this.invalidateMarketIdentity());
      this.invalidMarketFrames.add(frame);
      // A rejected catalogue cannot replace the last accepted indexed sections.
      delete update.markets;
      delete update.tickers;
      delete update.orders;
      delete update.positions;
      if (!errors.length) errors.push(new Error('Market identity requires a snapshot'));
    }
    attempt(() => {
      if (marketsFailed) return;
      tickers = frame.tickers();
      const rows = readTickerFrame(tickers, (index) =>
        update.markets ? update.markets[index] : this.marketsBySymbol[resolveSymbol(index)],
      );
      if (rows) {
        update.tickers = rows;
        accepted |= LOADED_FLAG.TICKERS;
      }
    }, LOADED_FLAG.TICKERS);

    // Rows and the table copied by this frame are unpublished, so observations may fill them in place.
    const freshTickerRows = new Set<StoreData['tickers'][number]>();
    let freshTickers: StoreData['tickers'] | undefined;
    attempt(() => {
      if (marketsFailed) return;
      const deltas = readTickerDeltaFrame(frame, (update.tickers ?? this.tickers).length, Boolean(tickers));
      if (deltas)
        update.tickers = freshTickers = this.patchTickers(update.tickers ?? this.tickers, deltas, freshTickerRows);
    }, LOADED_FLAG.TICKERS);

    attempt(() => {
      if (marketsFailed) return;
      const observations = readTickerObservationFrame(frame, update.tickers ?? this.tickers);
      if (observations) {
        const current = update.tickers ?? this.tickers;
        const rows: Writable<StoreData['tickers'][number]>[] = current === freshTickers ? current : [...current];
        for (const [index, observedAt] of observations) {
          const row = rows[index];
          if (freshTickerRows.has(row)) row.observedAt = observedAt;
          else {
            rows[index] = { ...row, observedAt };
            freshTickerRows.add(rows[index]);
          }
        }
        update.tickers = freshTickers = rows;
      }
    }, LOADED_FLAG.TICKERS);

    let receipts: readonly TickerReceipt[] = [];
    attempt(() => {
      if (marketsFailed || !this.tickerReceiptListeners.size) return;
      receipts = readTickerReceiptFrame(frame, update.tickers ?? this.tickers);
    });

    attempt(() => {
      if (marketsFailed) return;
      const options = frame.optionTickers?.();
      if (!options?.length) return;
      const current = update.tickers ?? this.tickers;
      if (options.some(([index]) => !current[index])) throw new Error('Invalid option ticker row');
      const rows: Writable<StoreData['tickers'][number]>[] = current === freshTickers ? current : [...current];
      for (const [index, option] of options) {
        const row = rows[index];
        if (freshTickerRows.has(row)) row.option = option;
        else {
          rows[index] = { ...row, option };
          freshTickerRows.add(rows[index]);
        }
      }
      update.tickers = rows;
    }, LOADED_FLAG.TICKERS);

    attempt(() => {
      // Read even when markets failed: a skipped patch would break the section's chain.
      const ownership = frame.managedOrders?.(this.nativeSections);
      if (ownership !== undefined) this.managedOrders = ownership;
      if (marketsFailed) return;
      const rows = this.orderRows.read(frame, this.data, update.markets);
      if (rows || ownership !== undefined) {
        update.orders = this.orderRows.tag(rows ?? this.orders, this.managedOrders);
        if (rows) {
          accepted |= LOADED_FLAG.ORDERS;
          ordersRead = frame.ordersRead?.();
          causalOrdersRead = frame.ordersReadTokens?.();
        }
      }
    }, LOADED_FLAG.ORDERS);

    let positionsRead = false;
    attempt(() => {
      if (marketsFailed) return;
      const positions = readPositionFrame(frame, this.data, update.markets);
      if (positions) {
        positionsRead = true;
        update.positions = positions;
        // POSITIONS carries the native identity/settings independently of exposure.
        // Retain those generated settings by exact ID after authoritative closure.
        const settings = { ...(update.positionSettings ?? this.positionSettings) };
        for (const row of positions) {
          settings[row.id] = {
            ...settings[row.id],
            id: row.id,
            symbol: row.symbol,
            side: row.side,
            leverage: row.leverage,
            ...(row.marginType !== undefined && { marginType: row.marginType }),
            ...(row.positionMode !== undefined && { positionMode: row.positionMode }),
          };
        }
        update.positionSettings = settings;
        accepted |= LOADED_FLAG.POSITIONS;
      }
    }, LOADED_FLAG.POSITIONS);

    attempt(() => {
      const balance = readBalanceFrame(frame);
      if (balance) accepted |= LOADED_FLAG.BALANCE;
      if (balance) update.balance = { ...(update.balance ?? this.balance), ...balance };
    }, LOADED_FLAG.BALANCE);

    attempt(() => {
      const info = frame.balanceInfo?.(this.nativeSections);
      if (info !== undefined) update.balance = { ...(update.balance ?? this.balance), info };
    });

    let statusRead = false;
    attempt(() => {
      const status = frame.status();
      if (status) {
        const statusUpdate = readStoreStatus(status);
        this.statusLoaded = { ...this.statusLoaded, ...statusUpdate.loaded };
        this.statusStaleSymbols = frame.ordersStaleSymbols?.();
        this.statusPositionsExcept = frame.positionsCompleteExcept?.();
        update.latency = statusUpdate.latency;
        update.options = { ...this.options, ...statusUpdate.options };
        statusRead = true;
      }
    });
    // Producers send STATUS beside every positions table; a table that arrives
    // alone (a split route) cannot inherit the previous table's completeness.
    if (positionsRead && !statusRead) {
      this.statusLoaded = { ...this.statusLoaded, positionsComplete: false };
      this.statusPositionsExcept = undefined;
    }

    attempt(() => {
      if (marketsFailed) return;
      // Per-market leverage and margin type: the order form falls back to
      // `fetchedLeverage` when a market has no position.
      const settings = frame.settings();
      if (settings) {
        update.fetchedLeverage = readStoreSettings(settings, (update.options ?? this.options).isHedged, resolveSymbol);
        const retained = { ...(update.positionSettings ?? this.positionSettings) };
        for (const [id, previous] of Object.entries(retained)) {
          const rails = update.fetchedLeverage[previous.symbol];
          if (!rails) continue;
          retained[id] = {
            ...previous,
            leverage: previous.side === 'long' ? rails.buyLeverage : rails.sellLeverage,
            ...(rails.marginType !== undefined && { marginType: rails.marginType }),
          };
        }
        update.positionSettings = retained;
      }
    });

    readNativeDerivedSections(
      frame,
      this.nativeSections,
      (key, value) => {
        update[key] = value;
      },
      (error) => {
        errors.push(error);
      },
    );
    this.frameMarkets.set(frame, { symbols, ids, sizes });
    if (applyBooks && !marketsFailed) {
      try {
        this.ingestBooks(frame, symbols, ids, sizes);
      } catch (error) {
        bookRejected = true;
        // A rejected batch may discard valid deltas too; require fresh baselines.
        this.bookFrames.clear();
        this.bookErrors.set(frame, error);
        this.recovery.reject('books', error, frame, symbols);
        this.frameBooks.set(frame, []);
        errors.push(error);
      }
    } else if (marketsFailed) this.frameBooks.set(frame, []);
    else this.bookFrames.clear();

    this.marketSymbols = symbols;
    this.marketIds = ids;
    this.marketSizes = sizes;
    this.ordersRead = ordersRead;
    if (errors.length) this.invalidateOrdersReadProof();
    else if (snapshot) this.ordersProofNeedsSnapshot = false;
    this.causalOrdersRead = this.ordersProofNeedsSnapshot ? undefined : causalOrdersRead;
    // Install proof before notifying startup waiters. Empty validated tables
    // count; rejected sections leave independent accepted peers usable.
    if (accepted & LOADED_FLAG.MARKETS) this.recovery.acceptMarketSnapshot();
    this.appliedSections |= accepted;
    // Readiness requires successfully decoded data, including after a new snapshot.
    update.loaded = {
      markets: this.statusLoaded.markets && this.hasMarketIdentity,
      tickers: this.statusLoaded.tickers && this.hasTickerState,
      balance: this.statusLoaded.balance && this.hasAccountState,
      orders: this.statusLoaded.orders && this.hasAccountState,
      positions: this.statusLoaded.positions && this.hasAccountState,
      // Omit absent proof to preserve the loaded-category shape for older callers.
      ...(this.statusLoaded.positions && this.statusLoaded.positionsComplete === true && this.hasAccountState
        ? { positionsComplete: true }
        : {}),
      ...(this.statusLoaded.orders && this.statusLoaded.ordersStale === true && this.hasAccountState
        ? { ordersStale: true }
        : {}),
      ...(this.statusLoaded.positions && this.statusLoaded.positionsStale === true && this.hasAccountState
        ? { positionsStale: true }
        : {}),
    };
    update.ordersStaleSymbols = update.loaded.ordersStale ? this.statusStaleSymbols : undefined;
    update.positionsCompleteExcept =
      update.loaded.positions && !update.loaded.positionsComplete ? this.statusPositionsExcept : undefined;

    let changed = false;
    for (const _key in update) {
      changed = true;
      break;
    }
    // A current-state read is not another independent venue observation. Its
    // pending stream frame still owns order/position freshness when it arrives.
    // A failing subscriber is reported once every other one has heard; the frame itself was good.
    const observerErrors: unknown[] = [];
    const notify = (deliver: () => void) => {
      try {
        deliver();
      } catch (error) {
        (errors.length ? errors : observerErrors).push(error);
      }
    };
    if (changed) notify(() => this.publish(update, snapshot || accountRead));
    // A refused ticker section leaves an older price in the row, which this frame never delivered.
    if (receipts.length && !(rejected & LOADED_FLAG.TICKERS)) notify(() => this.notifyTickerReceipts(receipts));
    if (errors.length) {
      const error = new FrameApplyError(
        errors.map(String).join('; '),
        bookRejected,
        errors.length > (bookRejected ? 1 : 0),
      );
      if (error.otherRejected) this.recovery.reject('frame', error);
      throw error;
    }
    if (observerErrors.length) throw observerErrors[0];
  }

  invalidateMarketIdentity(): void {
    this.invalidateOrdersReadProof();
    this.appliedSections &= ~(LOADED_FLAG.MARKETS | LOADED_FLAG.ORDERS | LOADED_FLAG.POSITIONS | LOADED_FLAG.TICKERS);
    this.marketsNeedSnapshot = true;
    this.bookFrames.clear();
    this.statusPositionsExcept = undefined;
    if (this.loaded.positionsComplete || this.positionsCompleteExcept) {
      const loaded = { ...this.loaded };
      delete loaded.positionsComplete;
      this.publish({ loaded, positionsCompleteExcept: undefined });
    }
  }

  marketSymbolsFor(frame: Frame): readonly string[] {
    return this.frameMarkets.get(frame)?.symbols ?? this.marketSymbols;
  }

  books(frame: Frame): FrameBook[] {
    if (this.bookErrors.has(frame)) throw this.bookErrors.get(frame);
    const captured = this.frameMarkets.get(frame);
    const markets = captured ? undefined : frame.markets();
    return this.ingestBooks(
      frame,
      captured?.symbols ??
        (markets ? Array.from({ length: markets.count }, (_, i) => markets.symbol(i)) : this.marketSymbols),
      captured?.ids ?? (markets ? Array.from({ length: markets.count }, (_, i) => markets.id(i)) : this.marketIds),
      captured?.sizes ??
        (markets
          ? Array.from({ length: markets.count }, (_, i) => ({
              contractSize: markets.contractSize[i],
              isInverse: (markets.flags[i] & MARKET_FLAG.INVERSE) !== 0,
            }))
          : this.marketSizes),
    );
  }

  private ingestBooks(frame: Frame, symbols: string[], ids: string[], sizes: readonly BookSizeMarket[]): FrameBook[] {
    const cached = this.frameBooks.get(frame);
    if (cached) return cached;
    const rows = this.bookFrames.read(frame, symbols, ids, sizes);
    this.frameBooks.set(frame, rows);
    this.recovery.acceptBooks(rows);
    return rows;
  }

  candles(frame: Frame): FrameCandle[] {
    if (this.invalidMarketFrames.has(frame)) throw new FrameApplyError('Candle identity requires a market snapshot');
    try {
      const rows = readCandleFrame(frame, this.frameMarkets.get(frame)?.symbols ?? this.marketSymbols);
      this.recovery.acceptCandles(rows);
      return rows;
    } catch (error) {
      this.recovery.reject('candles', error, frame, this.marketSymbolsFor(frame));
      throw error;
    }
  }

  fills(frame: Frame): OrderFillEvent[] {
    try {
      const rows = readFillFrame(frame);
      this.recovery.acceptFills(rows.length > 0);
      return rows;
    } catch (error) {
      this.recovery.reject('fills', error);
      throw new FrameApplyError(error instanceof Error ? error.message : String(error));
    }
  }
}
