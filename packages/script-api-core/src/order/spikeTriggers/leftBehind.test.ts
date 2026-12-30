import type { SpikeMessage, SpikeUnfinished } from './engine';

import { describe, expect, it } from 'vitest';

import { leftBehindReady, spikeLeftovers } from './leftBehind';
import { spikeStopsLeftMessage } from './stopsLeft';

const message = (text: string): SpikeMessage => ({ key: `trade.${text}`, params: {}, text });
const row = (over: Partial<SpikeUnfinished> = {}): SpikeUnfinished => ({
  firingId: 'f1',
  claimed: true,
  message: message('not sent'),
  resting: [{ orderIds: ['o1'], order: message('buy 1') }],
  ...over,
});
const firing = { id: 'f1', armedAt: 1, firedAt: 2, host: 'web-1' };
const texts = ({ messages, open }: ReturnType<typeof spikeLeftovers>) =>
  [messages, open].map((list) => list.map((m) => m.text));

it('names the unsent steps and only the limits still open', () => {
  expect(texts(spikeLeftovers([row()], {}, (id) => id === 'o1'))).toEqual([['not sent'], ['buy 1']]);
  expect(texts(spikeLeftovers([row({ message: null })], {}, () => false))).toEqual([[], []]);
});

it('believes an unanswered claim only when the server holds the firing', () => {
  const claiming = row({ claimed: false, resting: [] });
  expect(texts(spikeLeftovers([claiming], {}, () => true))).toEqual([[], []]);
  expect(texts(spikeLeftovers([claiming], { r1: [firing] }, () => true))).toEqual([['not sent'], []]);
});

it('names a close’s stops only while one of them is still open', () => {
  const closed = row({ message: null, resting: [], stops: { orderIds: ['s1', 's2'], message: message('kept') } });
  expect(texts(spikeLeftovers([closed], {}, (id) => id === 's2'))).toEqual([['kept'], []]);
  expect(texts(spikeLeftovers([closed], {}, () => false))).toEqual([[], []]);
});

describe('a close whose host ended before it knew', () => {
  const close = {
    symbol: 'BTCUSDT',
    positionSide: 'long' as const,
    unknownIds: ['kept'],
    openingIds: ['kept'],
  };
  const held = row({
    message: null,
    resting: [],
    stops: { orderIds: ['own', 'kept'], message: message('not confirmed'), close },
  });
  const told = (open: readonly string[], flat: boolean) =>
    texts(
      spikeLeftovers(
        [held],
        {},
        (id) => open.includes(id),
        () => flat,
      ),
    )[0];
  const says = (left: Parameters<typeof spikeStopsLeftMessage>[1]) => [spikeStopsLeftMessage(close, left).text];

  it('says the position closed once it is proven, and what is still open', () => {
    expect(told(['own'], true)).toEqual(says({ cause: 'unconfirmed', mayOpen: false }));
    expect(told(['kept'], true)).toEqual(says({ cause: 'sideUnknown', mayOpen: true }));
    expect(told(['own', 'kept'], true)).toEqual(says({ cause: 'unconfirmed', mayOpen: true, keptUnknown: true }));
    expect(told([], true)).toEqual([]);
  });

  it('keeps the saved words where that is not proven', () => {
    expect(told(['own'], false)).toEqual(['not confirmed']);
  });
});

it('waits for current orders and positions', () => {
  const ready = (loaded: object) => leftBehindReady({ loaded, positions: [] } as never);
  expect(ready({ orders: true, positions: true })).toBe(true);
  expect(ready({ orders: true, positions: false })).toBe(false);
  expect(ready({ orders: true, positions: true, positionsStale: true })).toBe(false);
  expect(ready({ orders: true, positions: true, ordersStale: true })).toBe(false);
});
