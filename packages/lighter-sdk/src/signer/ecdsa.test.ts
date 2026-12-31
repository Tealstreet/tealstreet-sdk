import { getCryptoApi } from '@tealstreet/poseidon-crypto';
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { TransactionClient } from '../client/transaction-client';
import { ecdsaLighterPublicKey, ecdsaSignLighterMessage, ecdsaSignLighterTxHash, lighterApiKeyType } from './ecdsa';
import vectors from './fixtures/lighter-go-ecdsa.json';
import { ensureWasmInitialized, generateKeyPair } from './key-manager';

const vector = (name: string) => {
  const found = vectors.transactions.find((tx) => tx.name === name);
  if (!found) throw new Error(`missing vector ${name}`);
  return found;
};

describe('lighterApiKeyType', () => {
  it.each([
    ['a'.repeat(80), 'schnorr'],
    [`0x${'A'.repeat(80)}`, 'schnorr'],
    ['b'.repeat(64), 'ecdsa'],
    [`0x${'b'.repeat(64)}`, 'ecdsa'],
    [` ${'b'.repeat(64)}\n`, undefined],
    ['b'.repeat(63), undefined],
    ['b'.repeat(66), undefined],
    ['g'.repeat(64), undefined],
    ['', undefined],
  ])('classifies %j as %s', (key, expected) => {
    expect(lighterApiKeyType(key)).toBe(expected);
  });
});

describe('ECDSA signing against lighter-go vectors', () => {
  it('derives the registered compressed public key', () => {
    expect(ecdsaLighterPublicKey(vectors.privateKey)).toBe(vectors.publicKey);
    expect(ecdsaLighterPublicKey(`0x${vectors.privateKey}`)).toBe(vectors.publicKey);
  });

  it.each(vectors.transactions.map((tx) => [tx.name, tx] as const))(
    'signs the %s tx hash byte-for-byte as lighter-go',
    (_name, tx) => {
      const signature = ecdsaSignLighterTxHash(tx.txHash, vectors.privateKey);
      expect(signature).toBe(tx.signature);
      expect(Buffer.from(signature, 'hex').toString('base64')).toBe(tx.txInfo.Sig);
    },
  );

  it('signs the auth token message as lighter-go ConstructAuthToken', () => {
    const message = `${vectors.authToken.deadline}:${vectors.accountIndex}:${vectors.apiKeyIndex}`;
    expect(`${message}:${ecdsaSignLighterMessage(message, vectors.privateKey)}`).toBe(vectors.authToken.token);
  });

  it('refuses a malformed key or hash without echoing the key', () => {
    const badKey = `${vectors.privateKey.slice(0, 62)}zz`;
    expect(() => ecdsaSignLighterTxHash(vectors.transactions[0].txHash, badKey)).toThrow(
      'Lighter ECDSA private key must be 64 hex characters',
    );
    try {
      ecdsaSignLighterTxHash(vectors.transactions[0].txHash, badKey);
    } catch (error) {
      expect(String(error)).not.toContain(badKey.slice(0, 16));
    }
    expect(() => ecdsaSignLighterTxHash('00'.repeat(32), vectors.privateKey)).toThrow('40 bytes');
  });
});

describe('TransactionClient with an ECDSA API key', () => {
  beforeAll(async () => {
    await ensureWasmInitialized();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  const client = (nonce: number) => {
    // Builders stamp expiredAt as now + 10 minutes; pin now so it equals the vectors'.
    vi.useFakeTimers();
    vi.setSystemTime(vectors.expiredAt - 10 * 60 * 1000);
    return new TransactionClient({
      httpClient: { getNextNonce: vi.fn().mockResolvedValue(BigInt(nonce)) } as any,
      crypto: getCryptoApi(),
      chainId: vectors.chainId,
      privateKey: `0x${vectors.privateKey}`,
      accountIndex: BigInt(vectors.accountIndex),
      apiKeyIndex: vectors.apiKeyIndex,
    });
  };

  const limitOrder = {
    orderId: 1234567n,
    marketId: 1,
    isBuy: true,
    price: 350000n,
    amount: 1000n,
    orderType: 'limit' as const,
    timeInForce: 'GoodTillCancel' as const,
    orderExpiry: 1767800000000n,
  };

  it('signs a create order', async () => {
    const tx = await client(11).getCreateOrderTransaction(limitOrder);
    expect(tx.signature).toBe(vector('create_order').signature);
  });

  it('signs a create order carrying builder attributes', async () => {
    const tx = await client(12).getCreateOrderTransaction({
      ...limitOrder,
      integratorAccountIndex: 281474976710654n,
      integratorTakerFee: 50,
      integratorMakerFee: 20,
    });
    expect(tx.signature).toBe(vector('create_order_builder').signature);
  });

  it('signs a cancel', async () => {
    const tx = await client(14).getCancelOrderTransaction({ orderId: 1234567n, marketId: 1 });
    expect(tx.signature).toBe(vector('cancel_order').signature);
  });

  it('signs a leverage update', async () => {
    const tx = await client(15).getUpdateLeverageTransaction({ marketId: 1, leverage: 20, marginMode: 0 });
    expect(tx.signature).toBe(vector('update_leverage').signature);
  });

  it('signs the builder-fee approval', async () => {
    const tx = await client(0).getApproveIntegratorTransaction({
      integratorAccountIndex: 281474976710654n,
      maxPerpsTakerFee: 500,
      maxPerpsMakerFee: 500,
      maxSpotTakerFee: 0,
      maxSpotMakerFee: 0,
      approvalExpiry: 1797000000000n,
      nonce: 17n,
    });
    expect(tx.signature).toBe(vector('approve_integrator').signature);
  });

  it('builds the auth token', async () => {
    const token = await client(0).getAuthToken(BigInt(vectors.authToken.deadline));
    expect(token).toBe(vectors.authToken.token);
  });
});

describe('TransactionClient with a standard (Schnorr) API key', () => {
  beforeAll(async () => {
    await ensureWasmInitialized();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('keeps the Schnorr path: same tx hash as the ECDSA vector, an 80-byte signature that verifies', async () => {
    const keys = await generateKeyPair();
    const crypto = getCryptoApi();
    const schnorrSign = vi.spyOn(crypto, 'schnorrSign');
    vi.useFakeTimers();
    vi.setSystemTime(vectors.expiredAt - 10 * 60 * 1000);
    const txClient = new TransactionClient({
      httpClient: { getNextNonce: vi.fn().mockResolvedValue(14n) } as any,
      crypto,
      chainId: vectors.chainId,
      privateKey: keys.privateKey,
      accountIndex: BigInt(vectors.accountIndex),
      apiKeyIndex: vectors.apiKeyIndex,
    });

    const tx = await txClient.getCancelOrderTransaction({ orderId: 1234567n, marketId: 1 });

    // The signed hash is key-type independent; only the final signature step differs.
    expect(crypto.poseidon2HashFp5(tx.data)).toBe(vector('cancel_order').txHash);
    expect(schnorrSign).toHaveBeenCalledExactlyOnceWith(tx.data, keys.privateKey);
    expect(tx.signature).toHaveLength(160);
    expect(crypto.schnorrVerify(tx.data, keys.publicKey, tx.signature)).toBe(true);
    schnorrSign.mockRestore();
  });

  it('keeps the Schnorr auth token: padded message hash, 80-byte signature', async () => {
    const keys = await generateKeyPair();
    const txClient = new TransactionClient({
      httpClient: {} as any,
      crypto: getCryptoApi(),
      chainId: vectors.chainId,
      privateKey: keys.privateKey,
      accountIndex: BigInt(vectors.accountIndex),
      apiKeyIndex: vectors.apiKeyIndex,
    });
    const message = `${vectors.authToken.deadline}:${vectors.accountIndex}:${vectors.apiKeyIndex}`;
    const token = await txClient.getAuthToken(BigInt(vectors.authToken.deadline));
    const signature = token.slice(message.length + 1);
    expect(token.startsWith(`${message}:`)).toBe(true);
    expect(signature).toHaveLength(160);
    const ascii = Buffer.from(message).toString('hex');
    const padded = ascii.padEnd(Math.ceil(ascii.length / 16) * 16, '0');
    expect(getCryptoApi().schnorrVerify(padded, keys.publicKey, signature)).toBe(true);
  });
});
