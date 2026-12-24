import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import type {
  Candle,
  ExchangeName,
  ExchangeOptions,
  Market,
  OHLCVOptions,
  OrderBook,
  PublicDataSource,
  Ticker,
} from '../../types';
import type { RustEngineExchange } from './rust.exchange';

/** Explicitly transfer the shared port when options cross a worker boundary. */
export type RustPublicFeedPolicy = { mode: 'direct' | 'disabled' } | { mode: 'shared'; port: MessagePort };

export type RustPublicFeedPort = {
  postMessage(data: unknown): void;
  addEventListener(type: 'message' | 'messageerror', listener: Listener): void;
  removeEventListener(type: 'message' | 'messageerror', listener: Listener): void;
  start(): void;
  close(): void;
};

type FeedUpdate = {
  op: 'publicFeedUpdate';
  tickers?: Array<
    Partial<Record<Exclude<keyof Ticker, 'id' | 'symbol' | 'info' | 'midPrice' | 'observedAt'>, number>> & {
      symbol: string;
      midPrice?: number | null;
      observedAt?: Ticker['observedAt'];
    }
  >;
  books?: Array<{ symbol: string; bids: number[][]; asks: number[][] }>;
  candles?: Array<Candle & { symbol: string; interval: string }>;
  messageHandlerStats?: { replace: boolean; rows: Array<{ group: number; topic: string; subscribed: boolean; active: boolean; ageMs: number | null }> };
};
type Request =
  | { op: 'hello'; identity: string; observations?: boolean }
  | { op: 'tickerSymbols'; symbols: string[] }
  | { op: 'snapshot' | 'dispose' | 'ping' }
  | { op: 'book'; symbol: string; subscribe: boolean }
  | { op: 'candle'; symbol: string; interval: OHLCVOptions['interval']; subscribe: boolean }
  // A chart's forced reset on an account: the source's socket is the one carrying the stream.
  | { op: 'repair'; symbol: string; interval: OHLCVOptions['interval'] };
type FeedMarket = Pick<
  Market,
  'id' | 'symbol' | 'contractSize' | 'isSpot' | 'isPerpetual' | 'isInverse' | 'isExpiring'
> & {
  symbolType?: string;
  marketRegion?: string;
  underlyingTicker?: string;
  instrumentKind?: string;
  underlying?: string;
  expiry?: number;
  strike?: number;
  // A published settlement price is an outcome, not identity, so it never fails the catalogue check.
  option?: Omit<NonNullable<Market['option']>, 'settlementPrice'>;
};
const stringValue = (value: unknown) => (typeof value === 'string' ? value : undefined);
const numberValue = (value: unknown) => (typeof value === 'number' && Number.isFinite(value) ? value : undefined);
const feedMarket = (market: Market): FeedMarket => ({
  id: market.id,
  symbol: market.symbol,
  contractSize: market.contractSize ?? 1,
  isSpot: Boolean(market.isSpot),
  isPerpetual: Boolean(market.isPerpetual),
  isInverse: Boolean(market.isInverse),
  isExpiring: Boolean(market.isExpiring),
  symbolType: stringValue(market.info?.symbolType),
  marketRegion: stringValue(market.info?.marketRegion),
  underlyingTicker: stringValue(market.info?.underlyingTicker),
  instrumentKind: stringValue(market.info?.instrumentKind),
  underlying: stringValue(market.info?.underlying),
  expiry: numberValue(market.info?.expiry),
  strike: numberValue(market.info?.strike),
  ...(market.option && {
    option: {
      underlying: market.option.underlying,
      expiry: market.option.expiry,
      strike: market.option.strike,
      right: market.option.right,
      style: market.option.style,
      settlement: market.option.settlement,
      settleAsset: market.option.settleAsset,
      premiumAsset: market.option.premiumAsset,
      chain: market.option.chain,
      index: market.option.index,
    },
  }),
});
/**
 * Option rows list and expire mid-session (TEAL-425): a catalogue change that only adds or
 * drops option rows is re-announced. Any other change, to any row, still fails closed.
 */
const optionListingOnly = (previous: FeedMarket[], next: FeedMarket[]) => {
  const before = new Map(previous.map((market) => [market.symbol, JSON.stringify(market)]));
  const after = new Set(next.map((market) => market.symbol));
  return (
    next.every((market) => {
      const old = before.get(market.symbol);
      return old === undefined ? Boolean(market.option) : old === JSON.stringify(market);
    }) && previous.every((market) => after.has(market.symbol) || Boolean(market.option))
  );
};
type Reply = { op: 'ready'; markets: FeedMarket[] } | { op: 'pong' } | { op: 'error'; message: string } | { op: 'publicDiagnostics'; frame: ArrayBuffer } | FeedUpdate;

const tickerFields = [
  'bid',
  'ask',
  'last',
  'mark',
  'index',
  'percentage',
  'openInterest',
  'fundingRate',
  'fundingTime',
  'volume',
  'quoteVolume',
] as const;

/** Excludes credentials/account settings; includes all public-product selectors. */
export const rustPublicFeedIdentity = (name: ExchangeName, options: ExchangeOptions) =>
  JSON.stringify([
    name,
    Boolean(options.testnet),
    Boolean(options.enableSpotMarkets),
    name === 'hyperliquid' && options.hyperliquidFastBook === true,
    Boolean(options.enableInverseMarkets),
    Boolean(options.enableOptionMarkets),
    options.bybitSiteId ?? '',
    options.extra?.hyrotraderMode ?? 'production',
    options.polymarket?.marketSlugs?.slice().sort() ?? null,
  ]);

/** A running public Rust engine owns parsing/subscriptions; ports carry public fields only. */
const sourcesWithProvider = new WeakSet<RustEngineExchange>();

export class RustPublicFeedProvider {
  private readonly clients = new Map<RustPublicFeedPort, { cleanup(): void; expired(): boolean }>();
  private disposed = false;
  private sweep?: ReturnType<typeof setInterval>;
  private readonly tickerDemands = new Map<RustPublicFeedPort, string[]>();
  private readonly originalTickerSymbols: string[];

  constructor(private readonly source: RustEngineExchange) {
    if (!source.hasStarted || !source.store.loaded.markets || !source.store.loaded.tickers || source.isDisposed)
      throw new Error('Shared public feed requires a started, loaded Rust source');
    if (!source.store.markets.length || !source.store.tickers.length)
      throw new Error('Shared public feed source has no instruments or tickers');
    if (!source.isPublicDataOnly) throw new Error('Shared public feed requires a public-data-only Rust source');
    if (source.publicFeedMode !== 'direct')
      throw new Error('Shared public feed source must own its direct public feed');
    if (sourcesWithProvider.has(source)) throw new Error('A Rust source already has a public feed provider');
    sourcesWithProvider.add(source);
    this.originalTickerSymbols = [...source.getActiveTickerSymbols()];
  }

  /**
   * An empty demand wants every ticker, but option tickers stream only by name
   * (TEAL-429): a demand naming only options still wants every other ticker, and an
   * "every ticker" demand never drops another account's options.
   */
  private updateTickerDemand() {
    if (this.source.isDisposed) return;
    const markets = this.source.store.marketsBySymbol;
    const demands = [this.originalTickerSymbols, ...this.tickerDemands.values()];
    const options = demands.flat().filter((symbol) => markets[symbol]?.option);
    const everyTicker = demands.some((symbols) => symbols.every((symbol) => markets[symbol]?.option));
    this.source.setActiveTickerSymbols([...new Set(everyTicker ? options : demands.flat())]);
  }

  attach(port: RustPublicFeedPort): () => void {
    if (this.disposed || this.source.isDisposed) throw new Error('Shared public feed provider disposed');
    if (this.clients.has(port)) throw new Error('Shared public feed port already attached');
    let ready = false;
    let observations = false;
    let lastSeen = Date.now();
    const catalog = () => this.source.store.markets.map(feedMarket);
    let announced = catalog();
    let announcedText = JSON.stringify(announced);
    const subscriptions = new Map<string, () => void>();
    // Book/candle requests for an option the source has not listed yet wait for its listing.
    const waiting = new Map<string, Extract<Request, { op: 'book' | 'candle' }>>();
    const send = (message: Reply) => {
      try {
        port.postMessage(message);
      } catch {
        cleanup();
      }
    };
    const seed = () => {
      if (!ready || !this.source.store.loaded.tickers) return;
      const tickers = this.source.store.tickers.map((ticker) => tickerRow(ticker, observations));
      send({ op: 'publicFeedUpdate', tickers });
    };
    const unsubscribe = this.source.observePublicFeed({
      updated: (catalogChanged) => {
        const next = catalogChanged ? catalog() : announced;
        const nextText = catalogChanged ? JSON.stringify(next) : announcedText;
        if (nextText !== announcedText) {
          if (!optionListingOnly(announced, next)) {
            send({ op: 'error', message: 'Shared public feed catalog changed; restart provider and accounts' });
            cleanup();
            return;
          }
          announced = next;
          announcedText = nextText;
          if (ready) send({ op: 'ready', markets: next });
        }
        if (catalogChanged) {
          // A newly listed option may already be in a retained ticker demand or a waiting request.
          this.updateTickerDemand();
          for (const request of [...waiting.values()]) subscribe(request);
        }
        seed();
      },
      diagnostics: (frame) => {
        if (ready) send({ op: 'publicDiagnostics', frame: frame.buffer.slice(0) });
      },
      closed: () => {
        send({ op: 'error', message: 'Shared public feed source disposed' });
        cleanup();
      },
    });
    const cleanup = () => {
      if (!this.clients.delete(port)) return;
      if (!this.clients.size) {
        clearInterval(this.sweep);
        this.sweep = undefined;
      }
      unsubscribe();
      this.tickerDemands.delete(port);
      this.updateTickerDemand();
      for (const stop of subscriptions.values()) stop();
      subscriptions.clear();
      waiting.clear();
      port.removeEventListener('message', onMessage);
      port.removeEventListener('messageerror', onError);
      port.close();
    };
    const onError = () => cleanup();
    const onMessage = (event: MessageEvent<Request>) => {
      const data = event.data;
      if (!data || typeof data !== 'object') return;
      lastSeen = Date.now();
      if (data.op === 'hello') {
        if (data.identity !== rustPublicFeedIdentity(this.source.name, this.source.options)) {
          send({ op: 'error', message: 'Shared public feed venue/network/product mismatch' });
          cleanup();
          return;
        }
        ready = true;
        observations = data.observations === true;
        send({ op: 'ready', markets: this.source.store.markets.map(feedMarket) });
        const snapshot = this.source.snapshotFrame();
        if (snapshot && new Frame(snapshot).messageHandlerStats())
          send({ op: 'publicDiagnostics', frame: snapshot });
        seed();
      } else if (data.op === 'dispose') cleanup();
      else if (ready && data.op === 'tickerSymbols') {
        if (!Array.isArray(data.symbols) || data.symbols.some((symbol) => typeof symbol !== 'string')) return;
        this.tickerDemands.set(port, data.symbols);
        this.updateTickerDemand();
      } else if (ready && data.op === 'ping') send({ op: 'pong' });
      else if (ready && data.op === 'snapshot') seed();
      else if (ready && data.op === 'repair') {
        // Only a stream this account holds; the source's engine decides resubscribe or reconnect.
        if (subscriptions.has(`candle:${data.symbol}:${data.interval}`))
          this.source.repairOHLCV({ symbol: data.symbol, interval: data.interval });
      } else if (ready && (data.op === 'book' || data.op === 'candle')) subscribe(data);
    };
    const subscribe = (data: Extract<Request, { op: 'book' | 'candle' }>) => {
      if (typeof data.symbol !== 'string') {
        send({ op: 'error', message: 'Shared public feed symbol unavailable' });
        return;
      }
      const interval = data.op === 'candle' ? data.interval : '1m';
      const key = data.op === 'book' ? `book:${data.symbol}` : `candle:${data.symbol}:${interval}`;
      if (!data.subscribe) {
        subscriptions.get(key)?.();
        subscriptions.delete(key);
        waiting.delete(key);
        return;
      }
      const market = this.source.store.marketsBySymbol[data.symbol];
      // A retained expired option keeps its frozen book, so it waits as if unlisted.
      if (!market || (market.option && !market.active)) {
        waiting.set(key, data);
        return;
      }
      waiting.delete(key);
      if (subscriptions.has(key)) return;
      if (data.op === 'book') {
        const symbol = data.symbol;
        const forward = (book: OrderBook) =>
          send({
            op: 'publicFeedUpdate',
            books: [
              {
                symbol,
                bids: book.bids.map(({ price, amount }) => [price, amount]),
                asks: book.asks.map(({ price, amount }) => [price, amount]),
              },
            ],
          });
        subscriptions.set(key, this.source.listenOrderBookForFeed(symbol, forward));
        const snapshot = this.source.snapshotOrderBook(symbol);
        if (snapshot) forward(snapshot);
      } else {
        const { symbol } = data;
        subscriptions.set(
          key,
          this.source.listenOHLCVForFeed({ symbol, interval }, (candle) =>
            send({
              op: 'publicFeedUpdate',
              candles: [
                {
                  symbol,
                  interval,
                  timestamp: candle.timestamp,
                  open: candle.open,
                  high: candle.high,
                  low: candle.low,
                  close: candle.close,
                  volume: candle.volume,
                },
              ],
            }),
          ),
        );
      }
    };
    this.clients.set(port, { cleanup, expired: () => Date.now() - lastSeen > (ready ? 20_000 : 10_000) });
    this.sweep ??= setInterval(() => {
      for (const client of this.clients.values()) if (client.expired()) client.cleanup();
    }, 5_000);
    port.addEventListener('message', onMessage);
    port.addEventListener('messageerror', onError);
    port.start();
    return cleanup;
  }

  dispose() {
    if (this.disposed) return;
    this.disposed = true;
    sourcesWithProvider.delete(this.source);
    for (const [port, client] of this.clients) {
      try {
        port.postMessage({ op: 'error', message: 'Shared public feed provider disposed' } satisfies Reply);
      } catch {
        // A closed port still needs its subscriptions released.
      } finally {
        client.cleanup();
      }
    }
  }
}

/** Account-side lifecycle; feed data always enters the native engine before frames. */
export class RustPublicFeedClient {
  private disposed = false;
  private ready = false;
  private catalog = new Map<string, FeedMarket>();
  private accountMarkets: FeedMarket[] = [];
  private timer?: ReturnType<typeof setTimeout>;
  private heartbeat?: ReturnType<typeof setInterval>;
  private lastPong = 0;
  private reject?: (error: Error) => void;
  private resolve?: () => void;
  constructor(
    private readonly port: RustPublicFeedPort,
    private readonly identity: string,
    private readonly ingest: (update: FeedUpdate) => Promise<unknown>,
    private readonly fail: (error: Error) => void,
    private readonly policy: { handshakeTimeoutMs?: number; inProcess?: boolean; observations?: boolean } = {},
  ) {}

  get isReady() {
    return this.ready;
  }

  connect(): Promise<void> {
    return new Promise((resolve, reject) => {
      this.resolve = resolve;
      this.reject = reject;
      this.port.addEventListener('message', this.receive);
      this.port.addEventListener('messageerror', this.messageError);
      this.port.start();
      // An in-process source that has not loaded must not take private startup with it, as in TS.
      this.timer = setTimeout(() => {
        if (!this.policy.inProcess) this.failed(new Error('Shared public feed handshake timed out'));
        else {
          this.resolve?.();
          this.reject = undefined;
        }
      }, this.policy.handshakeTimeoutMs ?? 10_000);
      this.send({ op: 'hello', identity: this.identity, ...(this.policy.observations && { observations: true }) });
    });
  }
  private failed = (error: Error) => {
    if (this.disposed) return;
    this.reject?.(error);
    this.fail(error);
    this.dispose();
  };
  private messageError = () => this.failed(new Error('Shared public feed message error'));
  private receive = (event: MessageEvent<Reply>) => {
    if (this.disposed) return;
    const message = event.data;
    if (!message || typeof message !== 'object') return;
    if (message.op === 'ready') {
      if (
        !Array.isArray(message.markets) ||
        message.markets.some((market) => !market || typeof market.symbol !== 'string')
      ) {
        this.failed(new Error('Invalid shared public feed catalog'));
        return;
      }
      const catalog = new Map(message.markets.map((market) => [market.symbol, market]));
      try {
        this.validateCatalog(this.accountMarkets, catalog);
      } catch (error) {
        this.failed(error instanceof Error ? error : new Error(String(error)));
        return;
      }
      this.catalog = catalog;
      this.ready = true;
      this.lastPong = Date.now();
      if (!this.heartbeat)
        this.heartbeat = setInterval(() => {
          if (Date.now() - this.lastPong > 15_000) this.failed(new Error('Shared public feed connection lost'));
          else this.send({ op: 'ping' });
        }, 5_000);
      clearTimeout(this.timer);
      this.resolve?.();
      this.reject = undefined;
    } else if (message.op === 'pong') this.lastPong = Date.now();
    else if (message.op === 'error') this.failed(new Error(message.message));
    else if (this.ready && message.op === 'publicDiagnostics') {
      if (!(message.frame instanceof ArrayBuffer)) this.failed(new Error('Invalid native public diagnostics'));
      else {
        try {
          const stats = new Frame(message.frame).messageHandlerStats();
          if (stats) void this.ingest({
            op: 'publicFeedUpdate',
            messageHandlerStats: { replace: stats.replace, rows: Array.from({ length: stats.count }, (_, index) => ({
              group: stats.group(index), topic: stats.topic(index), subscribed: stats.subscribed(index), active: stats.active(index),
              ageMs: Number.isNaN(stats.ageMs(index)) ? null : stats.ageMs(index),
            })) },
          }).catch(this.failed);
        }
        catch (error) { this.failed(error instanceof Error ? error : new Error(String(error))); }
      }
    }
    else if (this.ready && message.op === 'publicFeedUpdate') void this.ingest(message).catch(this.failed);
  };
  validateMarkets(markets: Market[]): void {
    const expected = markets.map(feedMarket);
    this.validateCatalog(expected, this.catalog);
    this.accountMarkets = expected;
  }
  private validateCatalog(markets: FeedMarket[], catalog: Map<string, FeedMarket>): void {
    for (const market of markets) {
      const shared = catalog.get(market.symbol);
      // exchange-server's source can trail the account's own catalog by a listing, and any
      // source can trail it by an option listing until its own refresh re-announces `ready`.
      if (!shared && (this.policy.inProcess || market.option)) continue;
      if (JSON.stringify(shared) !== JSON.stringify(market)) {
        throw new Error(`Shared public feed catalog/product mismatch: ${market.symbol}`);
      }
    }
  }
  send(message: Request) {
    if (!this.disposed) {
      try {
        this.port.postMessage(message);
      } catch (error) {
        this.failed(error instanceof Error ? error : new Error(String(error)));
      }
    }
  }
  dispose() {
    if (this.disposed) return;
    this.disposed = true;
    try {
      this.port.postMessage({ op: 'dispose' } satisfies Request);
    } catch {
      /* Already disconnected. */
    }
    clearTimeout(this.timer);
    clearInterval(this.heartbeat);
    this.reject?.(new Error('Shared public feed disposed during startup'));
    this.port.removeEventListener('message', this.receive);
    this.port.removeEventListener('messageerror', this.messageError);
    this.port.close();
  }
}

type Listener = (event: MessageEvent) => void;

/** One end of an in-memory port pair: same-realm hosts need no structured clone. */
class InProcessPort {
  peer?: InProcessPort;
  private closed = false;
  private readonly listeners = new Set<Listener>();
  postMessage(data: unknown) {
    if (this.closed) throw new Error('In-process public feed port closed');
    const peer = this.peer;
    // Asynchronous like a MessagePort, so neither side re-enters the other.
    queueMicrotask(() => {
      if (!peer || peer.closed) return;
      for (const listener of [...peer.listeners]) listener({ data } as MessageEvent);
    });
  }
  addEventListener(type: string, listener: Listener) {
    if (type === 'message') this.listeners.add(listener);
  }
  removeEventListener(type: string, listener: Listener) {
    if (type === 'message') this.listeners.delete(listener);
  }
  start() {}
  close() {
    this.closed = true;
    this.listeners.clear();
  }
}

/** A connected pair of in-memory ports for a same-realm public feed. */
export const inProcessPortPair = (): [RustPublicFeedPort, RustPublicFeedPort] => {
  const a = new InProcessPort();
  const b = new InProcessPort();
  a.peer = b;
  b.peer = a;
  return [a, b];
};

/** In-process sources load before handing data over; TS waits as long. */
export const IN_PROCESS_PUBLIC_FEED_TIMEOUT_MS = 30_000;
const IN_PROCESS_TICKER_INTERVAL_MS = 250;
const IN_PROCESS_CLIENT_EXPIRY_MS = 20_000;

type TickerRow = NonNullable<FeedUpdate['tickers']>[number];
const tickerRow = (ticker: Ticker, observations = true): TickerRow => {
  const row: TickerRow = {
    symbol: ticker.symbol,
    midPrice: typeof ticker.midPrice === 'number' && Number.isFinite(ticker.midPrice) ? ticker.midPrice : null,
  };
  for (const field of tickerFields) if (Number.isFinite(ticker[field])) row[field] = ticker[field];
  if (observations && ticker.observedAt) row.observedAt = [...ticker.observedAt];
  return row;
};
const sameRow = (a: TickerRow, b: TickerRow) =>
  a.midPrice === b.midPrice &&
  (a.observedAt === undefined) === (b.observedAt === undefined) &&
  [0, 1, 2].every((slot) => a.observedAt?.[slot] === b.observedAt?.[slot]) &&
  tickerFields.every((field) => a[field] === b[field]);

type HubClient = {
  ready: boolean;
  observations: boolean;
  lastSeen: number;
  send(message: Reply): void;
  resubscribe(): void;
  cleanup(): void;
};

/** One per source: a single store subscription and one ticker delta per tick for every account. */
class InProcessHub {
  readonly clients = new Set<HubClient>();
  catalogSymbols = new Set<string>();
  private catalog = '';
  private markets: FeedMarket[] = [];
  private lastMarkets?: Market[];
  private rows = new Map<string, TickerRow>();
  private tickerTimer?: ReturnType<typeof setTimeout>;
  private sweep?: ReturnType<typeof setInterval>;
  private readonly unsubscribe: () => void;
  private readonly nativeSnapshot: () => ArrayBuffer | undefined;

  constructor(
    private readonly source: PublicDataSource,
    private readonly release: () => void,
  ) {
    if (!source.snapshotFrame) throw new Error('Native shared public source requires snapshotFrame');
    this.nativeSnapshot = source.snapshotFrame.bind(source);
    this.unsubscribe = source.store.subscribe(() => this.updated());
    this.sweep = setInterval(() => {
      const now = Date.now();
      for (const client of this.clients)
        if (client.ready && now - client.lastSeen > IN_PROCESS_CLIENT_EXPIRY_MS) client.cleanup();
    }, 5_000);
  }

  read<T>(fn: () => T): T | undefined {
    try {
      return fn();
    } catch {
      // The source throws while it restarts; the next notify retries.
      return undefined;
    }
  }

  get loaded() {
    return Boolean(
      this.read(
        () =>
          this.source.store.loaded.markets && this.source.store.loaded.tickers && this.source.store.markets.length > 0,
      ),
    );
  }

  /** Re-reads the catalog; true when it changed and every ready client was re-announced. */
  private refreshCatalog(): boolean {
    const markets = this.read(() => this.source.store.markets);
    if (!markets?.length || markets === this.lastMarkets) return false;
    this.lastMarkets = markets;
    const next = markets.map(feedMarket);
    const text = JSON.stringify(next);
    if (text === this.catalog) return false;
    this.catalog = text;
    this.markets = next;
    this.catalogSymbols = new Set(next.map((market) => market.symbol));
    return true;
  }

  private fullSeed(): Reply | undefined {
    const tickers = this.read(() => this.source.store.tickers);
    if (!tickers?.length) return undefined;
    this.rows = new Map(tickers.map((ticker) => [ticker.symbol, tickerRow(ticker)]));
    return { op: 'publicFeedUpdate', tickers: [...this.rows.values()] };
  }

  /** Announces the catalog and a full seed to one client, once the source has loaded. */
  greet(client: HubClient) {
    if (!this.loaded) return;
    this.refreshCatalog();
    if (!this.catalog) return;
    client.ready = true;
    client.lastSeen = Date.now();
    client.send({ op: 'ready', markets: this.markets });
    this.seed(client);
    client.resubscribe();
  }

  private diagnostics(client: HubClient) {
    const frame = this.read(this.nativeSnapshot);
    if (frame && new Frame(frame).messageHandlerStats()) client.send({ op: 'publicDiagnostics', frame });
  }

  seed(client: HubClient) {
    this.diagnostics(client);
    const tickers = this.read(() => this.source.store.tickers);
    if (!tickers?.length) return;
    client.send({ op: 'publicFeedUpdate', tickers: tickers.map((ticker) => tickerRow(ticker, client.observations)) });
  }

  private updated() {
    if (!this.loaded) return;
    if (this.refreshCatalog()) {
      const seed = this.fullSeed();
      for (const client of this.clients) {
        client.ready = true;
        client.send({ op: 'ready', markets: this.markets });
        if (seed) client.send(seed);
        this.diagnostics(client);
        client.resubscribe();
      }
      return;
    }
    for (const client of this.clients) if (!client.ready) this.greet(client);
    this.tickerTimer ??= setTimeout(this.tick, IN_PROCESS_TICKER_INTERVAL_MS);
  }

  private tick = () => {
    this.tickerTimer = undefined;
    for (const client of this.clients) if (client.ready) this.diagnostics(client);
    const tickers = this.read(() => this.source.store.tickers);
    if (!tickers?.length) return;
    const changed: TickerRow[] = [];
    for (const ticker of tickers) {
      const row = tickerRow(ticker);
      const previous = this.rows.get(row.symbol);
      if (previous && sameRow(previous, row)) continue;
      this.rows.set(row.symbol, row);
      changed.push(row);
    }
    if (!changed.length) return;
    const update: Reply = { op: 'publicFeedUpdate', tickers: changed };
    for (const client of this.clients) if (client.ready) client.send(update);
  };

  remove(client: HubClient) {
    this.clients.delete(client);
    if (this.clients.size) return;
    clearTimeout(this.tickerTimer);
    clearInterval(this.sweep);
    this.unsubscribe();
    this.release();
  }
}

const inProcessHubs = new WeakMap<PublicDataSource, InProcessHub>();

/**
 * Serves the shared-feed protocol from an in-process `PublicDataSource`
 * (exchange-server's per-venue public exchange). The source survives its own
 * restarts, so accounts keep running; catalog changes re-send `ready`, and
 * book/candle requests for symbols the source has not announced wait for it.
 */
export const serveInProcessPublicData = (source: PublicDataSource, port: RustPublicFeedPort): (() => void) => {
  let hub = inProcessHubs.get(source);
  if (!hub) {
    hub = new InProcessHub(source, () => inProcessHubs.delete(source));
    inProcessHubs.set(source, hub);
  }
  const owner = hub;
  let disposed = false;
  // key -> request; a null stop means the symbol is not in the source catalog yet.
  const subscriptions = new Map<string, { request: Extract<Request, { op: 'book' | 'candle' }>; stop?: () => void }>();
  const subscribe = (entry: { request: Extract<Request, { op: 'book' | 'candle' }>; stop?: () => void }) => {
    const { request } = entry;
    const symbol = request.symbol;
    if (entry.stop || !owner.catalogSymbols.has(symbol)) return;
    entry.stop =
      request.op === 'book'
        ? owner.read(() =>
            source.listenOrderBook(symbol, (book) =>
              client.send({
                op: 'publicFeedUpdate',
                books: [
                  {
                    symbol,
                    bids: book.bids.map(({ price, amount }) => [price, amount]),
                    asks: book.asks.map(({ price, amount }) => [price, amount]),
                  },
                ],
              }),
            ),
          )
        : owner.read(() =>
            source.listenOHLCV({ symbol, interval: request.interval }, (candle) =>
              client.send({
                op: 'publicFeedUpdate',
                candles: [
                  {
                    symbol,
                    interval: request.interval,
                    timestamp: candle.timestamp,
                    open: candle.open,
                    high: candle.high,
                    low: candle.low,
                    close: candle.close,
                    volume: candle.volume,
                  },
                ],
              }),
            ),
          );
  };
  const client: HubClient = {
    observations: false,
    ready: false,
    lastSeen: Date.now(),
    send: (message) => {
      try {
        const outgoing =
          message.op === 'publicFeedUpdate' && message.tickers && !client.observations
            ? { ...message, tickers: message.tickers.map(({ observedAt: _observedAt, ...row }) => row) }
            : message;
        port.postMessage(outgoing);
      } catch {
        cleanup();
      }
    },
    resubscribe: () => {
      for (const entry of subscriptions.values()) subscribe(entry);
    },
    cleanup: () => cleanup(),
  };
  const cleanup = () => {
    if (disposed) return;
    disposed = true;
    for (const { stop } of subscriptions.values()) if (stop) owner.read(stop);
    subscriptions.clear();
    port.removeEventListener('message', onMessage);
    port.close();
    owner.remove(client);
  };
  const onMessage = (event: MessageEvent<Request>) => {
    const data = event.data;
    if (disposed || !data || typeof data !== 'object') return;
    client.lastSeen = Date.now();
    if (data.op === 'hello') {
      client.observations = data.observations === true;
      owner.greet(client);
    } else if (data.op === 'dispose') cleanup();
    else if (data.op === 'ping') client.send({ op: 'pong' });
    else if (client.ready && data.op === 'snapshot') owner.seed(client);
    else if (data.op === 'book' || data.op === 'candle') {
      if (typeof data.symbol !== 'string') return;
      const key = data.op === 'book' ? `book:${data.symbol}` : `candle:${data.symbol}:${data.interval}`;
      const existing = subscriptions.get(key);
      if (!data.subscribe) {
        if (existing?.stop) owner.read(existing.stop);
        subscriptions.delete(key);
        return;
      }
      if (existing) return;
      const entry = { request: data };
      subscriptions.set(key, entry);
      subscribe(entry);
    }
  };
  owner.clients.add(client);
  port.addEventListener('message', onMessage);
  port.start();
  return cleanup;
};
