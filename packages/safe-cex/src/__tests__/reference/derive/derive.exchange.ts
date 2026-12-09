import type { AxiosInstance } from 'axios';
import type {
  Candle,
  ExchangeName,
  ExchangeOptions,
  ExecutionsOptions,
  IncomeHistoryOptions,
  OHLCVOptions,
  Order,
  OrderBook,
  OrderHistoryOptions,
  PlaceOrderOpts,
} from '../../../types';

import { BaseExchange } from '../../../exchanges/base';
import { FrameStore } from '../../../store/frameStore';
import { applyReferenceFixture } from '../../cutover/referenceFixture';
import { DeriveAccount } from './derive.account';
import { createPrivateAPI, createPublicAPI, deriveCall } from './derive.api';
import { DeriveHistory } from './derive.history';
import {
  deriveNumber,
  emptyDeriveTicker,
  mapDeriveCandle,
  mapDeriveMarket,
  mapDeriveTicker,
} from './derive.public';
import { DeriveTrading } from './derive.trading';
import {
  DERIVE_CANDLE_PERIODS,
  DERIVE_CANDLE_POLL_MS,
  DeriveCandle,
  DeriveInstrument,
  DeriveInstrumentPage,
  DeriveSlimTicker,
} from './derive.types';
import { DerivePrivateWebSocket } from './derive.ws-private';
import { DeriveWebSocket } from './derive.ws-public';

const UNSUPPORTED = 'Derive does not support this operation yet';

type CandlePoll = { listeners: Set<(candle: Candle) => void>; last?: Candle; timer?: ReturnType<typeof setTimeout> };

const sameCandle = (a: Candle, b: Candle) =>
  a.timestamp === b.timestamp &&
  a.open === b.open &&
  a.high === b.high &&
  a.low === b.low &&
  a.close === b.close &&
  a.volume === b.volume;

export class DeriveExchange extends BaseExchange {
  publicXhr: AxiosInstance;
  privateXhr: AxiosInstance;
  socket: DeriveWebSocket;
  privateSocket: DerivePrivateWebSocket;
  account: DeriveAccount;
  trading: DeriveTrading;
  history: DeriveHistory;
  /** Signing data by instrument name, and each symbol's `(minp, maxp)` order price band. */
  readonly instruments = new Map<string, DeriveInstrument>();
  readonly bounds = new Map<string, [number, number]>();
  private readonly candlePolls = new Map<string, CandlePoll>();

  constructor(exchangeName: ExchangeName, opts: ExchangeOptions, store: FrameStore) {
    super(exchangeName, opts, store);
    this.publicXhr = createPublicAPI(opts, this);
    this.socket = new DeriveWebSocket(this);
    this.publicWebsocket = this.socket;
    this.privateSocket = new DerivePrivateWebSocket(this);
    this.privateXhr = createPrivateAPI(opts, this);
    const subaccountId = opts.subaccount?.trim() ? Number(opts.subaccount) : undefined;
    this.account = new DeriveAccount({
      store,
      xhr: this.privateXhr,
      wallet: opts.applicationId ?? '',
      subaccountId,
      marketById: (id) => this.store.markets.find((m) => m.id === id),
      emitFill: (fill) => this.emitter.emit('fill', fill),
      reportError: (error) => this.emitAndLogError(error),
      disposed: () => this.isDisposed,
    });
    this.trading = new DeriveTrading({
      store,
      xhr: this.privateXhr,
      wallet: opts.applicationId ?? '',
      secret: opts.secret ?? '',
      testnet: Boolean(opts.testnet),
      subaccountId: () => this.account.subaccountId,
      instrument: (id) => this.instruments.get(id),
      bounds: (symbol) => this.bounds.get(symbol),
      snapshot: () => this.account.snapshot(),
    });
    this.history = new DeriveHistory({
      store,
      xhr: this.privateXhr,
      subaccountId: () => this.account.subaccountId,
    });
  }

  /** Updates a symbol's held band from whichever bound the ticker row carries. */
  recordBounds = (symbol: string, row: DeriveSlimTicker) => {
    const band = this.bounds.get(symbol) ?? [0, 0];
    const min = deriveNumber(row.minp);
    const max = deriveNumber(row.maxp);
    if (min !== undefined && min > 0) band[0] = min;
    if (max !== undefined && max > 0) band[1] = max;
    this.bounds.set(symbol, band);
  };

  start = async (): Promise<void> => {
    const external = await this.initExternalPublicData();
    if (!external) {
      const markets = await this.fetchMarkets();
      if (this.isDisposed) return;
      applyReferenceFixture(
        this.store,
        { markets, loaded: { markets: true } },
        markets.map((row) => row.symbol),
      );
      const tickers = await this.fetchTickers();
      if (this.isDisposed) return;
      applyReferenceFixture(
        this.store,
        { tickers, loaded: { tickers: true } },
        this.store.markets.map((row) => row.symbol),
      );
      this.socket.connectAndSubscribe();
    }
    if (!this.options.publicDataOnly) {
      await this.account.start();
      if (!this.isDisposed) this.privateSocket.connectAndSubscribe();
      return;
    }
    applyReferenceFixture(
      this.store,
      {
        orders: [],
        positions: [],
        balance: { free: 0, used: 0, total: 0, upnl: 0 },
        loaded: { orders: true, positions: true, balance: true },
      },
      this.store.markets.map((row) => row.symbol),
    );
  };

  fetchMarkets = async () => {
    const rows = [];
    for (let page = 1; ; page += 1) {
      const result = await deriveCall<DeriveInstrumentPage>(this.publicXhr, 'public/get_all_instruments', {
        instrument_type: 'perp',
        expired: false,
        page,
        page_size: 1000,
      });
      if (!Array.isArray(result.instruments)) throw new Error('Invalid Derive instruments');
      rows.push(...result.instruments);
      if (page >= (result.pagination?.num_pages ?? 1)) break;
    }
    const markets = rows.flatMap((row) => {
      const market = mapDeriveMarket(row);
      if (market) this.instruments.set(market.id, row);
      return market ? [market] : [];
    });
    if (
      !markets.length ||
      new Set(markets.map((m) => m.id)).size !== markets.length ||
      new Set(markets.map((m) => m.symbol)).size !== markets.length
    )
      throw new Error('Invalid or duplicate Derive market identities');
    return markets;
  };

  fetchTickers = async () => {
    const result = await deriveCall<{ tickers: Record<string, DeriveSlimTicker> }>(
      this.publicXhr,
      'public/get_tickers',
      { instrument_type: 'perp' },
    );
    return this.store.markets.map((market) => {
      const row = result.tickers?.[market.id];
      if (row) this.recordBounds(market.symbol, row);
      return row ? mapDeriveTicker(emptyDeriveTicker(market), row) : emptyDeriveTicker(market);
    });
  };

  private candles = async (id: string, period: number, start: number, end: number): Promise<Candle[]> => {
    const rows = await deriveCall<DeriveCandle[]>(this.publicXhr, 'public/get_tradingview_chart_data', {
      instrument_name: id,
      start_timestamp: Math.floor(start),
      end_timestamp: Math.floor(end),
      period: String(period),
    });
    if (!Array.isArray(rows)) throw new Error('Invalid Derive candle response');
    return rows.map(mapDeriveCandle).sort((a, b) => a.timestamp - b.timestamp);
  };

  fetchOHLCV = async (opts: OHLCVOptions): Promise<Candle[]> => {
    const market = this.store.marketsBySymbol[opts.symbol];
    if (!market) return this.rejectPreflight('Market not found');
    const period = DERIVE_CANDLE_PERIODS[opts.interval];
    if (!period) return this.rejectPreflight('Unsupported candle interval');
    const to = opts.to ?? Math.floor(Date.now() / 1000);
    const from = opts.from ?? to - period * Math.min(opts.limit ?? 500, 1000);
    if (!Number.isFinite(from) || !Number.isFinite(to) || from < 0 || from > to)
      return this.rejectPreflight('Invalid candle time range');
    return this.candles(market.id, period, from, to);
  };

  listenOrderBook = (symbol: string, callback: (book: OrderBook) => void) =>
    this.externalPublicDataProvider
      ? this.externalPublicDataProvider.subscribeOrderbook(symbol, callback)
      : this.socket.listenOrderBook(symbol, callback);

  listenOHLCV = (opts: OHLCVOptions, callback: (candle: Candle) => void) => {
    if (this.externalPublicDataProvider) return this.externalPublicDataProvider.subscribeCandle(opts, callback);
    const market = this.store.marketsBySymbol[opts.symbol];
    const period = DERIVE_CANDLE_PERIODS[opts.interval];
    if (!market || !period) return () => {};
    const key = `${opts.symbol}|${opts.interval}`;
    let poll = this.candlePolls.get(key);
    if (!poll) {
      const state: CandlePoll = { listeners: new Set() };
      poll = state;
      this.candlePolls.set(key, state);
      const tick = async () => {
        state.timer = undefined;
        if (this.isDisposed || this.candlePolls.get(key) !== state) return;
        try {
          const now = Math.floor(Date.now() / 1000);
          const rows = await this.candles(market.id, period, now - 2 * period, now);
          if (this.candlePolls.get(key) !== state) return;
          const fresh = state.last
            ? rows.filter(
                (row) =>
                  row.timestamp > state.last!.timestamp ||
                  (row.timestamp === state.last!.timestamp && !sameCandle(row, state.last!)),
              )
            : rows.slice(-1);
          for (const row of fresh) {
            state.last = row;
            for (const listener of state.listeners) listener(row);
          }
        } catch (error) {
          this.emitAndLogError(String(error));
        }
        if (!this.isDisposed && this.candlePolls.get(key) === state)
          state.timer = setTimeout(tick, DERIVE_CANDLE_POLL_MS);
      };
      void tick();
    }
    poll.listeners.add(callback);
    const owned = poll;
    return () => {
      owned.listeners.delete(callback);
      if (owned.listeners.size === 0 && this.candlePolls.get(key) === owned) {
        if (owned.timer) clearTimeout(owned.timer);
        this.candlePolls.delete(key);
      }
    };
  };

  fetchOrders = async () => {
    await this.account.snapshot();
    return this.store.orders;
  };
  fetchPositions = async () => {
    await this.account.snapshot();
    return this.store.positions;
  };
  fetchBalance = async () => {
    await this.account.snapshot();
    return this.store.balance;
  };
  placeOrder = (opts: PlaceOrderOpts) => this.trading.placeOrders([opts]);
  placeOrders = (orders: PlaceOrderOpts[]) => this.trading.placeOrders(orders);
  cancelOrders = (orders: Order[]) => this.trading.cancelOrders(orders);
  cancelSymbolOrders = (symbol: string) => this.trading.cancelSymbolOrders(symbol);
  updateOrder = (opts: { order: Order; update: { price?: number; amount?: number } }) =>
    this.trading.updateOrder(opts);
  fetchHistoricalFills = (opts: ExecutionsOptions) => this.history.fetchHistoricalFills(opts);
  fetchHistoricalOrders = (opts?: OrderHistoryOptions) => this.history.fetchHistoricalOrders(opts);
  fetchIncomeHistory = (opts?: IncomeHistoryOptions) => this.history.fetchIncomeHistory(opts);
  setLeverage = () => this.rejectPreflight(UNSUPPORTED);
  changeMarginType = () => this.rejectPreflight(UNSUPPORTED);
  changePositionMode = () => this.rejectPreflight(UNSUPPORTED);

  dispose() {
    this.account.dispose();
    this.privateSocket.dispose();
    for (const poll of this.candlePolls.values()) if (poll.timer) clearTimeout(poll.timer);
    this.candlePolls.clear();
    super.dispose();
  }
}
