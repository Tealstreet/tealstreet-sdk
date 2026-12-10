import { describe, expect, it } from 'vitest';

import {
  DEFAULT_ENFORCED_RISK_MODE,
  plannedStopFor,
  resolveEnforcedRiskAccount,
  withEnforcedRiskDefaults,
} from './enforcedRiskSettings';

describe('enforced risk settings', () => {
  it('defaults to off at 1% of adjusted balance with a 5 bps buffer', () => {
    expect(withEnforcedRiskDefaults(undefined)).toEqual({
      enabled: false,
      maxLoss: { kind: 'percentOfAdjustedBalance', value: 1 },
      bufferBps: 5,
      accountOverrides: {},
    });
    expect(withEnforcedRiskDefaults(null)).toBe(DEFAULT_ENFORCED_RISK_MODE);
  });

  it('falls back field by field, keeping the valid ones', () => {
    expect(
      withEnforcedRiskDefaults({
        enabled: true,
        maxLoss: { kind: 'amount', value: -5 },
        bufferBps: 12,
        accountOverrides: {
          main: { maxLoss: { kind: 'amount', value: 250 } },
          scalps: { exempt: true },
          broken: { maxLoss: { kind: 'percentOfAdjustedBalance', value: 400 } },
        },
      }),
    ).toEqual({
      enabled: true,
      maxLoss: { kind: 'percentOfAdjustedBalance', value: 1 },
      bufferBps: 12,
      accountOverrides: { main: { maxLoss: { kind: 'amount', value: 250 } }, scalps: { exempt: true } },
    });
    expect(withEnforcedRiskDefaults({ enabled: 'yes', bufferBps: Infinity }).enabled).toBe(false);
    expect(withEnforcedRiskDefaults({ bufferBps: 5_000 }).bufferBps).toBe(5);
  });

  it('resolves one account: off, exempt, its override, else the global max loss', () => {
    const settings = withEnforcedRiskDefaults({
      enabled: true,
      maxLoss: { kind: 'amount', value: 100 },
      accountOverrides: { scalps: { exempt: true }, big: { maxLoss: { kind: 'amount', value: 500 } } },
    });
    expect(resolveEnforcedRiskAccount({ ...settings, enabled: false }, 'big')).toEqual({ kind: 'off' });
    expect(resolveEnforcedRiskAccount(settings, 'scalps')).toEqual({ kind: 'exempt' });
    expect(resolveEnforcedRiskAccount(settings, 'big')).toEqual({
      kind: 'enforced',
      maxLoss: { kind: 'amount', value: 500 },
      bufferBps: 5,
    });
    expect(resolveEnforcedRiskAccount(settings, 'renamed')).toEqual({
      kind: 'enforced',
      maxLoss: { kind: 'amount', value: 100 },
      bufferBps: 5,
    });
  });

  it('keeps an override for any account name, and resolves only own entries', () => {
    const settings = withEnforcedRiskDefaults(
      JSON.parse('{"enabled":true,"accountOverrides":{"__proto__":{"exempt":true}}}') as unknown,
    );
    expect(Object.hasOwn(settings.accountOverrides, '__proto__')).toBe(true);
    expect(Object.getPrototypeOf(settings.accountOverrides)).toBe(Object.prototype);
    expect(JSON.parse(JSON.stringify(settings)).accountOverrides).toEqual(JSON.parse('{"__proto__":{"exempt":true}}'));
    expect(resolveEnforcedRiskAccount(settings, '__proto__')).toEqual({ kind: 'exempt' });
    expect(resolveEnforcedRiskAccount(settings, 'toString')).toMatchObject({ kind: 'enforced' });
  });

  it('reads a planned stop per account, symbol and side', () => {
    const planned = { main: { BTCUSDT: { long: 59_000, short: Number.NaN } } };
    expect(plannedStopFor(planned, 'main', 'BTCUSDT', 'long')).toBe(59_000);
    expect(plannedStopFor(planned, 'main', 'BTCUSDT', 'short')).toBeUndefined();
    expect(plannedStopFor(undefined, 'main', 'BTCUSDT', 'long')).toBeUndefined();
  });
});
