import type { ExchangeAccountConfig, ExchangeLike } from '@tealstreet/cli-core';
import { afterAll, afterEach, beforeEach, expect, it, vi } from 'vitest';
import { join } from 'node:path';
import { removeTempConfigRoots, tempConfigRoot } from './deferred-test.fixture';

const factory = vi.hoisted(() => ({
  create:
    vi.fn<(account: ExchangeAccountConfig, overrides?: { builderFeeExempt?: boolean }) => Promise<ExchangeLike>>(),
  exempt: vi.fn<() => Promise<boolean>>(),
}));
vi.mock('@tealstreet/safe-cex/src/createExchangeFromAccount', () => ({ createExchangeFromAccount: factory.create }));
vi.mock('./auth', () => ({
  isLoggedIn: () => true,
  checkAndRefreshToken: async () => {},
  getProxyTokenFromConfig: () => 'synthetic-fixture',
}));
vi.mock('./builder-fee-policy', () => ({ readBuilderFeeExempt: factory.exempt }));
vi.mock('./logger', () => ({
  logger: { info() {}, warn() {}, error() {}, debug() {} },
  originalConsoleLog() {},
  originalConsoleWarn() {},
  originalConsoleError() {},
  isStdoutReservedForJson: () => false,
  writeAbovePrompt: (run: () => void) => run(),
}));

/** TEAL-571: every engine the CLI builds carries the server-resolved builder fee opt-out. */

beforeEach(() => {
  vi.resetModules();
  factory.create.mockReset().mockResolvedValue({ on() {}, dispose() {} } as unknown as ExchangeLike);
  factory.exempt.mockReset();
  const root = tempConfigRoot('cli-builder-fee-');
  vi.stubEnv('TEALSTREET_CONFIG_DIR', root);
  vi.stubEnv('TEALSTREET_CONFIG_FILE', join(root, 'config.json'));
});
afterAll(removeTempConfigRoots);
afterEach(() => vi.unstubAllEnvs());

const account = {
  name: 'hl',
  exchange: 'hyperliquid',
  apiKey: 'synthetic',
  apiSecret: 'synthetic',
} as ExchangeAccountConfig;

it.each([
  [true, { builderFeeExempt: true, confirmPlacements: true }],
  [false, { builderFeeExempt: false, confirmPlacements: true }],
])('builds the engine with builderFeeExempt=%s', async (exempt, overrides) => {
  factory.exempt.mockResolvedValue(exempt);
  const { createStandalonePlatformAdapter } = await import('./platform-adapter');
  await createStandalonePlatformAdapter().createExchange(account);
  expect(factory.create).toHaveBeenCalledWith(account, overrides);
});
