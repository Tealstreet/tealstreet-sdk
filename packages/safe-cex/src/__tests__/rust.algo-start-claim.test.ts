import { expect, it, vi } from 'vitest';

import { RustEngineExchange } from '../exchanges/rust/rust.exchange';
import { FrameStore } from '../store/frameStore';
import { OrderSide } from '../types';

vi.mock('../exchanges/rust/betaVenues', async (importOriginal) => {
  const { retainedRustPolicy } = await import('./reference/retainedRustPolicy');
  return retainedRustPolicy(await importOriginal<typeof import('../exchanges/rust/betaVenues')>());
});

// TEAL-49: a hosted mirror's watch takes the claim that rides beside `chaser:start`; a local engine has no watch.
it.each([
  [true, true],
  [false, false],
])('a mirror (%s) claims a chase start beside the emit: %s', (workerMirror, claimed) => {
  const exchange = new RustEngineExchange('bybit', { key: '', secret: '', workerMirror } as never, new FrameStore());
  try {
    const claim = { onConfirmed: vi.fn(), onUnconfirmed: vi.fn() } as { claimed?: boolean };
    exchange.emitter.emit('chaser:start', { symbol: 'BTCUSDT', side: OrderSide.Buy }, claim);
    expect(Boolean(claim.claimed)).toBe(claimed);
  } finally {
    exchange.dispose();
  }
});
