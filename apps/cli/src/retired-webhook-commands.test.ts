import { expect, it, vi } from 'vitest';
import { evaluate, sourceFunction } from './deferred-test.fixture';

// TEAL-565: the hosted relay is gone, so its commands must read as unknown rather than do nothing.
it.each(['webhook', 'webhook status', 'webhook claim', 'webhook release'])(
  'refuses the retired `%s`',
  async (command) => {
    const cliExecuteCommand = vi.fn(async () => ({ handled: false, success: false }));
    const run = evaluate<(input: string) => Promise<void>>(
      `${sourceFunction('repl.ts', 'processSingleCommand')}\nprocessSingleCommand;`,
      {
        session: { currentSymbol: 'BTCUSDT', currentAccountName: undefined, currentExchange: null },
        adapter: {},
        promptConfig: {},
        preprocessStore: {},
        logger: { info() {} },
        getAdapterContext: () => undefined,
        typedSymbolRefused: () => false,
        captureStorageSession: () => ({ isCurrent: () => true, assertCurrent() {} }),
        assertStorageSession() {},
        refreshEnforcedRiskSettingsIfStale: async () => {},
        recordWriteOp() {},
        stepFailure: (message: string) => new Error(message),
        cliExecuteCommand,
      },
    );
    await expect(run(command)).rejects.toThrow('Unknown command: webhook.');
    expect(cliExecuteCommand).toHaveBeenCalledOnce();
  },
);
