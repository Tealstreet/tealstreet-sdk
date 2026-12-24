/**
 * Lighter ECDSA (secp256k1) API keys.
 *
 * Lighter issues two API key types. The standard key is a 40-byte ECgFp5 scalar
 * (80 hex characters) signed with Schnorr; an ECDSA key is a 32-byte secp256k1
 * scalar (64 hex characters). Both sign the same 40-byte Poseidon2 tx hash, so
 * only the final step differs, as in lighter-go's `ECDSAKeyManager`:
 *
 * - a transaction signs keccak256("\x19Ethereum Signed Message:\n40" || txHash);
 * - the auth token signs the personal_sign digest of its raw ASCII message;
 * - the signature is the 64-byte `r || s` (RFC6979, low-s), with no recovery id.
 *
 * @module ecdsa
 */

import { secp256k1 } from '@noble/curves/secp256k1.js';
import { keccak_256 } from '@noble/hashes/sha3.js';

export type LighterApiKeyType = 'schnorr' | 'ecdsa';

const SCHNORR_KEY_HEX = /^[0-9a-fA-F]{80}$/;
const ECDSA_KEY_HEX = /^[0-9a-fA-F]{64}$/;
const TX_HASH_BYTES = 40;

const stripHexPrefix = (value: string): string => (value.startsWith('0x') ? value.slice(2) : value);

/**
 * The API key type a private key belongs to, by length; undefined when it is neither.
 * Accepts an optional `0x` prefix and, like lighter-go and the Rust engine, no padding.
 */
export function lighterApiKeyType(privateKey: string): LighterApiKeyType | undefined {
  const hex = stripHexPrefix(privateKey);
  if (SCHNORR_KEY_HEX.test(hex)) {
    return 'schnorr';
  }
  if (ECDSA_KEY_HEX.test(hex)) {
    return 'ecdsa';
  }
  return undefined;
}

const hexToBytes = (hex: string): Uint8Array => {
  const bytes = new Uint8Array(hex.length / 2);
  for (let i = 0; i < bytes.length; i++) {
    bytes[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  }
  return bytes;
};

const bytesToHex = (bytes: Uint8Array): string =>
  Array.from(bytes)
    .map((b) => b.toString(16).padStart(2, '0'))
    .join('');

/** EIP-191 personal_sign digest of exact bytes. */
function personalSignDigest(message: Uint8Array): Uint8Array {
  const prefix = new TextEncoder().encode(`\x19Ethereum Signed Message:\n${message.length}`);
  const payload = new Uint8Array(prefix.length + message.length);
  payload.set(prefix);
  payload.set(message, prefix.length);
  return keccak_256(payload);
}

function ecdsaKeyBytes(privateKey: string): Uint8Array {
  const hex = stripHexPrefix(privateKey);
  // Never echo the key: the message names only the expected shape.
  if (!ECDSA_KEY_HEX.test(hex)) {
    throw new Error('Lighter ECDSA private key must be 64 hex characters');
  }
  return hexToBytes(hex);
}

function signDigest(digest: Uint8Array, privateKey: string): string {
  const key = ecdsaKeyBytes(privateKey);
  try {
    // prehash: false — the digest is already keccak256; RFC6979 deterministic k, low-s.
    return bytesToHex(secp256k1.sign(digest, key, { prehash: false, lowS: true, format: 'compact' }));
  } finally {
    key.fill(0);
  }
}

/**
 * Sign a Lighter 40-byte tx hash (80 hex characters, the Poseidon2 quintic-extension
 * hash every tx type commits to) with an ECDSA API key. Returns 128 hex `r || s`.
 */
export function ecdsaSignLighterTxHash(txHashHex: string, privateKey: string): string {
  const hash = stripHexPrefix(txHashHex);
  if (!/^[0-9a-fA-F]*$/.test(hash) || hash.length !== TX_HASH_BYTES * 2) {
    throw new Error(`Lighter tx hash must be ${TX_HASH_BYTES} bytes`);
  }
  return signDigest(personalSignDigest(hexToBytes(hash)), privateKey);
}

/** Sign a raw message (the auth token's `deadline:account:apiKey`) with an ECDSA API key. */
export function ecdsaSignLighterMessage(message: string, privateKey: string): string {
  return signDigest(personalSignDigest(new TextEncoder().encode(message)), privateKey);
}

/** The 33-byte compressed public key of an ECDSA API key, as Lighter registers it. */
export function ecdsaLighterPublicKey(privateKey: string): string {
  const key = ecdsaKeyBytes(privateKey);
  try {
    return bytesToHex(secp256k1.getPublicKey(key, true));
  } finally {
    key.fill(0);
  }
}
