// @vitest-environment node
import { describe, expect, it } from 'vitest';

import { workerErrorProtectionTags } from './workerErrorProtectionTags';

describe('workerErrorProtectionTags', () => {
  it.each([
    ['unprotected', { worker_error_unprotected: true }],
    ['restored', { worker_error_restored: true }],
  ] as const)('retains the primitive %s fact across the native Error clone boundary', (protection, tags) => {
    const error = Object.freeze(Object.assign(new Error('replacement refused'), { protection }));
    const packet = structuredClone({ error, tags: workerErrorProtectionTags(error) });
    expect(packet.error).toBeInstanceOf(Error);
    expect(packet.error).not.toHaveProperty('protection');
    expect(packet.tags).toEqual(tags);
    expect(Object.isFrozen(error)).toBe(true);
  });

  it.each([null, undefined, 'UNPROTECTED: replacement refused', 1, true, {}])('does not infer protection from %j', (value) => {
    expect(workerErrorProtectionTags(value)).toEqual({});
  });

  it.each(['RESTORED', 'UNPROTECTED', 'true', true, false, 1, null, undefined, { private: 'account' }])(
    'ignores unknown protection values: %j', (protection) => {
      expect(workerErrorProtectionTags({ protection })).toEqual({});
    },
  );

  it.each([{}, { protection: 'unprotected' }])('omits the restored tag without a proven restore: %j', (error) => {
    expect(workerErrorProtectionTags(error)).not.toHaveProperty('worker_error_restored');
  });

  it('never emits arbitrary fields or throws on a foreign protection getter', () => {
    expect(workerErrorProtectionTags({ protection: 'unprotected', account: 'private-label', apiKey: 'synthetic-key' }))
      .toEqual({ worker_error_unprotected: true });
    const error = Object.defineProperty({}, 'protection', { get: () => { throw new Error('foreign getter'); } });
    expect(workerErrorProtectionTags(error)).toEqual({});
  });

  // TEAL-288: the page's venue-refusal grouping must not demote a write that partly landed.
  it.each([{ partialOrderIds: ['1'] }, { partialOrderCount: 2 }, { elements: [{ index: 0, status: 'placed' }] }])(
    'retains a partial effect across the native Error clone boundary: %j',
    (fields) => {
      const error = Object.assign(new Error('Order 2: Qty will be truncated to zero'), fields);
      const packet = structuredClone({ error, tags: workerErrorProtectionTags(error) });
      expect(packet.error).not.toHaveProperty(Object.keys(fields)[0]);
      expect(packet.tags).toEqual({ worker_error_partial: true });
    },
  );

  it.each([
    { partialOrderIds: [] },
    { partialOrderCount: 0 },
    { elements: [] },
    { partialOrderIds: 'private' },
    { partialOrderCount: '2' },
  ])('does not infer a partial effect from %j', (fields) => {
    expect(workerErrorProtectionTags(fields)).toEqual({});
  });

  it('carries both facts and survives a foreign partial getter', () => {
    expect(workerErrorProtectionTags({ protection: 'unprotected', partialOrderCount: 1 }))
      .toEqual({ worker_error_unprotected: true, worker_error_partial: true });
    const error = Object.defineProperty({ protection: 'unprotected' }, 'partialOrderIds', {
      get: () => {
        throw new Error('foreign getter');
      },
    });
    expect(workerErrorProtectionTags(error)).toEqual({ worker_error_unprotected: true });
  });

  describe('Bybit leverage risk-limit refusal', () => {
    const rejection = { kind: 'rejected', outcome: 'rejected', venueCode: '110013' } as const;
    const message = 'cannot set leverage [6600] gt maxLeverage [5000] by risk limit';
    const row = { index: 0, status: 'notSent', error: { ...rejection, message } } as const;
    const nativeError = (changes: Record<string, unknown> = {}) =>
      Object.assign(new Error(message), { ...rejection, command: 'setLeverage', elements: [row], ...changes });

    it('preserves explicit no-effect proof through a worker clone while retaining the journal fact', async () => {
      const { ExchangeError } = await import('@tealstreet/safe-cex-wasm/host');
      const error = Object.assign(new ExchangeError(message, { ...rejection, message, elements: [row] }), {
        command: 'setLeverage',
      });
      const packet = structuredClone({ error, tags: workerErrorProtectionTags(error) });
      expect(packet.error.message).toBe(message);
      expect(packet.error).not.toHaveProperty('elements');
      expect(error.elements).toEqual([row]);
      expect(packet.tags).toEqual({ worker_error_partial: true, worker_error_leverage_no_effect: true });
    });

    it.each([
      { command: 'placeOrders' },
      { kind: 'internal' },
      { venueCode: '110043' },
      { outcome: 'unknown' },
      { protection: 'restored' },
      { partialOrderIds: ['synthetic-id'] },
      { partialOrderCount: 1 },
      { elements: [] },
      { elements: [{ ...row, error: undefined }] },
      { elements: [{ ...row, error: { ...row.error, outcome: 'unknown' } }] },
      { elements: [{ ...row, error: { ...row.error, partial: { orderIds: ['synthetic-id'] } } }] },
      { elements: [{ ...row, error: { ...row.error, elements: [{ status: 'unknown' }] } }] },
      { elements: [{ ...row, error: { ...row.error, protection: 'restored' } }] },
      { elements: [{ ...row, status: 'unknown' }] },
      { elements: [{ ...row, status: 'applied' }] },
      { elements: [row, { index: 1, status: 'applied', effect: 'settings' }] },
    ])('retains conservative reporting without no-effect proof for %j', (changes) => {
      const tags = workerErrorProtectionTags(nativeError(changes));
      expect(tags).not.toHaveProperty('worker_error_leverage_no_effect');
      if (!('elements' in changes) || (Array.isArray(changes.elements) && changes.elements.length > 0)) {
        expect(tags).toHaveProperty('worker_error_partial', true);
      }
    });
  });
});
