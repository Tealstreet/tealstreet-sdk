// Rule 5: update display pins only; typed refusal, ownership and no-send assertions stay intact.
import type { ExchangeName, ExchangeOptions, RemoteSigner } from '../../types';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { exchangeMetadata } from '../../exchangeMetadata';
import { exchangeRegistry } from '../../exchanges/registry';
import { assertBetaAccount, remoteSignerPending } from '../../exchanges/rust/betaVenues';
import { deriveRemoteSigningPolicy } from '../../exchanges/rust/construction';
import { runsOnRustEngine, RUST_VENUES, RustEngineExchange } from '../../exchanges/rust/rust.exchange';
import { createExchange } from '../../index';
import { virtualClock } from '../../utils/virtualClock';

const remoteSigner: RemoteSigner = {
  sign: async () => ({ id: 'never-called' }),
  isAvailable: () => true,
  onAvailabilityChange: () => () => {},
};

// exchange-server's hosted shape: the browser holds the secret and signs every request.
const hosted = (extra: Partial<ExchangeOptions> = {}): ExchangeOptions => ({
  key: ['organizations', 'fixture', 'apiKeys', 'hosted'].join('/'),
  secret: '',
  remoteSigner,
  privateOnly: true,
  engine: 'rust',
  ...extra,
});

describe('Rust-only hosted account selection', () => {
  afterEach(() => vi.restoreAllMocks());
  it('never selects a TypeScript engine for an IN name', () => {
    for (const name of RUST_VENUES) expect(runsOnRustEngine(name, hosted())).toBe(true);
  });
  it('constructs only declared delegated providers, otherwise refuses before I/O', async () => {
    vi.spyOn(virtualClock, 'start').mockResolvedValue(undefined as never);
    for (const name of RUST_VENUES) {
      // Derive is private only with its owner wallet (the Application ID).
      const options = hosted({
        passphrase: 'hosted-passphrase',
        ...(name === 'derive' && { applicationId: '0x2222222222222222222222222222222222222222' }),
      });
      // A family whose remote-signer adapter cannot sign yet (Derive, TEAL-492) is refused too.
      if (deriveRemoteSigningPolicy(name)?.enabled === true && !remoteSignerPending(name)) {
        const exchange = await createExchange(name, options);
        expect(exchange).toBeInstanceOf(RustEngineExchange);
        exchange.dispose();
      } else {
        expect(() => assertBetaAccount(name, options)).toThrow(
          `${exchangeMetadata[name].prettyName} isn’t available for server trading yet. Use browser trading for this exchange.`,
        );
        await expect(createExchange(name, options)).rejects.toMatchObject({ kind: 'unsupported', outcome: 'notSent' });
      }
    }
  });
  it('web registry loads Rust for every IN name', async () => {
    for (const name of RUST_VENUES) expect(await exchangeRegistry[name]()).toBe(RustEngineExchange);
  });
});
