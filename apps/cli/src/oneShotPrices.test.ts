import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import vm from 'node:vm';
import ts from 'typescript';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { MemoryPreprocessStore, type ExchangeLike } from '@tealstreet/cli-core';
import { createPriceWait } from './oneShotPrices';
import { collectExchangeLines, findKeyRejection, stripAnsi, summarizeOneShot } from './oneShotResult';

const market = (base: string) => ({ id: `${base}USDT`, symbol: `${base}USDT`, base, quote: 'USDT' });
const fakeExchange = () => ({
  name: 'bybit',
  store: {
    loaded: { tickers: false },
    markets: [market('BTC'), market('ETH')],
    tickers: [] as { symbol: string; last: number }[],
    positions: [],
  },
  authFailureStreak: 0,
  isDisposed: false,
  isEngineDead: false,
});

const setup = (vars: Record<string, string> = {}, aliases: Record<string, string> = {}) => {
  const exchange = fakeExchange();
  const store = new MemoryPreprocessStore();
  for (const [name, value] of Object.entries(vars)) store.setVar(name, value);
  for (const [name, body] of Object.entries(aliases)) store.setAlias(name, body);
  const warnings: string[] = [];
  const wait = createPriceWait(exchange as unknown as ExchangeLike, {
    symbol: () => 'BTCUSDT',
    store,
    warn: (message) => warnings.push(message),
  });
  return { exchange, wait, warnings };
};

/** Milliseconds a wait held the run for, with no price ever arriving. */
const heldFor = async (wait: Promise<void>) => {
  const start = Date.now();
  let end: number | undefined;
  void wait.then(
    () => (end = Date.now()),
    () => (end = Date.now()),
  );
  await vi.advanceTimersByTimeAsync(20_000);
  return (end ?? Infinity) - start;
};

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

describe('one-shot price wait', () => {
  it.each([
    'nuke',
    'cancel',
    'x all',
    'close',
    'c 50%',
    'balance',
    'margin',
    'positions',
    'orders',
    'move 1 +10',
    'chase cancel',
    'twap list',
    'twap stop',
    'last-price',
    'not-a-command',
    'cancel; buy $100',
    'nuke & buy $100',
    'buy $100 & nuke',
    'buy $100 & cancel',
  ])('does not hold "%s"', async (command) => {
    const { wait, warnings } = setup();
    expect(await heldFor(wait.beforeChain(command))).toBe(0);
    expect(warnings).toEqual([]);
  });

  it.each([
    'buy $100',
    'b $100',
    'sell $100 at +10',
    'scale buy $100 from -1% to -2%',
    'swarm buy $100 into 5',
    'stop at 1%',
    'trail 1%',
    'breakeven',
    'chase buy $100',
    'twap sell $100 into 5 over 5',
    'twap chase buy $100 into 5 over 5',
    'retry 2 buy $100',
    '@o = buy $100',
    'quick',
    // The whole chain is substituted before its first step runs, so it needs the price up front.
    'cancel; buy 1 at $last',
    'if (price > 100) (cancel)',
  ])('holds "%s" until prices load', async (command) => {
    const { exchange, wait, warnings } = setup({}, { quick: 'buy $100' });
    let done = false;
    const held = wait.beforeChain(command).then(() => (done = true));
    await vi.advanceTimersByTimeAsync(500);
    expect(done).toBe(false);
    exchange.store.loaded.tickers = true;
    await vi.advanceTimersByTimeAsync(50);
    await held;
    expect(warnings).toEqual([]);
  });

  it('holds only the later step that needs a price', async () => {
    const { exchange, wait } = setup();
    await wait.beforeChain('cancel; buy $100');
    expect(await heldFor(wait.beforeStep('cancel'))).toBe(0);
    let done = false;
    const held = wait.beforeStep('buy $100').then(() => (done = true));
    await vi.advanceTimersByTimeAsync(500);
    expect(done).toBe(false);
    exchange.store.loaded.tickers = true;
    await vi.advanceTimersByTimeAsync(50);
    await held;
  });

  it('does not wait when the market already has a price', async () => {
    const { exchange, wait } = setup();
    exchange.store.tickers.push({ symbol: 'ETHUSDT', last: 1 });
    expect(await heldFor(wait.beforeStep('buy eth $100'))).toBe(0);
    expect(await heldFor(wait.beforeStep('buy $100'))).toBe(10_000);
  });

  it('does not hold a command naming a market it will refuse', async () => {
    const { wait, warnings } = setup();
    expect(await heldFor(wait.beforeChain('buy $100 BINANCE:BTCUSDT.P'))).toBe(0);
    expect(await heldFor(wait.beforeStep('buy $100 BINANCE:BTCUSDT.P'))).toBe(0);
    expect(warnings).toEqual([]);
  });

  it('says so on timeout, names the market, and waits once per run', async () => {
    const { wait, warnings } = setup();
    expect(await heldFor(wait.beforeChain('buy $100 eth'))).toBe(10_000);
    expect(warnings).toEqual([expect.stringMatching(/No price for ETHUSDT after 10 seconds/)]);
    expect(await heldFor(wait.beforeStep('buy $100 eth'))).toBe(0);
    expect(warnings).toHaveLength(1);
    expect(await heldFor(wait.beforeStep('buy $100'))).toBe(0);
    expect(warnings[1]).toMatch(/No price for BTCUSDT/);
  });

  it.each(['isDisposed', 'isEngineDead'] as const)('stops waiting once %s', async (flag) => {
    const { exchange, wait } = setup();
    const held = heldFor(wait.beforeChain('buy $100'));
    exchange[flag] = true;
    expect(await held).toBeLessThanOrEqual(50);
  });

  it('refuses a later step whose key was rejected during its wait', async () => {
    const { exchange, wait } = setup();
    const held = wait.beforeStep('buy $100');
    const refused = expect(held).rejects.toThrow('rejected this API key');
    exchange.authFailureStreak = 1;
    await vi.advanceTimersByTimeAsync(50);
    await refused;
  });
});

const source = ts.createSourceFile(
  'repl.ts',
  readFileSync(join(import.meta.dirname, 'repl.ts'), 'utf8'),
  ts.ScriptTarget.Latest,
  true,
);
const functionText = (name: string) =>
  source.statements
    .find((node): node is ts.FunctionDeclaration => ts.isFunctionDeclaration(node) && node.name?.text === name)!
    .getText(source)
    .replace(/^export /, '');

/** Runs a real one-shot function from `repl.ts`; `duringWait` is what the venue does while prices are awaited. */
const runOneShot = async (
  name: string,
  duringWait: (exchange: ExchangeLike, tap: (line: string) => void) => void,
  duringCommand: (tap: (line: string) => void) => void = () => {},
) => {
  const exchange = fakeExchange() as unknown as ExchangeLike;
  let consoleTap: ((kind: string, message: string) => void) | null = null;
  const emitted: { code: string; error?: string; output: { text: string }[] }[] = [];
  const exits: number[] = [];
  const execute = vi.fn(async () => {
    duringCommand((line) => consoleTap?.('error', line));
    return true;
  });
  class Exited extends Error {}
  const exit = async (_exchange: unknown, code = 0) => {
    exits.push(code);
    throw new Exited();
  };
  const print = vi.fn();
  const context = {
    session: { currentSymbol: '', currentAccountName: 'main', currentExchange: null as unknown },
    oneShotPriceWait: null,
    preprocessStore: new MemoryPreprocessStore(),
    createPriceWait: () => ({
      beforeChain: async () => duringWait(exchange, (line) => consoleTap?.('error', line)),
      beforeStep: async () => {},
    }),
    loadConfig: () => ({ accounts: [{}] }),
    getAccount: () => ({ name: 'main' }),
    isLoggedIn: () => false,
    refreshEnforcedRiskSettings: async () => {},
    connectToAccount: async (_account: unknown, session: object) => ({ ...session, currentExchange: exchange }),
    setupExchangeListeners: () => {},
    exchangeListenerContext: {},
    ensureCommandsRegistered: () => {},
    commandRegistry: { find: () => ({ requiresConnection: true }) },
    adapter: { printInfo: print, printError: print, printWarning: print },
    setConsoleTap: (tap: typeof consoleTap) => (consoleTap = tap),
    runWithAdapterContext: (_context: unknown, run: () => unknown) => run(),
    emitJson: async (result: (typeof emitted)[number]) => void emitted.push(result),
    emitJsonAndExit: async () => {},
    teardownOneShot: exit,
    saveOneShotAutoStop: async () => {},
    twapManager: { runningTwaps: new Map() },
    watchOneShotChases: () => async () => undefined,
    waitForTwapsStartedByCommand: async () => {},
    processCommandSucceeded: execute,
    collectExchangeLines,
    findKeyRejection,
    stripAnsi,
    summarizeOneShot,
    BRAND: { binName: 'tealstreet' },
  };
  const js = ts.transpileModule(
    `${functionText('waitForOneShotPrices')}\n${functionText(name)}\n${name}('buy $100');`,
    {
      compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.None },
    },
  ).outputText;
  await (vm.runInNewContext(js, context) as Promise<void>).catch((error) => {
    if (!(error instanceof Exited)) throw error;
  });
  return { emitted, exits, execute };
};

describe('a key rejected while waiting for prices', () => {
  it.each(['runSingleCommand', 'runSingleCommandJson'])('is terminal in %s and nothing is sent', async (name) => {
    const run = await runOneShot(name, (exchange) => (exchange.authFailureStreak = 1));
    expect(run.execute).not.toHaveBeenCalled();
    expect(run.exits[0]).toBe(1);
    if (name === 'runSingleCommandJson') expect(run.emitted[0].code).toBe('KEY_REJECTED');
  });

  it('is KEY_REJECTED with its reason when the venue only logs it', async () => {
    const run = await runOneShot('runSingleCommandJson', (_exchange, tap) => tap('private API was rejected: bad key'));
    expect(run.execute).not.toHaveBeenCalled();
    expect(run.emitted[0]).toMatchObject({ code: 'KEY_REJECTED', error: 'private API was rejected: bad key' });
  });

  it.each(['runSingleCommand', 'runSingleCommandJson'])(
    '%s runs the command when nothing is rejected',
    async (name) => {
      const run = await runOneShot(name, () => {});
      expect(run.execute).toHaveBeenCalledOnce();
      expect(run.exits[0]).toBe(0);
    },
  );
});

describe('an exchange refusal logged while the command reports success', () => {
  it.each(['runSingleCommand', 'runSingleCommandJson'])('makes %s exit 1', async (name) => {
    const run = await runOneShot(
      name,
      () => {},
      (tap) => tap('Exchange error: insufficient margin'),
    );
    expect(run.exits[0]).toBe(1);
  });

  it('ignores what the exchange logged before the command in text mode', async () => {
    const run = await runOneShot('runSingleCommand', (_exchange, tap) => tap('Exchange error: slow start'));
    expect(run.exits[0]).toBe(0);
  });
});
