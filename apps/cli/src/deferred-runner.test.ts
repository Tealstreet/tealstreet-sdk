import { afterAll, afterEach, beforeEach, expect, it, vi } from 'vitest';
import { join } from 'node:path';
import {
  deferred,
  evaluate,
  removeTempConfigRoots,
  sessionFixture,
  sourceFunction,
  tempConfigRoot,
} from './deferred-test.fixture';
beforeEach(() => {
  vi.resetModules();
  const root = tempConfigRoot('cli-deferred-runner-');
  vi.stubEnv('TEALSTREET_CONFIG_DIR', root);
  vi.stubEnv('TEALSTREET_CONFIG_FILE', join(root, 'config.json'));
});
afterAll(removeTempConfigRoots);
afterEach(() => {
  vi.unstubAllEnvs();
  vi.restoreAllMocks();
});
const switches = ['same', 'B', 'away and back'];
it.each(switches)('does not retry a failed A attempt after switching during its await: %s', async (change) => {
  const { storage, login } = await sessionFixture();
  const { runCommandWithRetries } = await import('./command-outcome');
  const wait = deferred();
  const run = vi.fn(async () => {
    if (run.mock.calls.length === 1) {
      await wait.promise;
      throw Object.assign(new Error('retryable fixture'), { outcome: 'notSent' });
    }
  });
  const pending = storage.runInStorageSession(() => runCommandWithRetries(run, 1)).catch((error) => error);
  if (change !== 'same') {
    login('B');
    if (change === 'away and back') login('A');
  }
  wait.resolve();
  const result = await pending;
  expect(run).toHaveBeenCalledTimes(change === 'same' ? 2 : 1);
  if (change !== 'same') expect(result).toBeInstanceOf(storage.StorageSessionCancelledError);
});
it.each(['barrier', 'block', 'retry', 'capture'])('fences the next chain step after a held %s', async (boundary) => {
  for (const change of switches) {
    const { storage, login } = await sessionFixture();
    const wait = deferred(),
      entered = deferred();
    const dispatched: string[] = [];
    const first = {
      command: 'first',
      awaitPrior: false,
      block: boundary === 'block',
      retry: boundary === 'retry' ? 1 : undefined,
      captureTo: boundary === 'capture' ? 'ids' : undefined,
    };
    const run = evaluate<(input: string) => Promise<void>>(
      `${sourceFunction('repl.ts', 'processCommandInSession')}\nprocessCommandInSession;`,
      {
        ...storage,
        getAdapterContext: () => undefined,
        typedSymbolRefused: () => false,
        session: {},
        preprocessStore: {},
        preprocessCommand: () => ({
          warnings: [],
          steps: [first, { command: 'second', awaitPrior: boundary === 'barrier' }],
        }),
        runWithAuditRunId: (_id: string, fn: () => Promise<void>) => fn(),
        newRunId: () => 'fixture',
        failedSteps: new WeakSet(),
        runStep: async (step: { command: string }) => {
          dispatched.push(step.command);
          if (step.command === 'first') {
            entered.resolve();
            await wait.promise;
          }
        },
      },
    );
    const pending = storage.runInStorageSession(() => run('fixture')).catch((error) => error);
    await entered.promise;
    if (change !== 'same') {
      login('B');
      if (change === 'away and back') login('A');
    }
    wait.resolve();
    await pending;
    expect(dispatched, change).toEqual(change === 'same' ? ['first', 'second'] : ['first']);
  }
});
const chainFixture = async (steps: { command: string; awaitPrior?: boolean; block?: boolean }[], failing: string) => {
  const { storage } = await sessionFixture();
  const failedSteps = new WeakSet<object>();
  const dispatched: string[] = [];
  const errors: string[] = [];
  const run = evaluate<(input: string) => Promise<boolean>>(
    `${sourceFunction('repl.ts', 'processCommandInSession')}\nprocessCommandInSession;`,
    {
      ...storage,
      getAdapterContext: () => undefined,
      typedSymbolRefused: () => false,
      session: {},
      preprocessStore: {},
      adapter: { printError: (message: string) => void errors.push(message) },
      preprocessCommand: () => ({ warnings: [], steps }),
      runWithAuditRunId: (_id: string, fn: () => Promise<void>) => fn(),
      newRunId: () => 'fixture',
      failedSteps,
      runStep: async (step: { command: string }) => {
        dispatched.push(step.command);
        // reportStepError's contract: a failed, non-`set ec` step enters the set.
        if (step.command === failing) failedSteps.add(step);
      },
    },
  );
  const succeeded = await storage.runInStorageSession(() => run('fixture'));
  return { succeeded, dispatched, errors };
};

it('stops the reported chain when its margin-mode step fails, before the entry', async () => {
  const { succeeded, dispatched, errors } = await chainFixture(
    [
      { command: 'symbol BTCUSDT' },
      { command: 'lev 50 isolated', awaitPrior: true },
      { command: 'buy BTCUSDT $500 at 75800.0 stop 75700.0 tp 76100.0', awaitPrior: true },
    ],
    'lev 50 isolated',
  );
  expect(succeeded).toBe(false);
  expect(dispatched).toEqual(['symbol BTCUSDT', 'lev 50 isolated']);
  expect(errors).toEqual(['Chain stopped after a failed step. Not run: buy BTCUSDT $500 at 75800.0 stop 75700.0 tp 76100.0']);
});

it('stops after a failed awaited step even before a parallel step', async () => {
  const { succeeded, dispatched } = await chainFixture(
    [{ command: 'sleep 1', block: true }, { command: 'buy $500' }],
    'sleep 1',
  );
  expect(succeeded).toBe(false);
  expect(dispatched).toEqual(['sleep 1']);
});

it('reports success when every step succeeds', async () => {
  const { succeeded, dispatched, errors } = await chainFixture(
    [{ command: 'lev 50' }, { command: 'buy $500', awaitPrior: true }],
    'none',
  );
  expect(succeeded).toBe(true);
  expect(dispatched).toEqual(['lev 50', 'buy $500']);
  expect(errors).toEqual([]);
});

// Review at 14a5ec00: arms that printed an error and returned (an unknown command, no exchange,
// a TWAP that failed to start) let the next chain step run and the chain exit 0.
it('a printed step failure is thrown once, already reported, so the chain stop rule sees it', async () => {
  const errors: string[] = [];
  const stepFailure = evaluate<(message: string) => Error>(`${sourceFunction('repl.ts', 'stepFailure')}\nstepFailure;`, {
    adapter: { printError: (message: string) => void errors.push(message) },
  });
  const error = stepFailure('Unknown command: levv. Type \'help\' for available commands.');
  expect(errors).toEqual(["Unknown command: levv. Type 'help' for available commands."]);
  expect(error).toMatchObject({ message: errors[0], alreadyReported: true });
});

it('leaves no failure arm in processSingleCommand that prints and returns', () => {
  const source = sourceFunction('repl.ts', 'processSingleCommand');
  expect(source).not.toMatch(/adapter\.printError\([^;]*\);\s*return;/);
  expect(source).toContain('throw stepFailure(`Unknown command: ${cmdName}');
  expect(source).toContain('throw stepFailure(`Failed to start TWAP');
  // Review at 836b2ed9: arms that printed and carried on, outside the print-then-return shape.
  expect(source).toContain("throw stepFailure('Usage: audit");
  expect(source).toContain('throw stepFailure(usage)');
  expect(source).toContain('throw stepFailure(`Failed to reload scripts');
  expect(source).toMatch(/if \(accountFailed\) throw /);
  expect(source).toMatch(/if \(unknownTwap\) throw /);
  // Every remaining direct print is inside a loop that throws once after it.
  const direct = source.match(/adapter\.printError\(/g) ?? [];
  expect(direct).toHaveLength(4);
});

// Review at ef7b4413: helpers (hook, clients) print an error and return normally.
it('fails any chain step that printed an error, wherever it printed from', async () => {
  const { AsyncLocalStorage } = await import('node:async_hooks');
  const printed: string[] = [];
  const stepErrors = new AsyncLocalStorage<{ printed: number }>();
  const adapter = {
    printError: (message: string) => {
      const step = stepErrors.getStore();
      if (step) step.printed += 1;
      printed.push(message);
    },
  };
  const helper = async () => {
    await Promise.resolve();
    adapter.printError('hook create refused');
  };
  const fire = (body: () => Promise<void>, resolvedCommand = 'hook create') => {
    const counter = { printed: 0 };
    return stepErrors.run(counter, async () => {
      await body();
      if (counter.printed > 0) {
        throw Object.assign(new Error(`"${resolvedCommand}" reported an error`), { alreadyReported: true });
      }
    });
  };
  await expect(fire(helper)).rejects.toMatchObject({ alreadyReported: true });
  await expect(fire(async () => {})).resolves.toBeUndefined();
  expect(printed).toEqual(['hook create refused']);
  // The runner wires exactly this: the source must keep the same shape.
  const source = sourceFunction('repl.ts', 'runStep');
  expect(source).toContain('return stepErrors.run(printed, async () => {');
  expect(source).toContain('if (printed.printed > 0) {');
  expect(source).toContain("outcome: 'unknown',");
});

// Review at a1a94646: a step that printed one error may have placed another order;
// `retry` must stop at the first such failure instead of placing it again.
it('never retries a step that printed an error, since part of it may have been placed', async () => {
  const { runCommandWithRetries } = await import('./command-outcome');
  const run = vi.fn(async () => {
    throw Object.assign(new Error('"chase buy BTC,ETH $100" reported an error'), {
      alreadyReported: true,
      outcome: 'unknown',
    });
  });
  const { storage } = await sessionFixture();
  await expect(storage.runInStorageSession(() => runCommandWithRetries(run, 2))).rejects.toMatchObject({
    outcome: 'unknown',
  });
  expect(run).toHaveBeenCalledTimes(1);
});

it('a TWAP start failure that already reported is not wrapped and printed again', () => {
  const source = sourceFunction('repl.ts', 'processSingleCommand');
  const start = source.indexOf('throw stepFailure(`Failed to start TWAP');
  const guard = source.lastIndexOf('alreadyReported) throw error;', start);
  expect(guard).toBeGreaterThan(source.lastIndexOf('} catch (error) {', start));
});

it.each(switches)('drops an updater immediate created before a login change: %s', async (change) => {
  const { storage, login } = await sessionFixture();
  let run = async () => {};
  const fetchLatestVersion = vi.fn(async () => null),
    saveUpdateState = vi.fn();
  const start = evaluate<() => void>(
    `${sourceFunction('updater.ts', 'checkForUpdatesBackground')}\ncheckForUpdatesBackground;`,
    {
      ...storage,
      setImmediate: (fn: () => Promise<void>) => {
        run = fn;
      },
      getUpdateState: () => ({ lastCheck: 0 }),
      CHECK_INTERVAL_MS: 1,
      fetchLatestVersion,
      saveUpdateState,
    },
  );
  start();
  if (change !== 'same') {
    login('B');
    if (change === 'away and back') login('A');
  }
  await run();
  expect(fetchLatestVersion).toHaveBeenCalledTimes(change === 'same' ? 1 : 0);
  expect(saveUpdateState).toHaveBeenCalledTimes(change === 'same' ? 1 : 0);
});
