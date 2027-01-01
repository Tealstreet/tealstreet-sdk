import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { expect, it } from 'vitest';

import { CANCEL_HELD, CANCEL_LINKED, isCancelHeld, isCancelLinked } from './cancelHeld';
import { isDelegatedAction } from './delegatedActions';

it('reads the engine’s own words for a held cancel (TEAL-1267)', () => {
  const engine = readFileSync(resolve(__dirname, '../../../sdk-rs/engine/src/error.rs'), 'utf8');
  expect(engine).toContain(`"${CANCEL_HELD}"`);
  expect(isCancelHeld(new Error(`Your BTC-PERP buy at 99 was not cancelled: ${CANCEL_HELD}`))).toBe(true);
  expect(isCancelHeld(new Error('Order not found'))).toBe(false);
  expect(isCancelHeld(undefined)).toBe(false);
});

it('reads the engine’s own words for a cancel kept back for a linked order (TEAL-1561)', () => {
  const engine = readFileSync(resolve(__dirname, '../../../sdk-rs/engine/src/error.rs'), 'utf8');
  expect(engine).toContain(`"${CANCEL_LINKED}"`);
  const linked = new Error(
    `This order was not cancelled. Binance linked it to your stop loss at 9000, ${CANCEL_LINKED} both.`,
  );
  expect(isCancelLinked(linked)).toBe(true);
  expect(isCancelHeld(linked)).toBe(false);
  expect(isCancelLinked(new Error('Order not found'))).toBe(false);
  expect(isCancelLinked(undefined)).toBe(false);
});

it('admits only a true withoutStop on a delegated cancel', () => {
  const orders = [{ id: '9', symbol: 'BTC-PERP' }];
  expect(isDelegatedAction({ kind: 'cancelOrders', orders })).toBe(true);
  expect(isDelegatedAction({ kind: 'cancelOrders', orders, withoutStop: true })).toBe(true);
  expect(isDelegatedAction({ kind: 'cancelOrders', orders, withoutStop: false })).toBe(false);
});
