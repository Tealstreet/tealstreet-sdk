import crypto from 'crypto';

/** A browser's first-contact challenge and the proof are 32 bytes as lowercase hex. */
export const PAIRING_CHALLENGE = /^[0-9a-f]{64}$/;

/**
 * The listener's answer to a browser's first-contact challenge: HMAC-SHA256 under
 * the pairing secret the startup check-in registered. NX verifies the same thing
 * in `apps/web/src/app/api/cli/pairingProof.ts`; keep the two in step.
 */
export const computePairingProof = (secretHex: string, challengeHex: string): string =>
  crypto
    .createHmac('sha256', Buffer.from(secretHex, 'hex'))
    .update(`tealstreet-cli-pairing:${challengeHex}`)
    .digest('hex');
