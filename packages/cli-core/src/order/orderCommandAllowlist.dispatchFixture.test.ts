import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { canonicalValue } from '@tealstreet/safe-cex/src/delegatedOrderFrames';
import { describe, expect, it } from 'vitest';
import { classifyOrderCommand } from './orderCommandAllowlist';
import { TEAL_566_FILLED } from './teal566Examples';

// The box's automation dispatch route reads these actions as its wire (TEAL-656 checkbox 3):
// `automation_tests.rs` parses and plans every one. Regenerate with WRITE_DISPATCH_FIXTURE=1.
const FIXTURE = resolve(__dirname, '../../../../sdk-rs/hosts/server/tests/data/automation-dispatch-v1.json');

const INTENT = '019bddfa-6400-7222-8222-222222222222';

/** `automation_tests.rs` recomputes each one. The router's own test pins the first row's hash. */
const FINGERPRINTED = [
  { venue: 'bybit', command: 'close longs' },
  { venue: 'binance', command: 'close longs' },
  { venue: 'bybit', command: 'buy $100 BYBIT:BTCUSDT.P at 48210.5 po stop $last -1%' },
  { venue: 'lighter-robinhood', command: 'sell $0.5 BTC' },
];

function actionsOf(command: string) {
  const classified = classifyOrderCommand(command);
  if (!classified.ok) throw new Error(`${command}: ${classified.refusal.reason}`);
  return classified.actions;
}

/** The router's `automationFingerprint` (`workers/exchange-router/src/automationDispatch.ts`). */
const fingerprint = (action: unknown, intentId: string, venue: string) =>
  createHash('sha256')
    .update(`tealstreet/automation-action/v1\0${canonicalValue({ action, intentId, venue }, 0)}`)
    .digest('hex');

function current() {
  return {
    examples: TEAL_566_FILLED.map((command) => ({ command, actions: actionsOf(command) })),
    fingerprints: FINGERPRINTED.map(({ venue, command }) => {
      const [action] = actionsOf(command);
      return { venue, intentId: INTENT, action, fingerprint: fingerprint(action, INTENT, venue) };
    }),
  };
}

describe('automation dispatch fixture', () => {
  it('records the classifier output and the action fingerprints the resident checks', () => {
    const expected = `${JSON.stringify(current(), null, 2)}\n`;
    if (process.env.WRITE_DISPATCH_FIXTURE === '1') writeFileSync(FIXTURE, expected);
    expect(readFileSync(FIXTURE, 'utf8')).toBe(expected);
  });

  it('fingerprints an action exactly as the router does', () => {
    expect(current().fingerprints[0].fingerprint).toBe(
      'ac255a3bc092e13d6650fe78bffde46f96b3ba77ab65d6f2b7ff58cb36915ff3',
    );
  });
});
