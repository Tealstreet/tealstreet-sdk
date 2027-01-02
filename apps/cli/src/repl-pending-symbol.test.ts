import { EventEmitter } from 'node:events';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { afterAll, beforeEach, expect, it, vi } from 'vitest';

const root = mkdtempSync(join(tmpdir(), 'cli-pending-symbol-'));
vi.stubEnv('TEALSTREET_CONFIG_DIR', root);
vi.stubEnv('TEALSTREET_CONFIG_FILE', join(root, 'config.json'));

const { connect, terminal } = vi.hoisted(() => ({
  connect: { finish: () => {}, listMarkets: () => {}, marketsAtConnect: true, started: false },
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
    const store = { markets: [] as object[], tickers: [], positions: [], orders: [] };
    connect.listMarkets = () => {
      store.markets = ['BTC', 'DOGE'].map((base) => ({
        id: `${base}USDT`,
        symbol: `${base}USDT`,
        base,
        quote: 'USDT',
      }));
    };
    return Object.assign(new EventEmitter(), {
      name,
      emitter: new EventEmitter(),
      store,
      start: () =>
        new Promise<void>((resolve) => {
          connect.finish = () => {
            if (connect.marketsAtConnect) connect.listMarkets();
            resolve();
          };
          connect.started = true;
        }),
      dispose: vi.fn(),
    });
  },
}));

let repl: typeof import('./repl');
let config: typeof import('./config');
beforeEach(async () => {
  // the REPL's session is module state, and each case starts with no account connected
  vi.resetModules();
  terminal.mockClear();
  connect.marketsAtConnect = true;
  connect.started = false;
  config = await import('./config');
  if (!config.getAccount('Main'))
    config.addAccount({ name: 'Main', exchange: 'bybit', apiKey: 'fixture', apiSecret: 'fixture' });
  config.setDefaultSymbol('BTCUSDT');
  repl = await import('./repl');
}, 60_000);
afterAll(() => {
  vi.unstubAllEnvs();
  rmSync(root, { recursive: true, force: true });
});

const printed = () => terminal.mock.calls.map(([text]) => String(text)).join('\n');
const symbols = () => [repl.getSessionInfo().currentSymbol, config.loadConfig().defaultSymbol];
/** Types each symbol while the account is still connecting, then lets it connect. */
const typeWhileConnecting = async (...typed: string[]) => {
  await repl.processCommand('account Main');
  await vi.waitFor(() => expect(connect.started).toBe(true));
  for (const symbol of typed) {
    await repl.processCommand(`symbol ${symbol}`);
    await vi.waitFor(() => expect(printed()).toContain(`Symbol set to ${symbol.toUpperCase()}. Its market is looked`));
  }
  connect.finish();
  await vi.waitFor(() => expect(repl.getSessionInfo().connected).toBe(true));
};

it('picks the market of a symbol typed while the account was still connecting', async () => {
  await typeWhileConnecting('doge');
  expect(symbols()).toEqual(['DOGEUSDT', 'DOGEUSDT']);
  expect(printed()).toContain('Symbol set to DOGEUSDT');
});

it('says when no market fits, and goes back to the symbol before', async () => {
  await typeWhileConnecting('nope', 'nothere');
  expect(symbols()).toEqual(['BTCUSDT', 'BTCUSDT']);
  expect(printed()).toContain('Unknown symbol "NOTHERE" on bybit. The symbol is still BTCUSDT.');
});

it('picks it before the next command when the markets are listed only after connecting', async () => {
  connect.marketsAtConnect = false;
  await typeWhileConnecting('doge');
  expect(symbols()).toEqual(['DOGE', 'DOGE']);
  connect.listMarkets();
  await repl.processCommand('echo next');
  expect(symbols()).toEqual(['DOGEUSDT', 'DOGEUSDT']);
});
