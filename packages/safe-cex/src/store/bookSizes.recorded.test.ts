// The coin and dollar sizes on a book must equal what readers worked out for themselves until now
// (utils/sizing.ts), on the exchanges' own recorded books (TEAL-1400).
import type { FixtureLevel } from '../__tests__/cutover/bookFrameFixture';

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { gunzipSync } from 'node:zlib';

import { describe, expect, it } from 'vitest';

import { roundToDefaultPrecision } from '@tealstreet/math/src/roundToDefaultPrecision';
import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import { bookDeltaFrame, bookMarket, bookSnapshotFrame } from '../__tests__/cutover/bookFrameFixture';
import { withBookSizes } from '../utils/bookSizes';
import { convertFromNativeSizeToBase, convertFromNativeSizeToQuote } from '../utils/sizing';
import { FrameStore } from './frameStore';

type Json = any;
type Rows = readonly Json[];
interface Recording {
  tape: string;
  symbol: string;
  isInverse?: boolean;
  /** The contract size in the exchange's own recorded market list; absent where it publishes none. */
  contractSize?: { url: string; read: (body: Json) => unknown };
  /** The first recorded message that holds a full book. */
  book: { find: string[]; read: (message: Json) => { bids: Rows; asks: Rows } };
}

/** Price, amount, coins and dollars at the best bid, worked out from the recordings outside this code. */
const BEST_BIDS: Record<string, [price: number, amount: number, coins: number, dollars: number]> = {
  'OKX linear': [2396.35, 1503.09, 150.309, 360192.9721],
  'OKX inverse': [81973.5, 744.9, 0.908708302, 74490],
  'OKX EU X-Perp': [2412.11, 1345, 1.345, 3244.2879],
  MEXC: [2402.25, 27500, 275, 660618.75],
  'KuCoin futures': [2411.87, 1115, 11.15, 26892.3505],
  BloFin: [2400.66, 13616, 136.16, 326873.8656],
  Bitrue: [81830.1, 52729, 5.2729, 431481.9343],
  'Binance COIN-M (inverse)': [81634.8, 5784, 7.085213659, 578400],
  'Bybit inverse (no contract size)': [81876, 8488, 0.103668963, 8488],
  'Kraken futures (contract size 1)': [2387.4, 0.391, 0.391, 933.4734],
  'Binance Spot': [81591.98, 5.81037, 5.81037, 474079.5928],
};

const okx = (
  tape: string,
  instId: string,
  list: string,
): Pick<Recording, 'tape' | 'symbol' | 'contractSize' | 'book'> => ({
  tape,
  symbol: instId,
  contractSize: { url: list, read: (body) => body.data.find((row: Json) => row.instId === instId).ctVal },
  book: {
    find: ['"channel":"books"', `"instId":"${instId}"`, '"action":"snapshot"'],
    read: (message) => message.data[0],
  },
});

const RECORDINGS: Record<string, Recording> = {
  'OKX linear': {
    ...okx('okx', 'ETH-USDT-SWAP', '/public/instruments?instType=SWAP'),
  },
  'OKX inverse': {
    ...okx('okx-inverse', 'BTC-USD-SWAP', '/public/instruments?instType=SWAP'),
    isInverse: true,
  },
  'OKX EU X-Perp': {
    ...okx('okxeu-xperp', 'ETH-USD_UM_XPERP-310404', '/public/instruments?instType=FUTURES'),
  },
  MEXC: {
    tape: 'mexc',
    symbol: 'ETH_USDT',
    contractSize: {
      url: '/contract/detail',
      read: (body) => body.data.find((row: Json) => row.symbol === 'ETH_USDT').contractSize,
    },
    book: { find: ['/contract/depth/ETH_USDT'], read: (body) => body.data },
  },
  'KuCoin futures': {
    tape: 'kucoin',
    symbol: 'ETHUSDTM',
    contractSize: {
      url: '/contracts/active',
      read: (body) => body.data.find((row: Json) => row.symbol === 'ETHUSDTM').multiplier,
    },
    book: { find: ['/level2/snapshot?symbol=ETHUSDTM'], read: (body) => body.data },
  },
  BloFin: {
    tape: 'blofin',
    symbol: 'ETH-USDT',
    contractSize: {
      url: '/market/instruments',
      read: (body) => body.data.find((row: Json) => row.instId === 'ETH-USDT').contractValue,
    },
    book: {
      find: ['"channel":"books"', '"instId":"ETH-USDT"', '"action":"snapshot"'],
      read: (message) => message.data,
    },
  },
  Bitrue: {
    tape: 'bitrue',
    symbol: 'E-BTC-USDT',
    contractSize: {
      url: '/fapi/v1/contracts',
      read: (body) => body.find((row: Json) => row.symbol === 'E-BTC-USDT').multiplier,
    },
    book: {
      find: ['market_e_btcusdt_depth_step0', '"buys"'],
      read: ({ tick }) => ({ bids: tick.buys, asks: tick.asks }),
    },
  },
  'Binance COIN-M (inverse)': {
    tape: 'binanceinverse',
    symbol: 'BTCUSD_PERP',
    isInverse: true,
    contractSize: {
      url: '/dapi/v1/exchangeInfo',
      read: (body) => body.symbols.find((row: Json) => row.symbol === 'BTCUSD_PERP').contractSize,
    },
    book: { find: ['/dapi/v1/depth?symbol=BTCUSD_PERP'], read: (body) => body },
  },
  'Bybit inverse (no contract size)': {
    tape: 'bybitinverse',
    symbol: 'BTCUSD',
    isInverse: true,
    book: {
      find: ['"topic":"orderbook.1000.BTCUSD"', '"type":"snapshot"'],
      read: ({ data }) => ({ bids: data.b, asks: data.a }),
    },
  },
  'Kraken futures (contract size 1)': {
    tape: 'kraken',
    symbol: 'PF_ETHUSD',
    contractSize: {
      url: '/api/v3/instruments',
      read: (body) => body.instruments.find((row: Json) => row.symbol === 'PF_ETHUSD').contractSize,
    },
    book: {
      find: ['"feed":"book_snapshot"', '"product_id":"PF_ETHUSD"'],
      read: ({ bids, asks }) => {
        const pairs = (rows: Rows) => rows.map(({ price, qty }) => [price, qty]);
        return { bids: pairs(bids), asks: pairs(asks) };
      },
    },
  },
  'Binance Spot': {
    tape: 'binancespot',
    symbol: 'BTCUSDT',
    book: { find: ['/api/v3/depth?symbol=BTCUSDT'], read: (body) => body },
  },
};

const readTape = (tape: string): string[] =>
  gunzipSync(readFileSync(resolve(__dirname, `../../../../sdk-rs/harness/fixtures/${tape}-public.jsonl.gz`)))
    .toString('utf8')
    .split('\n');

/** The first record whose URL or text holds every part, as the exchange's own message. */
const findMessage = (lines: string[], parts: string[]): Json => {
  for (const line of lines) {
    // Text is JSON inside JSON, so a quote is escaped there and plain in a URL.
    if (!parts.every((part) => line.includes(JSON.stringify(part).slice(1, -1)))) continue;
    const record = JSON.parse(line);
    const message = record.text ?? record.body;
    return typeof message === 'string' ? JSON.parse(message) : message;
  }
  throw new Error(`No recorded message holds ${parts.join(' and ')}`);
};

const side = (rows: Rows, direction: 1 | -1): FixtureLevel[] =>
  rows
    .map((row): FixtureLevel => [Number(row[0]), Number(row[1])])
    .filter(([, amount]) => amount > 0)
    .sort((a, b) => (a[0] - b[0]) * direction);

describe('book sizes on recorded books', () => {
  it.each(Object.entries(RECORDINGS))('%s: the attached sizes equal the old conversion', (name, recording) => {
    const lines = readTape(recording.tape);
    const published = recording.contractSize && findMessage(lines, [recording.contractSize.url]);
    const contractSize = published && Number(recording.contractSize!.read(published));
    const recorded = recording.book.read(findMessage(lines, recording.book.find));
    const bids = side(recorded.bids, -1);
    const asks = side(recorded.asks, 1);
    expect(Math.min(bids.length, asks.length)).toBeGreaterThanOrEqual(5);

    const market = bookMarket(recording.symbol, contractSize, recording.isInverse);
    const store = new FrameStore();
    const read = (buffer: ArrayBuffer, snapshot: boolean) => {
      const frame = new Frame(buffer);
      store.ingest(frame, { snapshot });
      return store.books(frame)[0].orderbook;
    };
    const check = (book: ReturnType<typeof read>) => {
      for (const { price, amount, amountBase, amountQuote } of [...book.bids, ...book.asks]) {
        expect(roundToDefaultPrecision(amountBase)).toBe(convertFromNativeSizeToBase(amount, market, price));
        expect(roundToDefaultPrecision(amountQuote)).toBe(convertFromNativeSizeToQuote(amount, market, price));
      }
    };

    const snapshot = read(bookSnapshotFrame(market, bids, asks), true);
    check(snapshot);
    // A queried book is sized by utils/bookSizes.ts instead; both must give the same numbers.
    const unsized = (levels: typeof snapshot.bids) =>
      levels.map(({ amountBase: _base, amountQuote: _quote, ...level }) => level);
    expect(withBookSizes({ bids: unsized(snapshot.bids), asks: unsized(snapshot.asks) }, market)).toEqual(snapshot);
    // `amount` stays exactly what the exchange sent.
    expect(snapshot.bids.map(({ price, amount }) => [price, amount])).toEqual(bids);
    expect(snapshot.asks.map(({ price, amount }) => [price, amount])).toEqual(asks);
    const [best] = snapshot.bids;
    const [price, amount, coins, dollars] = BEST_BIDS[name];
    expect([best.price, best.amount]).toEqual([price, amount]);
    expect(best.amountBase).toBeCloseTo(coins, 6);
    expect(best.amountQuote).toBeCloseTo(dollars, 2);

    // A changed level, a removed one and the untouched rest, on the next update.
    const next = read(bookDeltaFrame(market, [[bids[0][0], bids[1][1]]], [[asks[0][0], 0]]), false);
    check(next);
    expect(next.bids[0].amount).toBe(bids[1][1]);
    expect(next.asks).toHaveLength(asks.length - 1);
  });
});
