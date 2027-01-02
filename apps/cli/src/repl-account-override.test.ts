import { EventEmitter } from 'node:events';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { afterAll, beforeAll, beforeEach, expect, it, vi } from 'vitest';

import { OrderSide, type OrderFillEvent } from '../../../packages/safe-cex/src/types';
import type { AdapterContext } from './listener/adapter-context';

const root = mkdtempSync(join(tmpdir(), 'cli-account-override-'));
vi.stubEnv('TEALSTREET_CONFIG_DIR', root);
vi.stubEnv('TEALSTREET_CONFIG_FILE', join(root, 'config.json'));

const { countedFills, opened, openedInside, start, terminal } = vi.hoisted(() => ({
  countedFills: vi.fn(),
  opened: [] as { name: string; emitter: { emit: (event: string, ...args: unknown[]) => unknown } }[],
  openedInside: [] as unknown[],
  start: { run: async () => {} },
  terminal: vi.fn(),
}));
vi.mock('./logger', () => ({
  logger: { info: vi.fn(), warn: vi.fn(), error: vi.fn() },
  originalConsoleLog: terminal,
  originalConsoleWarn: terminal,
  originalConsoleError: terminal,
  isStdoutReservedForJson: () => false,
  writeAbovePrompt: (run: () => void) => run(),
}));
vi.mock('@tealstreet/safe-cex/src/createExchangeFromAccount', () => ({
  createExchangeFromAccount: async ({ exchange: name }: { exchange: string }) => {
    const { getAdapterContext } = await import('./listener/adapter-context');
    openedInside.push(getAdapterContext());
    const exchange = Object.assign(new EventEmitter(), {
      name,
      emitter: new EventEmitter(),
      store: { markets: [], tickers: [], positions: [], orders: [] },
      start: () => start.run(),
      dispose: vi.fn(),
    });
    opened.push(exchange as never);
    return exchange;
  },
}));
vi.mock('../../../packages/cli-core/src/order/enforcedRisk/gate', async (original) => ({
  ...(await original<object>()),
  noteCliEnforcedRiskFill: countedFills,
}));

let repl: typeof import('./repl');
let context: typeof import('./listener/adapter-context');
beforeAll(async () => {
  const { addAccount } = await import('./config');
  for (const name of ['Tab', 'Trigger', 'Down'])
    addAccount({ name, exchange: 'bybit', apiKey: 'fixture', apiSecret: 'fixture' });
  repl = await import('./repl');
  context = await import('./listener/adapter-context');
}, 60_000);
beforeEach(() => {
  countedFills.mockClear();
  terminal.mockClear();
  opened.length = 0;
  openedInside.length = 0;
});
afterAll(() => {
  vi.unstubAllEnvs();
  rmSync(root, { recursive: true, force: true });
});

const fill: OrderFillEvent = { id: 'fill-1', side: OrderSide.Buy, amount: 0.5, symbol: 'BTCUSDT', price: 100 };
const fillsShown = () => terminal.mock.calls.filter(([text]) => String(text).includes('Fill: Bought 0.5 BTCUSDT'));

const tabOutput = vi.fn();
it.each<[string, string, AdapterContext]>([
  ["a web tab's command", 'Tab', { printSink: tabOutput, symbolOverride: 'BTCUSDT', source: 'cmd-exec' }],
  ['a fired trigger', 'Trigger', { symbolOverride: 'BTCUSDT' }],
])('prints and counts each fill once on an account connected by %s', async (_way, name, scope) => {
  await context.runWithAdapterContext(scope, () => repl.processCommand(`account ${name}`));
  await vi.waitFor(() => expect(opened).toHaveLength(1));
  const [exchange] = opened;

  exchange.emitter.emit('fill', fill);
  expect(countedFills).toHaveBeenCalledExactlyOnceWith(exchange, fill);
  expect(fillsShown()).toHaveLength(1);
  // the connection outlives the command: opened inside it, its fills would go to the tab's finished command
  expect(openedInside).toEqual([undefined]);

  // enabling it again finds it connected, and must not attach a second set
  await repl.processCommand(`account enable ${name}`);
  await repl.processCommand(`account ${name}`);
  expect(opened).toHaveLength(1);
  exchange.emitter.emit('fill', { ...fill, id: 'fill-2' });
  expect(countedFills).toHaveBeenCalledTimes(2);
  expect(fillsShown()).toHaveLength(2);
});

it('fails the command when the connect fails, and says so once', async () => {
  start.run = async () => {
    throw new Error('venue unreachable');
  };
  try {
    await repl.processCommand('account Down; echo carried-on');
  } finally {
    start.run = async () => {};
  }
  const lines = terminal.mock.calls.map(([text]) => String(text));
  expect(lines.filter((line) => line.includes('venue unreachable'))).toHaveLength(1);
  expect(lines.some((line) => line.includes('Failed to connect: venue unreachable'))).toBe(true);
  expect(lines).toContain('Chain stopped after a failed step. Not run: echo carried-on');
});
