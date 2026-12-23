// @vitest-environment node
import { afterEach, describe, expect, it, vi } from 'vitest';

import { BaseExchange } from '@tealstreet/safe-cex/src/exchanges/base';
import { FrameStore } from '@tealstreet/safe-cex/src/store/frameStore';
import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import { consumerFrame } from '@tealstreet/safe-cex/src/__tests__/cutover/consumerFrame';
import { createMockMarket } from './testMarket.fixture';
import { frameFedReady, ingestSourceFrame, isFrameFed } from './frameFed';

const exchanges: BaseExchange[] = [];
const exchange = () => {
  const value = new BaseExchange('bybit', { key: '', secret: '' }, new FrameStore());
  exchanges.push(value);
  return value;
};
afterEach(() => { for (const value of exchanges.splice(0)) value.dispose(); });

describe('native frame-fed exchange boundary', () => {
  it('refuses absent native members without asserting a parallel engine shape', async () => {
    const value = exchange();
    expect(isFrameFed(value)).toBe(false);
    expect(await frameFedReady(value)).toBe(false);
    expect(ingestSourceFrame(value, new ArrayBuffer(0), true)).toBe(false);
    Object.assign(value, { isFrameFed: true });
    expect(ingestSourceFrame(value, new ArrayBuffer(0), true)).toBe(false);
  });

  it.each([true, false])('preserves native section acceptance=%s and the source buffer', (accepted) => {
    const value = exchange();
    const ingest = vi.fn((buffer: ArrayBuffer, snapshot: boolean) => {
      if (!accepted) return false;
      value.store.ingest(new Frame(buffer), { snapshot });
      return true;
    });
    Object.assign(value, { isFrameFed: true, ingestSourceFrame: ingest });
    const market = createMockMarket();
    const buffer = consumerFrame({ markets: [market] });
    expect(ingestSourceFrame(value, buffer, true)).toBe(accepted);
    expect(ingest).toHaveBeenCalledExactlyOnceWith(buffer, true);
    expect(value.store.markets).toHaveLength(accepted ? 1 : 0);
  });

  it('reads native readiness and contains readiness failures', async () => {
    const value = exchange();
    Object.assign(value, { frameFedReady: Promise.resolve(true) });
    expect(await frameFedReady(value)).toBe(true);
    Object.assign(value, { frameFedReady: Promise.reject(new Error('Synthetic readiness failure')) });
    expect(await frameFedReady(value)).toBe(false);
  });
});
