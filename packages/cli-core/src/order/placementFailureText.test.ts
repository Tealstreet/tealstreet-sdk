import type { SerializedCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import type { ExchangeLike } from '../types';
import { describe, expect, it } from 'vitest';

import { runOrderLegs } from './orderOutcome';
import { placementFailureText, watchFilledOrders } from './placementFailureText';

const store = (rows: { orders?: object[]; positions?: object[] }) => ({ name: 'okx', store: rows }) as ExchangeLike;
const position = store({ positions: [{ symbol: 'BTCUSDT', contracts: 1 }] });
const none = new Set<string>();
const filled = new Set(['1']);
const refusal = {
  message: 'SL trigger price cannot be higher than the mark price (code 51304)',
  outcome: 'rejected' as const,
};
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
    expect(await placementFailureText(refusal, position, filled)).toBe(refusal.message);
    expect(await placementFailureText({ ...refusal, partialOrderIds: [] }, position, filled)).toBe(refusal.message);
  });

  it('says a position is open without its stop, and names the entry', async () => {
    expect(await placementFailureText(bracket, position, filled)).toBe(
      `${refusal.message}. Your position is open and has no stop loss or take profit from this order. Placed: ID 1.`,
    );
  });

  it('tells a resting entry from a position, and claims neither when it sees neither', async () => {
    const entry = { id: '1', type: 'limit', status: 'open', filled: 0 };
    expect(await placementFailureText(bracket, store({ orders: [entry] }), none)).toContain(
      'Your entry order is open and has no stop loss',
    );
    const part = store({ orders: [{ ...entry, filled: 0.5 }] });
    expect(await placementFailureText(bracket, part, none)).toContain('Your position is open');
    // An unfilled market row, or a position this entry may not have opened, proves nothing.
    for (const seen of [store({}), store({ orders: [{ ...entry, type: 'market' }] }), position])
      expect(await placementFailureText(bracket, seen, none)).toContain('Your entry order went in and has no');
  });

  it('never calls an unconfirmed stop missing', async () => {
    const elements: SerializedCommandError['elements'] = [
      { index: 0, role: 'entry', status: 'placed', orderIds: ['1'] },
      { index: 1, role: 'stopLoss', status: 'unknown', error: refusal },
    ];
    const text = await placementFailureText({ ...bracket, outcome: 'unknown', elements }, position, filled);
    expect(text).toContain('Your position is open and its stop loss isn’t confirmed. Placed: ID 1.');
    expect(text).not.toContain('has no');
  });

  it('names placed orders without roles, once', async () => {
    const plain = { ...refusal, partialOrderIds: ['1', '2'] };
    expect(await placementFailureText(plain, position, filled)).toBe(`${refusal.message}. Placed: IDs 1, 2.`);
    const named = { message: 'Refused. Placed: IDs 1, 2.', partialOrderIds: ['1', '2'] };
    expect(await placementFailureText(named, position, filled)).toBe(named.message);
  });

  it('still says so when one of several orders lost its stop and the message already names the IDs', async () => {
    const lost = Object.assign(new Error(refusal.message), bracket);
    const { error } = await runOrderLegs(
      'place',
      [
        { name: 'ETHUSDT', run: async () => ['7'] },
        { name: 'BTCUSDT', run: (sending) => (sending(), Promise.reject(lost)) },
      ],
      { attemptAll: false },
    );
    const text = await placementFailureText(error!, position, filled);
    expect(text).toBe(`${error!.message} Your position is open and has no stop loss or take profit from this order.`);
    expect(text).toContain('order IDs 1');
  });

  it('waits for a fill that arrives after the refusal, also while the entry still shows as open', async () => {
    const listeners = new Set<(fill: unknown) => void>();
    const emitter = {
      on: (_: string, listener: (fill: unknown) => void) => listeners.add(listener),
      off: (_: string, listener: (fill: unknown) => void) => listeners.delete(listener),
    };
    const resting = store({ orders: [{ id: '1', type: 'limit', status: 'open', filled: 0 }] });
    const exchange = { ...resting, emitter } as unknown as ExchangeLike;
    const watch = watchFilledOrders(exchange);
    setTimeout(() => listeners.forEach((listener) => listener({ orderId: '1' })), 120);
    expect(await placementFailureText(bracket, exchange, watch.ids)).toContain('Your position is open');
    watch.stop();
    expect(listeners.size).toBe(0);
  });
});
