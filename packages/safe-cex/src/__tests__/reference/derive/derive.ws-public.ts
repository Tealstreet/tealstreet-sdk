import type { OrderBook } from '../../../types';
import type { DeriveExchange } from './derive.exchange';
import type { DeriveBookSnapshot, DeriveSlimTicker } from './derive.types';

import { BaseWebSocket } from '../../../exchanges/base.ws';
import { calcOrderBookTotal, sortOrderBook } from '../../../utils/orderbook';
import { applyReferenceFixture } from '../../cutover/referenceFixture';
import { deriveNumber, mapDeriveTicker } from './derive.public';
import { DERIVE_MAINNET_WS_URL, DERIVE_TESTNET_WS_URL } from './derive.types';

const HEARTBEAT_MS = 30_000;
const bookChannel = (id: string) => `orderbook.${id}.1.100`;

export class DeriveWebSocket extends BaseWebSocket<DeriveExchange> {
  private heartbeat?: ReturnType<typeof setTimeout>;
  private nextId = 1;
  private readonly bookListeners = new Map<string, Set<(book: OrderBook) => void>>();
  private readonly publishIds = new Map<string, number>();

  connectAndSubscribe = () => {
    if (this.isDisposed) return;
    const socket = this.createWebsocket(this.parent.options.testnet ? DERIVE_TESTNET_WS_URL : DERIVE_MAINNET_WS_URL);
    this.ws = socket;
    socket.addEventListener('open', () => {
      if (this.ws === socket) this.opened();
    });
    socket.addEventListener('message', (event: MessageEvent) => {
      if (this.ws === socket) this.onMessage(event);
    });
    socket.addEventListener('close', (event: unknown) => {
      if (this.ws !== socket) return;
      this.stopHeartbeat();
      this.publishIds.clear();
      for (const listeners of this.bookListeners.values())
        for (const listener of listeners) listener({ bids: [], asks: [] });
      this.onClose(event);
    });
  };

  private opened = () => {
    if (this.isDisposed) return;
    this.nextId = 1;
    this.trackLastReceived();
    const tickers = this.store.markets.map((market) => `ticker_slim.${market.id}.1000`);
    if (tickers.length) this.sendChannels('subscribe', tickers);
    for (const symbol of this.bookListeners.keys()) {
      const market = this.store.marketsBySymbol[symbol];
      if (market) this.sendChannels('subscribe', [bookChannel(market.id)]);
    }
    this.startHeartbeat();
  };

  private sendChannels(method: 'subscribe' | 'unsubscribe', channels: string[]) {
    if (!this.isConnected) return;
    this.ws?.send(JSON.stringify({ id: this.nextId++, method, params: { channels } }));
  }

  private stopHeartbeat() {
    if (this.heartbeat) clearTimeout(this.heartbeat);
    this.heartbeat = undefined;
  }
  private startHeartbeat() {
    this.stopHeartbeat();
    this.heartbeat = setTimeout(() => {
      if (this.isDisposed || !this.isConnected) return;
      this.ping();
      this.startHeartbeat();
    }, HEARTBEAT_MS);
  }
  ping = () => {
    if (this.isConnected) this.ws?.send('ping');
  };

  onMessage = (event: MessageEvent) => {
    if (this.isDisposed) return;
    this.trackLastReceived();
    const text = String(event.data);
    if (text === 'pong') return;
    try {
      const frame = JSON.parse(text);
      if (frame.error) {
        this.parent.emitAndLogError(`Derive socket error ${frame.error.code}: ${frame.error.message}`);
        return;
      }
      if (frame.method !== 'subscription') return;
      const { channel, data } = frame.params as { channel: string; data: unknown };
      if (channel.startsWith('ticker_slim.')) this.onTicker(data as { instrument_ticker: DeriveSlimTicker }, channel);
      else if (channel.startsWith('orderbook.')) this.onBook(data as DeriveBookSnapshot);
    } catch (error) {
      this.parent.emitAndLogError(String(error));
    }
  };

  private onTicker(data: { instrument_ticker: DeriveSlimTicker }, channel: string) {
    const id = channel.slice('ticker_slim.'.length, channel.lastIndexOf('.'));
    const ticker = this.store.tickers.find((row) => row.id === id);
    if (!ticker) return;
    const next = mapDeriveTicker(ticker, data.instrument_ticker);
    this.parent.recordBounds(ticker.symbol, data.instrument_ticker);
    applyReferenceFixture(
      this.store,
      { tickers: this.store.tickers.map((row) => (row.id === id ? next : row)) },
      this.store.markets.map((row) => row.symbol),
    );
  }

  private onBook(data: DeriveBookSnapshot) {
    const market = this.store.markets.find((row) => row.id === data.instrument_name);
    if (!market || !this.bookListeners.has(market.symbol)) return;
    if (data.publish_id <= (this.publishIds.get(market.symbol) ?? -1)) return;
    const levels = (rows: Array<[string, string]>) =>
      rows.flatMap(([price, amount]) => {
        const p = deriveNumber(price) ?? 0;
        const a = deriveNumber(amount) ?? 0;
        return p > 0 && a > 0 ? [{ price: p, amount: a, total: 0 }] : [];
      });
    const book = { bids: levels(data.bids), asks: levels(data.asks) };
    sortOrderBook(book);
    calcOrderBookTotal(book);
    this.publishIds.set(market.symbol, data.publish_id);
    for (const listener of this.bookListeners.get(market.symbol) ?? []) listener(book);
  }

  listenOrderBook = (symbol: string, callback: (book: OrderBook) => void) => {
    const market = this.store.marketsBySymbol[symbol];
    if (!market) return () => {};
    let listeners = this.bookListeners.get(symbol);
    if (!listeners) {
      listeners = new Set();
      this.bookListeners.set(symbol, listeners);
      this.sendChannels('subscribe', [bookChannel(market.id)]);
    }
    listeners.add(callback);
    return () => {
      listeners?.delete(callback);
      if (listeners?.size === 0) {
        this.bookListeners.delete(symbol);
        this.publishIds.delete(symbol);
        this.sendChannels('unsubscribe', [bookChannel(market.id)]);
      }
    };
  };

  dispose() {
    this.stopHeartbeat();
    this.bookListeners.clear();
    this.publishIds.clear();
    super.dispose();
  }
}
