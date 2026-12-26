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
  it.each([
    { partialOrderIds: ['1'] },
    { partialOrderCount: 2 },
    { elements: [{ index: 0, status: 'placed' }] },
    { elements: [{ index: 0, status: 'applied', effect: 'cancel' }, { index: 1, status: 'notSent' }] },
  ])(
    'retains a partial effect across the native Error clone boundary: %j',
    (fields) => {
      const error = Object.assign(new Error('Order 2: Qty will be truncated to zero'), fields);
      const packet = structuredClone({ error, tags: workerErrorProtectionTags(error) });
      expect(packet.error).not.toHaveProperty(Object.keys(fields)[0]);
      expect(packet.tags).toEqual({ worker_error_partial: true });
    },
  );

  // TEAL-807: a lone lost amend is Unknown, not partly landed; its outcome already says so.
  it.each([
    [[{ index: 0, status: 'unknown', error: { message: 'HTTP transport request failed (cause: disconnect)', kind: 'network', outcome: 'unknown' } }]],
    [[{ index: 0, status: 'notSent' }, { index: 1, status: 'unknown', error: { outcome: 'unknown' } }]],
  ])('does not call an element journal with nothing landed partial: %j', (elements) => {
    const error = Object.assign(new Error('HTTP transport request failed (cause: disconnect)'), { outcome: 'unknown', elements });
    expect(workerErrorProtectionTags(error)).toEqual({});
  });

  it.each([
    [[{ index: 0, status: 'applied', effect: 'cancel' }, { index: 1, status: 'unknown', error: { outcome: 'unknown' } }]],
    [[{ index: 0, status: 'unknown', error: { outcome: 'unknown' } }, { index: 1, status: 'placed', orderIds: [] }]],
  ])('keeps a landed element beside an Unknown one partial: %j', (elements) => {
    expect(workerErrorProtectionTags({ outcome: 'unknown', elements })).toEqual({ worker_error_partial: true });
  });

  it.each([
    { partialOrderIds: [] },
    { partialOrderCount: 0 },
    { elements: [] },
    { elements: [null, 'placed', { status: 'Placed' }] },
    // TEAL-804: an amend whose order read timed out reports its plan rows, all unsent.
    { elements: [{ index: 0, status: 'notSent' }, { index: 1, status: 'notSent', error: { outcome: 'notSent' } }] },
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

    it('preserves explicit no-effect proof through a worker clone; the lone refused row is not partial', async () => {
      const { ExchangeError } = await import('@tealstreet/safe-cex-wasm/host');
      const error = Object.assign(new ExchangeError(message, { ...rejection, message, elements: [row] }), {
        command: 'setLeverage',
      });
      const packet = structuredClone({ error, tags: workerErrorProtectionTags(error) });
      expect(packet.error.message).toBe(message);
      expect(packet.error).not.toHaveProperty('elements');
      expect(error.elements).toEqual([row]);
      expect(packet.tags).toEqual({ worker_error_leverage_no_effect: true });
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
      // TEAL-807: partial only where some write landed (IDs, a count, or a placed/applied row).
      const elements = 'elements' in changes ? changes.elements : [row];
      const landed =
        ('partialOrderIds' in changes && Array.isArray(changes.partialOrderIds) && changes.partialOrderIds.length > 0) ||
        ('partialOrderCount' in changes && typeof changes.partialOrderCount === 'number' && changes.partialOrderCount > 0) ||
        (Array.isArray(elements) && elements.some((element) => element.status === 'placed' || element.status === 'applied'));
      if (landed) expect(tags).toHaveProperty('worker_error_partial', true);
      else expect(tags).not.toHaveProperty('worker_error_partial');
    });
  });
});
