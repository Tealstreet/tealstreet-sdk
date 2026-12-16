import { describe, expect, it } from 'vitest';

import {
  DEFAULT_ENFORCED_RISK_MODE,
  enforcedRiskMaxLossValueError,
  enforcedRiskMaxLossValueFor,
  enforcedRiskMinStopDistanceError,
  parseEnforcedRiskMaxLoss,
  plannedStopFor,
  resolveEnforcedRiskAccount,
  withEnforcedRiskDefaults,
} from './enforcedRiskSettings';

describe('enforced risk settings', () => {
  it('defaults to off at 1% of adjusted balance with a 5 bps buffer and a 0.5% auto stop floor', () => {
    expect(withEnforcedRiskDefaults(undefined)).toEqual({
      enabled: false,
      maxLoss: { kind: 'percentOfAdjustedBalance', value: 1 },
      maxLossByKind: { percentOfAdjustedBalance: 1 },
      bufferBps: 5,
      minStopDistancePct: 0.5,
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
      maxLossByKind: { percentOfAdjustedBalance: 1 },
      bufferBps: 12,
      minStopDistancePct: 0.5,
      accountOverrides: {
        main: { maxLoss: { kind: 'amount', value: 250 } },
        scalps: { exempt: true },
      },
    });
    expect(withEnforcedRiskDefaults({ enabled: 'yes', bufferBps: Infinity }).enabled).toBe(false);
    expect(withEnforcedRiskDefaults({ bufferBps: 5_000 }).bufferBps).toBe(5);
  });

  it('remembers one value per kind, and the active max loss always wins for its own kind', () => {
    const stored = withEnforcedRiskDefaults({
      maxLoss: { kind: 'amount', value: 1000 },
      maxLossByKind: { percentOfAdjustedBalance: 2, amount: 50 },
      accountOverrides: {
        main: { maxLoss: { kind: 'percentOfAdjustedBalance', value: 3 }, maxLossByKind: { amount: 400 } },
      },
    });
    expect(stored.maxLossByKind).toEqual({ percentOfAdjustedBalance: 2, amount: 1000 });
    expect(stored.accountOverrides.main).toEqual({
      maxLoss: { kind: 'percentOfAdjustedBalance', value: 3 },
      maxLossByKind: { percentOfAdjustedBalance: 3, amount: 400 },
    });
  });

  it('drops a remembered value its kind cannot hold instead of reading it as the other kind', () => {
    const stored = withEnforcedRiskDefaults({
      maxLoss: { kind: 'amount', value: 1000 },
      maxLossByKind: { percentOfAdjustedBalance: 1000, amount: 'lots' },
    });
    expect(stored.maxLossByKind).toEqual({ amount: 1000 });
    expect(
      withEnforcedRiskDefaults({ maxLoss: { kind: 'amount', value: 1000 }, maxLossByKind: [5] }).maxLossByKind,
    ).toEqual({
      amount: 1000,
    });
  });

  it('falls back to the remembered percent when the active max loss is unreadable', () => {
    const stored = withEnforcedRiskDefaults({
      maxLoss: { kind: 'amount', value: 0 },
      maxLossByKind: { percentOfAdjustedBalance: 2, amount: 300 },
    });
    expect(stored.maxLoss).toEqual({ kind: 'percentOfAdjustedBalance', value: 2 });
    expect(stored.maxLossByKind).toEqual({ percentOfAdjustedBalance: 2, amount: 300 });
  });

  it('keeps an exempt account remembered values, and parses its own output unchanged', () => {
    const raw = {
      enabled: true,
      maxLoss: { kind: 'amount', value: 1000 },
      maxLossByKind: { percentOfAdjustedBalance: 2 },
      accountOverrides: {
        scalps: { exempt: true, maxLossByKind: { amount: 75, percentOfAdjustedBalance: 400 } },
        bare: { exempt: true, maxLossByKind: {} },
      },
    };
    const stored = withEnforcedRiskDefaults(raw);
    expect(stored.accountOverrides).toEqual({
      scalps: { exempt: true, maxLossByKind: { amount: 75 } },
      bare: { exempt: true },
    });
    expect(withEnforcedRiskDefaults(JSON.parse(JSON.stringify(stored)) as unknown)).toEqual(stored);
  });

  it('starts a kind from its remembered value, never the other kind number', () => {
    // $1000 -> % -> $: percent was never set, so it starts at 1%, and the amount comes back as 1000
    const byKind = { amount: 1000 };
    expect(enforcedRiskMaxLossValueFor('percentOfAdjustedBalance', byKind, 250_000)).toBe(1);
    expect(enforcedRiskMaxLossValueFor('amount', { ...byKind, percentOfAdjustedBalance: 1 }, 250_000)).toBe(1000);
    expect(enforcedRiskMaxLossValueFor('percentOfAdjustedBalance', { percentOfAdjustedBalance: 2.5 })).toBe(2.5);
    expect(enforcedRiskMaxLossValueFor('percentOfAdjustedBalance', { percentOfAdjustedBalance: 1000 })).toBe(1);
  });

  it('starts a first-time amount at 1% of the adjusted balance, in whole units, or leaves it empty', () => {
    expect(enforcedRiskMaxLossValueFor('amount', { percentOfAdjustedBalance: 1 }, 12_345.67)).toBe(123);
    expect(enforcedRiskMaxLossValueFor('amount', { percentOfAdjustedBalance: 1 }, 99.6)).toBe(1);
    expect(enforcedRiskMaxLossValueFor('amount', { percentOfAdjustedBalance: 1 }, 30)).toBeUndefined();
    expect(enforcedRiskMaxLossValueFor('amount', { percentOfAdjustedBalance: 1 }, 40)).toBeUndefined();
    expect(enforcedRiskMaxLossValueFor('amount', { amount: -5 }, 10_000)).toBe(100);
    expect(enforcedRiskMaxLossValueFor('amount', { percentOfAdjustedBalance: 1 }, null)).toBeUndefined();
    expect(enforcedRiskMaxLossValueFor('amount', undefined, undefined)).toBeUndefined();
    expect(enforcedRiskMaxLossValueFor('amount', undefined, -500)).toBeUndefined();
  });

  it('validates a value per kind: percent in (0, 100], amount above 0', () => {
    expect(enforcedRiskMaxLossValueError('percentOfAdjustedBalance', 100)).toBeUndefined();
    expect(enforcedRiskMaxLossValueError('percentOfAdjustedBalance', 100.01)).toBe('overHundredPercent');
    expect(enforcedRiskMaxLossValueError('amount', 1000)).toBeUndefined();
    expect(enforcedRiskMaxLossValueError('amount', 0)).toBe('notPositive');
    expect(enforcedRiskMaxLossValueError('percentOfAdjustedBalance', -1)).toBe('notPositive');
    expect(enforcedRiskMaxLossValueError('amount', null)).toBe('required');
    expect(enforcedRiskMaxLossValueError('amount', Number.NaN)).toBe('required');
    expect(parseEnforcedRiskMaxLoss({ kind: 'amount', value: Infinity })).toBeUndefined();
    expect(parseEnforcedRiskMaxLoss({ kind: 'percentOfAdjustedBalance', value: 1000 })).toBeUndefined();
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
      minStopDistancePct: 0.5,
    });
    expect(resolveEnforcedRiskAccount(settings, 'renamed')).toEqual({
      kind: 'enforced',
      maxLoss: { kind: 'amount', value: 100 },
      bufferBps: 5,
      minStopDistancePct: 0.5,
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

  it('reads the auto stop floor globally and per account, a bad value falling back alone (TEAL-737)', () => {
    const settings = withEnforcedRiskDefaults({
      enabled: true,
      minStopDistancePct: 1.25,
      accountOverrides: {
        tight: { maxLoss: { kind: 'amount', value: 50 }, minStopDistancePct: 0 },
        broken: { maxLoss: { kind: 'amount', value: 50 }, minStopDistancePct: 80 },
      },
    });
    expect(settings.minStopDistancePct).toBe(1.25);
    expect(settings.accountOverrides.broken).toEqual({ maxLoss: { kind: 'amount', value: 50 } });
    expect(resolveEnforcedRiskAccount(settings, 'tight')).toMatchObject({ minStopDistancePct: 0 });
    expect(resolveEnforcedRiskAccount(settings, 'broken')).toMatchObject({ minStopDistancePct: 1.25 });
    expect(resolveEnforcedRiskAccount(settings, 'other')).toMatchObject({ minStopDistancePct: 1.25 });
    for (const bad of [-0.1, 50.01, Infinity, Number.NaN, '1']) {
      expect(withEnforcedRiskDefaults({ minStopDistancePct: bad }).minStopDistancePct).toBe(0.5);
    }
    // a settings value built before the floor existed still resolves to the default, which is on
    const { minStopDistancePct: _, ...older } = settings;
    expect(resolveEnforcedRiskAccount(older, 'other')).toMatchObject({ minStopDistancePct: 0.5 });
    expect(enforcedRiskMinStopDistanceError(0)).toBeUndefined();
    expect(enforcedRiskMinStopDistanceError(50)).toBeUndefined();
    expect(enforcedRiskMinStopDistanceError(-1)).toBe('negative');
    expect(enforcedRiskMinStopDistanceError(51)).toBe('overMax');
    expect(enforcedRiskMinStopDistanceError(undefined)).toBe('required');
  });

  it('reads a planned stop per account, symbol and side', () => {
    const planned = { main: { BTCUSDT: { long: 59_000, short: Number.NaN } } };
    expect(plannedStopFor(planned, 'main', 'BTCUSDT', 'long')).toBe(59_000);
    expect(plannedStopFor(planned, 'main', 'BTCUSDT', 'short')).toBeUndefined();
    expect(plannedStopFor(undefined, 'main', 'BTCUSDT', 'long')).toBeUndefined();
  });
});
