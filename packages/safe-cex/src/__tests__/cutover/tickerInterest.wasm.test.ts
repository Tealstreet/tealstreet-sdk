// @vitest-environment node
import type { Transport } from '@tealstreet/safe-cex-wasm/host';

import { afterEach, expect, it, vi } from 'vitest';

import { DEFAULT_COMMAND_TIMEOUT_MS } from '@tealstreet/safe-cex-wasm/host';
import { loadNodeEngine } from '../../exchanges/rust/loadNodeEngine';
import { RustEngineExchange, setRustEngineTransport, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { realVenue } from './realVenue';

const cleanups: Array<() => void> = [];
afterEach(() => {
  cleanups
    .splice(0)
    .reverse()
    .forEach((cleanup) => cleanup());
});

/** A public-only engine on recorded data, with the ticker subscriptions it sends and the errors it reports. */
const open = async (venue: 'bybit' | 'bybitinverse' | 'bitget', interest?: string[]) => {
  vi.spyOn(console, 'error').mockImplementation(() => {});
  vi.spyOn(console, 'trace').mockImplementation(() => {});
  const recorded = realVenue(venue);
  cleanups.push(() => recorded.dispose());
  const tickerSubscribes: string[] = [];
  const commandWaits: Array<() => void> = [];
  const transport: Transport = {
    ...recorded.transport,
    connect(url, handlers) {
      const socket = recorded.transport.connect(url, handlers);
      return {
        close: () => socket.close(),
        send(text) {
          if (/"subscribe"/.test(text) && /ticker/.test(text)) tickerSubscribes.push(text);
          socket.send(text);
        },
      };
    },
    // Only a command waiting for its answer waits this long; the test ends that wait itself.
    setTimeout(fn, ms) {
      if (ms > DEFAULT_COMMAND_TIMEOUT_MS - 5_000 && ms <= DEFAULT_COMMAND_TIMEOUT_MS) commandWaits.push(fn);
      return recorded.transport.setTimeout!(fn, ms);
    },
  };
  setWasmEngineLoader(loadNodeEngine);
  setRustEngineTransport(() => transport);
  const exchange = new RustEngineExchange(venue, recorded.options, new FrameStore());
  cleanups.push(() => exchange.dispose());
  const errors: string[] = [];
  exchange.on('error', (error: unknown) => errors.push(String(error)));
  if (interest) expect(exchange.setTickerInterest(interest)).toBe(true);
  await exchange.start();
  return { exchange, tickerSubscribes, commandWaits, errors };
};

// TEALSTREET-NEXT-FGD: the engine never answers this command, so the host reported a timeout two minutes later.
it.each(['bybit', 'bybitinverse', 'bitget'] as const)(
  '%s streams no ticker for an empty interest and leaves no command waiting',
  async (venue) => {
    const streamed = await open(venue);
    await vi.waitFor(() => expect(streamed.tickerSubscribes.length).toBeGreaterThan(0), { timeout: 5000 });

    const named = await open(venue, []);
    // As long as the engine above needed to subscribe, several times over.
    await new Promise((resolve) => setTimeout(resolve, 1500));
    expect(named.tickerSubscribes).toEqual([]);
    named.commandWaits.forEach((expire) => expire());
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(named.errors).toEqual([]);
  },
  20_000,
);
