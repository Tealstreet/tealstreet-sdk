import type { SerializedCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import type { ExchangeLike } from '../types';
import { describe, expect, it } from 'vitest';

import { placementFailureText } from './placementFailureText';

const store = (rows: { orders?: object[]; positions?: object[] }) => ({ name: 'okx', store: rows }) as ExchangeLike;
const position = store({ positions: [{ symbol: 'BTCUSDT', contracts: 1 }] });
const refusal = { message: 'SL trigger price cannot be higher than the mark price (code 51304)' };
const bracket: SerializedCommandError = {
  ...refusal,
  partialOrderIds: ['1'],
  elements: [
    { index: 0, role: 'entry', status: 'placed', orderIds: ['1'] },
    { index: 1, role: 'stopLoss', status: 'notSent', error: refusal },
    { index: 2, role: 'takeProfit', status: 'notSent' },
  ],
};

describe('placementFailureText', () => {
  it('leaves a failure that placed nothing alone', async () => {
    expect(await placementFailureText(refusal, 'BTCUSDT', position)).toBe(refusal.message);
    expect(await placementFailureText({ ...refusal, partialOrderIds: [] }, 'BTCUSDT', position)).toBe(refusal.message);
  });

  it('says a position is open without its stop, and names the entry', async () => {
    expect(await placementFailureText(bracket, 'BTCUSDT', position)).toBe(
      `${refusal.message}. Your position is open and has no stop loss or take profit from this order. Placed: ID 1.`,
    );
  });

  it('tells a resting entry from a position, and claims neither when it sees neither', async () => {
    const entry = { id: '1', type: 'limit', status: 'open', filled: 0 };
    expect(await placementFailureText(bracket, 'BTCUSDT', store({ orders: [entry] }))).toContain(
      'Your entry order is open and has no stop loss',
    );
    for (const row of [
      { ...entry, type: 'market' },
      { ...entry, filled: 0.5 },
    ])
      expect(await placementFailureText(bracket, 'BTCUSDT', store({ orders: [row] }))).toContain(
        'Your position is open',
      );
    expect(await placementFailureText(bracket, 'BTCUSDT', store({}))).toContain('Your entry order went in and has no');
  });

  it('never calls an unconfirmed stop missing', async () => {
    const elements: SerializedCommandError['elements'] = [
      { index: 0, role: 'entry', status: 'placed', orderIds: ['1'] },
      { index: 1, role: 'stopLoss', status: 'unknown', error: refusal },
    ];
    const text = await placementFailureText({ ...bracket, outcome: 'unknown', elements }, 'BTCUSDT', position);
    expect(text).toContain('Your position is open and its stop loss isn’t confirmed. Placed: ID 1.');
    expect(text).not.toContain('has no');
  });

  it('names placed orders without roles, once', async () => {
    const plain = { ...refusal, partialOrderIds: ['1', '2'] };
    expect(await placementFailureText(plain, 'BTCUSDT', position)).toBe(`${refusal.message}. Placed: IDs 1, 2.`);
    const named = { message: 'Refused. Placed: IDs 1, 2.', partialOrderIds: ['1', '2'] };
    expect(await placementFailureText(named, 'BTCUSDT', position)).toBe(named.message);
  });

  it('waits for the position when the refusal beats the fill update', async () => {
    const late = store({ positions: [] });
    setTimeout(() => (late.store = position.store), 120);
    expect(await placementFailureText(bracket, 'BTCUSDT', late)).toContain('Your position is open');
  });
});
