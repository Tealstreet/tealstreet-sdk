import { describe, expect, it } from 'vitest';

import refusals from '../../__tests__/fixtures/twap-slice-refusals.json';
import { twapSliceMinimumError } from './twapSlicePlan';

const error = (plan: Partial<Parameters<typeof twapSliceMinimumError>[0]>) =>
  twapSliceMinimumError({
    symbol: 'BTCUSDT',
    size: 0.001,
    ordersCount: 1000,
    randomnessPercentage: 0,
    step: 0.001,
    minimum: 0.001,
    ...plan,
  });

describe('twapSliceMinimumError', () => {
  it('refuses the reported plan and names the largest count it can fund', () => {
    expect(error({})).toBe(
      'TWAP BTCUSDT rejected: each slice would be 0.000001, below the minimum 0.001; use 1 slice or a larger size',
    );
    expect(error({ size: 0.01 })).toContain('use at most 10 slices or a larger size');
  });

  it('names the total size when no count can work', () => {
    expect(error({ size: 0.0005, ordersCount: 3 })).toContain('use a total size of at least 0.003 for 3 slices');
  });

  it('rounds a value minimum up to the step, as slices are sent floored to it', () => {
    expect(error({ size: 0.1, ordersCount: 2, minimum: 0.0504 })).toBe(
      'TWAP BTCUSDT rejected: each slice would be 0.05, below the minimum 0.051; use 1 slice or a larger size',
    );
    expect(error({ size: 0.102, ordersCount: 2, minimum: 0.0504 })).toBeNull();
  });

  it('judges the smallest slice randomness can draw', () => {
    expect(error({ size: 0.002, ordersCount: 2 })).toBeNull();
    expect(error({ size: 0.002, ordersCount: 2, randomnessPercentage: 50 })).toContain('the smallest slice could be');
    expect(error({ size: 0.002, ordersCount: 2, randomnessPercentage: 100 })).toContain('reduce randomness');
  });

  it('passes a plan when the limits are unknown', () => {
    expect(error({ step: 0, minimum: 0 })).toBeNull();
    expect(error({ step: Number.NaN, minimum: Number.NaN })).toBeNull();
  });

  // The hosted server's native text runs the same file (`sdk-rs/algos/twap/tests/twap.rs`).
  it.each(refusals)('says what a hosted server says: $refusal', ({ plan, refusal }) => {
    expect(twapSliceMinimumError(plan)).toBe(refusal);
  });
});
