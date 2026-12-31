import { expect, it, vi } from 'vitest';

import { displayPriceStep } from '../../../packages/cli-core/src/utils/marketPrecision';
import { evaluate, sourceFunction } from './deferred-test.fixture';

it('shows buffered messages while a chart is waiting for its first candle', async () => {
  let render: (() => void) | undefined;
  const rendered: string[] = [];
  const scope = {
    session: { currentSymbol: 'BTCUSDT' },
    isMonitorMode: false,
    chartCandles: [],
    chartUnsubscribe: null,
    stopMonitorFn: null,
    chartSymbol: '',
    chartTimeframe: '',
    chartLimit: 0,
    DIM: '', RESET: '',
    displayPriceStep,
    formatWatchMessages: () => 'venue warning while waiting',
    setInterval: (fn: () => void) => { render = fn; return 1; },
    WatchMode: class {
      isActive = true;
      exitMessage = 'Press Escape to exit';
      enter() {}
      render(text: string) { rendered.push(text); }
    },
  };
  const exchange = {
    fetchOHLCV: async () => [],
    store: { markets: [] },
    listenOHLCV: () => () => {},
  };
  const start = evaluate<(exchange: unknown, rl: unknown, symbol: string, timeframe: string, limit: number) => Promise<void>>(
    `${sourceFunction('repl.ts', 'startWatchChart')}\nstartWatchChart;`, scope,
  );
  await start(exchange, { pause: vi.fn() }, 'BTCUSDT', '1m', 50);
  render?.();
  expect(rendered.length).toBeGreaterThan(0);
  expect(rendered.at(-1)).toContain('venue warning while waiting');
  expect(rendered.at(-1)).toContain('Waiting for candles');
  expect(rendered.at(-1)).toContain('Press Escape to exit');
});
