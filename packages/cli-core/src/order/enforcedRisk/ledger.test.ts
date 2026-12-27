import type { ExchangeLike } from '../../types';
import type { Market, OrderFillEvent, Position } from '@tealstreet/safe-cex/src/types';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { OrderSide } from '@tealstreet/safe-cex/src/types';
import { noteCliFill, onCliCountsProven, resetCliLedgers, trackCliExchange, unprovenCliFills } from './ledger';

vi.mock('./policy', () => ({
  EMPTY_RESERVATIONS: { sends: [], journals: [] },
  isWorkingOpeningRow: () => false,
  legPositions: (positions: readonly Position[]) => {
    const net = positions.reduce((sum, p) => sum + p.contracts, 0);
    return { hedged: false, legs: { net, long: net, short: 0 } };
  },
  reservationOp: () => ({ sends: [], journals: [] }),
}));

const ACCOUNT = 'main';
const MARKET = { symbol: 'BTCUSDT', contractSize: 1, isInverse: false } as Market;

let contracts: number;
let readPositions: ReturnType<typeof vi.fn>;
let exchange: ExchangeLike;

const buyFills = (amount: number) =>
  noteCliFill(ACCOUNT, exchange, {
    symbol: MARKET.symbol,
    side: OrderSide.Buy,
    price: 60_000,
    amount,
    orderId: 'v1',
  } as unknown as OrderFillEvent);
const unproven = () => unprovenCliFills(ACCOUNT, exchange);

beforeEach(() => {
  vi.useFakeTimers();
  contracts = 1;
  readPositions = vi.fn(async () => ({ open: [], skipped: [] }));
  exchange = {
    name: 'binance',
    capabilities: { freshPositions: true },
    refreshAccountOrders: vi.fn(async () => undefined),
    readPositions,
    store: {
      markets: [MARKET],
      orders: [],
      loaded: { positions: true, positionsComplete: true },
      get positions() {
        return [{ symbol: MARKET.symbol, contracts }];
      },
    },
  } as unknown as ExchangeLike;
  trackCliExchange(ACCOUNT, exchange);
});

afterEach(() => {
  onCliCountsProven(undefined);
  resetCliLedgers();
  vi.useRealTimers();
});

describe('fills the position is not yet seen to hold (TEAL-1150)', () => {
  it('ends when the position moves by all of them, and not by part', () => {
    buyFills(1);
    buyFills(2);
    expect(unproven()).toEqual(['BTCUSDT']);
    contracts = 2;
    expect(unproven()).toEqual(['BTCUSDT']);
    contracts = 4;
    expect(unproven()).toEqual([]);
  });

  it('ends when the side closes', () => {
    buyFills(1);
    contracts = 0;
    expect(unproven()).toEqual([]);
  });

  it('a fill heard after its frame waits for a read asked for after it, then tells the maintainer', async () => {
    const proven = vi.fn();
    onCliCountsProven(proven);
    buyFills(1);
    await vi.advanceTimersByTimeAsync(1_400);
    expect(unproven()).toEqual(['BTCUSDT']);
    await vi.advanceTimersByTimeAsync(200);
    expect(readPositions).toHaveBeenCalledTimes(1);
    expect(unproven()).toEqual([]);
    expect(proven).toHaveBeenCalledWith(ACCOUNT);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(readPositions).toHaveBeenCalledTimes(1);
  });

  it('a fill heard while the read runs is not proven by it', async () => {
    let answer: (() => void) | undefined;
    readPositions.mockImplementationOnce(
      () => new Promise((resolve) => (answer = () => resolve({ open: [], skipped: [] }))),
    );
    buyFills(1);
    await vi.advanceTimersByTimeAsync(1_600);
    buyFills(1);
    answer?.();
    await vi.advanceTimersByTimeAsync(0);
    expect(unproven()).toEqual(['BTCUSDT']);
    await vi.advanceTimersByTimeAsync(5_000);
    expect(unproven()).toEqual([]);
  });

  it.each([
    ['could not keep the symbol', { open: [], skipped: ['BTCUSDT'] }],
    ['was unreadable', { open: [] }],
    ['has an unreadable row', { open: [{ symbol: 'BTCUSDT' }], skipped: [] }],
  ])('a read that %s proves nothing', async (_, list) => {
    readPositions.mockResolvedValue(list);
    buyFills(1);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(readPositions.mock.calls.length).toBeGreaterThan(3);
    expect(unproven()).toEqual(['BTCUSDT']);
    readPositions.mockResolvedValue({ open: [], skipped: [] });
    await vi.advanceTimersByTimeAsync(60_000);
    expect(unproven()).toEqual([]);
  });

  it('time alone and a failed read prove nothing', async () => {
    readPositions.mockRejectedValue(new Error('down'));
    buyFills(1);
    await vi.advanceTimersByTimeAsync(300_000);
    expect(readPositions.mock.calls.length).toBeGreaterThan(3);
    expect(unproven()).toEqual(['BTCUSDT']);
  });
});
