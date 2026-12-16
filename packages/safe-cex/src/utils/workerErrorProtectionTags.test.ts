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
});
