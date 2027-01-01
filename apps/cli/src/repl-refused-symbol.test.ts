import { EventEmitter } from 'node:events';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { afterAll, beforeEach, expect, it, vi } from 'vitest';

const root = mkdtempSync(join(tmpdir(), 'cli-refused-symbol-'));
vi.stubEnv('TEALSTREET_CONFIG_DIR', root);
vi.stubEnv('TEALSTREET_CONFIG_FILE', join(root, 'config.json'));

const { connect, prompt, sent, terminal } = vi.hoisted(() => ({
  connect: { finish: () => {}, listMarkets: () => {}, marketsAtConnect: true, started: false },
  prompt: { type: (_line: string) => {} },
  sent: vi.fn(),
  terminal: vi.fn(),
}));
vi.mock('./logger', () => ({
  logger: { info: vi.fn(), warn: vi.fn(), error: vi.fn(), debug: vi.fn() },
  originalConsoleLog: terminal,
  originalConsoleWarn: terminal,
  originalConsoleError: terminal,
  isStdoutReservedForJson: () => false,
  setConsoleTap: vi.fn(),
  setPromptController: vi.fn(),
  writeAbovePrompt: (run: () => void) => run(),
}));
vi.mock('readline', async () => {
  const { EventEmitter: Emitter } = await import('node:events');
  const createInterface = () => {
    const rl = Object.assign(new Emitter(), { history: [], setPrompt: vi.fn(), prompt: vi.fn(), close: vi.fn() });
    prompt.type = (line) => void rl.emit('line', line);
    return rl;
  };
  return { createInterface, default: { createInterface } };
});
vi.mock('./listener', () => ({ startListener: vi.fn(), stopListener: vi.fn() }));
vi.mock('./alias-sync', () => ({ startAliasSync: vi.fn(), stopAliasSync: vi.fn() }));
vi.mock('./auto-stop', async (original) => ({
  ...(await original<object>()),
  startAutoStop: vi.fn(),
  stopAutoStop: vi.fn(),
}));
vi.mock('@tealstreet/safe-cex/src/createExchangeFromAccount', () => ({
  createExchangeFromAccount: async ({ exchange: name }: { exchange: string }) => {
    const store = {
      markets: [] as object[],
      tickers: [] as object[],
      positions: [{ symbol: 'BTCUSDT', side: 'long', contracts: 1, entryPrice: 100, notional: 100, leverage: 1 }],
      orders: [{ id: 'resting', symbol: 'BTCUSDT', side: 'buy', type: 'limit', price: 90, amount: 1, status: 'open' }],
      balance: { free: 10_000, total: 10_000, used: 0, upnl: 0 },
      loaded: { markets: true, tickers: true, positions: true, orders: true, balance: true },
    };
    connect.listMarkets = () => {
      store.markets = ['BTC', 'DOGE'].map((base) => ({
        id: `${base}USDT`,
        symbol: `${base}USDT`,
        base,
        quote: 'USDT',
        active: true,
        precision: { amount: 0.001, price: 0.1 },
        limits: { amount: { min: 0.001, max: 1_000 }, leverage: { min: 1, max: 50 } },
      }));
      store.tickers = ['BTCUSDT', 'DOGEUSDT'].map((symbol) => ({ symbol, last: 100, bid: 99.9, ask: 100.1 }));
    };
    const write = (method: string) => async (order: unknown) => {
      sent(method, order);
      return ['order-1'];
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
      ...Object.fromEntries(
        [
          'placeOrder',
          'placeOrders',
          'updateOrder',
          'cancelOrders',
          'cancelSymbolOrders',
          'cancelAllOrders',
          'setLeverage',
          'setPositionMode',
          'setMarginType',
        ].map((method) => [method, write(method)]),
      ),
    });
  },
}));

const SCRIPT = `export const meta = {
  targets: ['core', 'cli'],
  capabilities: {
    accounts: ['Main'],
    reads: ['getActiveSymbol'],
    writes: ['placeOrder'],
    idempotent: false,
    storage: { enabled: false, quotaBytes: 0 },
  },
};
export default async function (_args, api) {
  api.io.print('script waiting');
  await new Promise((resolve) => setTimeout(resolve, 300));
  await api.exchange.placeOrder({ symbol: await api.getActiveSymbol(), side: 'buy', type: 'market', amount: 1 });
}
`;

let repl: typeof import('./repl');
let config: typeof import('./config');
beforeEach(async () => {
  vi.resetModules();
  terminal.mockClear();
  sent.mockClear();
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
const run = (command: string) => repl.processCommand(command, { drainFinalInFlight: true });
const shown = (text: string) => vi.waitFor(() => expect(printed()).toContain(text), 5_000);
const started = () => vi.waitFor(() => expect(connect.started).toBe(true), 5_000);
const refusedNotRun = (command: string) =>
  `Not run, nothing sent: ${command}. The symbol typed before it was not found. BTCUSDT is selected now.`;

/** Connected, with the typed symbol still waiting for markets that have just been listed. */
const connectedWithUnknownSymbol = async (typed = 'dgoe') => {
  await connectedWithoutMarkets(typed);
  connect.listMarkets();
};
const connectedWithoutMarkets = async (typed: string) => {
  connect.marketsAtConnect = false;
  const connecting = run('account Main');
  await started();
  await run(`symbol ${typed}`);
  connect.finish();
  await connecting;
};

const ACTS_ON_THE_SYMBOL = [
  'buy $100',
  'sell $100',
  'close',
  'stop 90',
  'tp 110',
  'cancel',
  'lev 5',
  'marginmode isolated',
  'chase buy $100',
  'twap buy $100 1m',
  'scale buy $100 from 90 to 95',
  'when price > 1 buy $100',
  'watch chart',
  'retry 3 buy $100',
  'set ec; buy $100',
  '@ids = buy $100',
  'script:late',
];
it.each(ACTS_ON_THE_SYMBOL)('does not run "%s" for a symbol that was not found', async (command) => {
  await connectedWithUnknownSymbol();
  await run(`${command}; echo carried-on`);
  expect(printed()).toContain('Unknown symbol "DGOE" on bybit. The symbol is still BTCUSDT.');
  expect(printed()).toContain(refusedNotRun(`${command}; echo carried-on`));
  expect(terminal.mock.calls.map(([text]) => String(text))).not.toContain('carried-on');
  expect(sent).not.toHaveBeenCalled();
});

it('runs the next command typed after that on the symbol selected before', async () => {
  await connectedWithUnknownSymbol();
  await run('buy $100');
  expect(sent).not.toHaveBeenCalled();
  await run('buy $100');
  expect(sent).toHaveBeenCalledWith('placeOrder', expect.objectContaining({ symbol: 'BTCUSDT' }));
});

it('runs the command on the market the typed symbol names', async () => {
  await connectedWithUnknownSymbol('doge');
  await run('buy $100');
  expect(sent).toHaveBeenCalledWith('placeOrder', expect.objectContaining({ symbol: 'DOGEUSDT' }));
});

it.each(['account Main; buy $100', 'set ec; account Main; buy $100'])(
  'stops "%s" when the account does not list the symbol',
  async (line) => {
    await run('symbol dgoe');
    const running = run(line);
    await started();
    connect.finish();
    await running;
    expect(printed()).toContain(refusedNotRun('buy $100'));
    expect(sent).not.toHaveBeenCalled();
  },
);

const startConnecting = async () => {
  await repl.startRepl('Main');
  await started();
};

it('stops a chain, and what was typed behind it, when the startup connect finishes inside it', async () => {
  await startConnecting();
  prompt.type('symbol dgoe; wait 1s; buy $100');
  prompt.type('sell $100');
  await shown('Symbol set to DGOE. Its market is looked up');
  connect.finish();
  await shown(refusedNotRun('buy $100'));
  await shown(refusedNotRun('sell $100'));
  expect(sent).not.toHaveBeenCalled();
  prompt.type('buy $100');
  await vi.waitFor(() =>
    expect(sent).toHaveBeenCalledWith('placeOrder', expect.objectContaining({ symbol: 'BTCUSDT' })),
  );
});

/** The markets are listed, and another command looks the symbol up, while the script waits. */
const runScriptAcrossLookup = async (typed: string) => {
  const { getScriptsDir, loadScripts } = await import('./scripts-store');
  mkdirSync(getScriptsDir(), { recursive: true });
  writeFileSync(join(getScriptsDir(), 'late.ts'), SCRIPT);
  await loadScripts();
  await connectedWithoutMarkets(typed);
  const script = run('script:late');
  await shown('script waiting');
  connect.listMarkets();
  await run('echo next');
  await script;
};

it('lets a script order the market the typed symbol names', async () => {
  await runScriptAcrossLookup('doge');
  expect(sent).toHaveBeenCalledWith('placeOrder', expect.objectContaining({ symbol: 'DOGEUSDT' }));
});

it('stops a script that asks for the symbol after it was not found', async () => {
  await runScriptAcrossLookup('dgoe');
  expect(printed()).toContain(
    'Script late stopped: the symbol typed before it was not found. BTCUSDT is selected now.',
  );
  expect(sent).not.toHaveBeenCalled();
});

it('refuses a command relayed by serve mode', async () => {
  await connectedWithUnknownSymbol();
  expect(await repl.executeCommandWithCapture('buy $100')).toContain(refusedNotRun('buy $100'));
  expect(sent).not.toHaveBeenCalled();
});
