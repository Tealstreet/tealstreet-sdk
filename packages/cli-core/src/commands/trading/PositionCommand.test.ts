import { expect, it, vi } from 'vitest';

import { PositionSide, type Market, type Position } from '@tealstreet/safe-cex/src/types';
import type { CLIPlatformAdapter, ExchangeLike } from '../../types';
import { PositionCommand } from './PositionCommand';

it('p shows an OKX DOGE position in base units', async () => {
  const market = { id: 'DOGEUSDT', symbol: 'DOGEUSDT', base: 'DOGE', precision: { amount: 0.01, price: 0.00001 }, contractSize: 1000 };
  const position = {
    symbol: 'DOGEUSDT',
    side: PositionSide.Long,
    contracts: 240,
    entryPrice: 0.1,
    notional: 24,
    unrealizedPnl: 0,
  };
  const store = { markets: [market as Market], positions: [position as Position], orders: [] };
  const print = vi.fn();
  const adapter = { print } as unknown as CLIPlatformAdapter;
  const exchange = { store } as ExchangeLike;
  await new PositionCommand().execute({ raw: 'p', args: { _: ['p'] }, symbol: 'DOGEUSDT', exchange, adapter });

  expect(print.mock.calls.flat(2).join('\n')).toContain('Size:   240 (');
});

it('a bare base prefers the held market, a written quote never takes another quote (TEAL-582)', async () => {
  const listed = (symbol: string, quote: string) => ({ id: symbol, symbol, base: 'BTC', quote, active: true, precision: { amount: 0.001, price: 0.1 } });
  const position = { symbol: 'BTCPERP', side: PositionSide.Long, contracts: 1, entryPrice: 60_000, notional: 60_000, unrealizedPnl: 0 };
  const store = { markets: [listed('BTCUSDT', 'USDT'), listed('BTCPERP', 'USDC')] as Market[], positions: [position as Position], orders: [] };
  const exchange = { name: 'bybit', store } as ExchangeLike;
  const shown = async (typed: string) => {
    const print = vi.fn();
    const printInfo = vi.fn();
    const adapter = { print, printInfo } as unknown as CLIPlatformAdapter;
    await new PositionCommand().execute({ raw: `p ${typed}`, args: { _: ['p', typed] }, symbol: 'ETHUSDT', exchange, adapter });
    return [...print.mock.calls, ...printInfo.mock.calls].flat(2).join('\n');
  };
  expect(await shown('btc')).toContain('BTCPERP  LONG');
  expect(await shown('BTCUSDT')).toContain('No open position for BTCUSDT');
});

it('p shows a cheap coin with its digits before its market has loaded', async () => {
  const position = { symbol: 'XUSDT', side: PositionSide.Long, contracts: 5, entryPrice: 0.00001234, notional: 1, unrealizedPnl: 0 };
  const store = { markets: [], positions: [position as unknown as Position], tickers: [{ symbol: 'XUSDT', mark: 0.0000125 }], orders: [] };
  const print = vi.fn();
  const adapter = { print } as unknown as CLIPlatformAdapter;
  const exchange = { store } as unknown as ExchangeLike;
  await new PositionCommand().execute({ raw: 'p', args: { _: ['p'] }, symbol: 'XUSDT', exchange, adapter });
  expect(print.mock.calls.flat(2).join('\n')).toContain('Entry:  $0.00001234 → $0.00001250');
});
