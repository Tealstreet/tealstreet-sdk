import { EventEmitter } from 'node:events';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { afterAll, beforeEach, expect, it, vi } from 'vitest';

import type { CommandContext, ExchangeAccountConfig, ExchangeLike } from '@tealstreet/cli-core';
import type { ExchangeListenerContext } from './exchange-listeners';
import { OrderSide, type OrderFillEvent } from '../../../packages/safe-cex/src/types';

const dir = mkdtempSync(join(tmpdir(), 'cli-one-connection-'));
vi.stubEnv('TEALSTREET_CONFIG_DIR', dir);
vi.stubEnv('TEALSTREET_CONFIG_FILE', join(dir, 'config.json'));
vi.mock('../../../packages/safe-cex/src/health/ExchangeHealthMonitor', () => ({
  ExchangeHealthMonitor: class {
    dispose() {}
  },
}));
const countedFills = vi.hoisted(() => vi.fn());
vi.mock('@tealstreet/cli-core/src/order/enforcedRisk/gate', async (original) => ({
  ...(await original<object>()),
  noteCliEnforcedRiskFill: countedFills,
}));

afterAll(() => {
  vi.unstubAllEnvs();
  rmSync(dir, { recursive: true, force: true });
});

const account: ExchangeAccountConfig = { name: 'Main', exchange: 'okx', apiKey: 'fixture', apiSecret: 'fixture' };
const fill: OrderFillEvent = { id: 'fill-1', side: OrderSide.Buy, amount: 0.5, symbol: 'BTCUSDT', price: 100 };

/** A manager whose connects wait for `finish`, and the `account` command over it, as the REPL has them. */
const setup = async () => {
  const { ExchangeManager } = await import('./exchange-manager');
  const { setupExchangeListeners } = await import('./exchange-listeners');
  const { AccountCommand } = await import('@tealstreet/cli-core/src/commands/account/AccountCommand');
  const starts: { resolve: () => void; reject: (error: Error) => void }[] = [];
  const opened: ExchangeLike[] = [];
  const adapter = {
    createExchange: vi.fn(async () => {
      const exchange = { name: 'okx', emitter: new EventEmitter(), store: {} } as unknown as ExchangeLike;
      opened.push(exchange);
      return exchange;
    }),
    startExchange: vi.fn(() => new Promise<void>((resolve, reject) => starts.push({ resolve, reject }))),
    stopExchange: vi.fn(async () => {}),
    updateAccount: vi.fn(() => true),
  };
  const manager = new ExchangeManager(adapter);
  const ctx = {
    args: { _: ['account', 'Main'] },
    raw: 'account Main',
    exchange: null,
    adapter: {
      ...adapter,
      getAccount: (name?: string) => (name === account.name ? account : undefined),
      listAccounts: () => [account],
      getExchange: (name: string) => manager.getExchange(name),
      isAccountConnected: (name: string) => manager.isConnected(name),
      connectAccount: (config: ExchangeAccountConfig) => manager.enable(config),
      printInfo: vi.fn(),
      printSuccess: vi.fn(),
      printError: vi.fn(),
    },
  } as unknown as CommandContext;
  const printed = vi.fn();
  const listeners: ExchangeListenerContext = {
    adapter: { printSuccess: printed, printError: vi.fn() },
    logger: { info: vi.fn() },
    recordFill: vi.fn(),
    addWatchMessage: vi.fn(),
    isMonitorMode: () => false,
    getCurrentAccountName: () => undefined,
    getHealthMonitor: () => undefined,
  };
  const wire = (exchange: ExchangeLike) => setupExchangeListeners(exchange, listeners, account.name);
  const typeAccount = () => new AccountCommand().execute(ctx);
  return { manager, adapter, starts, opened, printed, wire, typeAccount };
};

beforeEach(() => countedFills.mockClear());

it('joins a connect that is still running, so a fill is printed and counted once', async () => {
  const { manager, adapter, starts, opened, printed, wire, typeAccount } = await setup();
  const startup = manager.enable(account).then((exchange) => (wire(exchange), exchange));
  const typed = typeAccount();
  await vi.waitFor(() => expect(starts.length).toBeGreaterThan(0));
  await Promise.resolve();
  for (const start of starts) start.resolve();
  const exchange = await startup;
  const session = (await typed).updateSession;
  // what the REPL does with a switched session
  wire(session!.exchange!);
  manager.register(account.name, session!.exchange!, account);

  expect(session!.exchange).toBe(exchange);
  expect(adapter.createExchange).toHaveBeenCalledTimes(1);
  expect(adapter.stopExchange).not.toHaveBeenCalled();
  for (const each of opened) (each.emitter as unknown as EventEmitter).emit('fill', fill);
  expect(printed.mock.calls).toEqual([['✓ Fill: Bought 0.5 BTCUSDT @ $100']]);
  // Auto SL measures its stop from the fills it counted: one counted twice moves the stop too close
  expect(countedFills).toHaveBeenCalledExactlyOnceWith(exchange, fill);
  await manager.stopAll();
});

it('fails both when the shared connect fails, stops it once, and connects afresh the next time', async () => {
  const { manager, adapter, starts, typeAccount } = await setup();
  const startup = manager.enable(account);
  const typed = typeAccount();
  await vi.waitFor(() => expect(starts).toHaveLength(1));
  starts[0].reject(new Error('venue unreachable'));
  await expect(startup).rejects.toThrow('venue unreachable');
  const failure = await startup.catch((error: unknown) => error);
  // the command reports it, so the background connect stays quiet: told once
  expect(await typed).toMatchObject({ success: false, error: 'Failed to connect: venue unreachable' });
  expect(manager.isToldByCommand(failure)).toBe(true);
  expect(adapter.stopExchange).toHaveBeenCalledTimes(1);

  // with no command waiting, the background connect has to tell it
  const alone = manager.enable(account);
  await vi.waitFor(() => expect(starts).toHaveLength(2));
  starts[1].reject(new Error('still unreachable'));
  expect(manager.isToldByCommand(await alone.catch((error: unknown) => error))).toBe(false);

  const again = manager.enable(account);
  await vi.waitFor(() => expect(starts).toHaveLength(3));
  starts[2].resolve();
  const exchange = await again;
  expect(manager.getExchange(account.name)).toBe(exchange);
  await manager.stopAll();
});
