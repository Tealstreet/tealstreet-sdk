import { describe, expect, it } from 'vitest';

import { decodeWorkerOrderIds, encodeWorkerOrderIds } from './exchanges/clientOrderId';
import { roundedSizesOf, withRoundedSizes } from './roundedSizes';

const size = { index: 0, symbol: 'DOGEUSDT', entered: 1.5, rounded: 1 };

describe('rounded sizes on an answer (TEAL-1400)', () => {
  it('ride the order IDs without changing them for existing callers', () => {
    const ids = withRoundedSizes(['a'], [size]);
    expect(roundedSizesOf(ids)).toEqual([size]);
    expect(ids).toEqual(['a']);
    expect(Object.keys(ids)).toEqual(['0']);
    expect(JSON.stringify(ids)).toBe('["a"]');
    expect(roundedSizesOf({ orderIds: ids, clientOrderId: 'c' })).toEqual([size]);
  });

  it('survive the amend answer of a worker', () => {
    const ids = withRoundedSizes(['a'], [size]);
    expect(roundedSizesOf(encodeWorkerOrderIds(ids))).toEqual([size]);
    const answer = withRoundedSizes(JSON.parse(JSON.stringify(encodeWorkerOrderIds(ids))), [size]);
    expect(roundedSizesOf(decodeWorkerOrderIds(answer))).toEqual([size]);
  });

  it('are empty when nothing was rounded or a sender wrote something else', () => {
    expect(roundedSizesOf(['a'])).toEqual([]);
    expect(roundedSizesOf(undefined)).toEqual([]);
    expect(roundedSizesOf(withRoundedSizes(['a'], undefined))).toEqual([]);
    expect(roundedSizesOf(withRoundedSizes(['a'], [{ ...size, rounded: 'one' }, null]))).toEqual([]);
  });
});
