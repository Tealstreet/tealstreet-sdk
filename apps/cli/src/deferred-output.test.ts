import { afterAll, afterEach, beforeEach, expect, it, vi } from 'vitest';
import { join } from 'node:path';
import ts from 'typescript';
import {
  deferred,
  evaluate,
  parsedSource,
  removeTempConfigRoots,
  sessionFixture,
  sourceFunction,
  tempConfigRoot,
} from './deferred-test.fixture';
vi.mock('./logger', () => ({
  logger: { info: vi.fn(), warn: vi.fn(), error: vi.fn() },
  originalConsoleLog: vi.fn(),
  originalConsoleWarn: vi.fn(),
  originalConsoleError: vi.fn(),
  isStdoutReservedForJson: () => false,
  writeAbovePrompt: (run: () => void) => run(),
}));
beforeEach(() => {
  vi.resetModules();
  const root = tempConfigRoot('cli-owner-output-');
  vi.stubEnv('TEALSTREET_CONFIG_DIR', root);
  vi.stubEnv('TEALSTREET_CONFIG_FILE', join(root, 'config.json'));
});
afterAll(removeTempConfigRoots);
afterEach(() => {
  vi.unstubAllEnvs();
  vi.restoreAllMocks();
});
it.each(['same', 'B'])('checks print sinks after a held command continuation: %s', async (change) => {
  const { storage, login } = await sessionFixture();
  const { createStandalonePlatformAdapter } = await import('./platform-adapter');
  const logger = await import('./logger');
  const adapter = createStandalonePlatformAdapter(),
    wait = deferred();
  const pending = storage.runInStorageSession(async () => {
    await wait.promise;
    adapter.printInfo('A-private-output');
  });
  if (change === 'B') login('B');
  wait.resolve();
  await pending;
  expect(vi.mocked(logger.originalConsoleLog).mock.calls.flat().join(' ')).toBe(
    change === 'same' ? 'A-private-output' : '',
  );
});
it.each(['same', 'B'])('rebinds footer state while its renderer is waiting for a redraw: %s', async (change) => {
  const { storage, config, login } = await sessionFixture();
  login('B');
  const b = config.loadConfig();
  b.footer = { segments: [{ type: 'text', text: 'B-note' }] };
  config.saveConfig(b);
  login('A');
  const { WatchMessages } = await import('./watch-messages');
  const watchMessages = new WatchMessages();
  watchMessages.add('fill', 'A-fill');
  const replayed = vi.fn();
  const source = parsedSource('repl.ts'),
    callback = source.statements.find(
      (node) => ts.isExpressionStatement(node) && node.expression.getText(source).startsWith('onStorageOwnerChange('),
    );
  if (!callback) throw new Error('Missing REPL owner callback');
  const scope = {
    ...storage,
    session: { currentExchange: null, currentAccountName: 'Main', currentSymbol: 'BTCUSDT' },
    symbolToPick: null,
    connectionStates: new Map(),
    stopMonitorFn: () => replayed(watchMessages.drain()),
    connectionMonitor: null,
    networkMonitor: null,
    rlInstance: null,
    stopFooterScriptRefresh() {},
    startFooterScriptRefresh() {},
    enableFooter() {},
    disableFooter() {},
    setFooterRenderer() {},
    loadConfig: config.loadConfig,
    DEFAULT_SEGMENTS: [],
    watchMessages,
    footerSegments: [{ type: 'text', text: 'A-note' }],
    renderFooter: (segments: unknown) => segments,
    buildFooterState: () => ({}),
  };
  evaluate<void>(callback.getText(source), scope);
  if (change === 'B') login('B');
  const render = evaluate<() => unknown>(`${sourceFunction('repl.ts', 'footerRenderer')}\nfooterRenderer;`, scope);
  expect(render()).toEqual([{ type: 'text', text: change === 'same' ? 'A-note' : 'B-note' }]);
  if (change === 'same') {
    expect(watchMessages.format()).toContain('A-fill');
    expect(replayed).not.toHaveBeenCalled();
  } else {
    expect(watchMessages.format()).toBe('');
    expect(replayed).toHaveBeenCalledExactlyOnceWith('');
  }
});
it.each(['same', 'B', 'away and back'])('keeps capture completion in its own buffer: %s', async (change) => {
  const { login } = await sessionFixture();
  const { createStandalonePlatformAdapter } = await import('./platform-adapter');
  const adapter = createStandalonePlatformAdapter();
  const finishA = adapter.startCapture();
  adapter.print(['A-output']);
  if (change === 'same') {
    expect(finishA()).toBe('A-output');
    return;
  }
  login('B');
  if (change === 'away and back') login('A');
  const finishB = adapter.startCapture();
  adapter.print(['B-output']);
  expect(finishA()).toBe('');
  adapter.print(['B-after-A-finished']);
  expect(finishB()).toBe('B-output\nB-after-A-finished');
});
it.each(['same', 'B', 'away and back'])('drops saved exchange event callbacks during login: %s', async (change) => {
  const { login } = await sessionFixture();
  const { setupExchangeListeners } = await import('./exchange-listeners');
  const callbacks = new Map<string, (...args: unknown[]) => void>();
  const output = vi.fn(),
    recordFill = vi.fn();
  setupExchangeListeners(
    { emitter: { on: (name, fn) => callbacks.set(name, fn), off() {}, emit() {} } },
    {
      adapter: { printError: output, printSuccess: output },
      logger: { info: output },
      recordFill,
      isMonitorMode: () => true,
      getCurrentAccountName: () => 'Main',
      getHealthMonitor: () => undefined,
      addWatchMessage: output,
    },
    'Main',
  );
  if (change !== 'same') {
    login('B');
    if (change === 'away and back') login('A');
  }
  callbacks.get('exec-log')?.({ message: 'A-private' });
  callbacks.get('fill')?.({ orderId: 'A-order', amount: 1, symbol: 'BTC', price: 1 });
  callbacks.get('error')?.('A-error');
  callbacks.get('warning')?.('A-warning');
  expect(recordFill).toHaveBeenCalledTimes(change === 'same' ? 1 : 0);
  expect(output.mock.calls.length).toBe(change === 'same' ? 5 : 0);
});
