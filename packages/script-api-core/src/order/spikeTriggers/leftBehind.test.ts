import type { SpikeMessage, SpikeUnfinished } from './engine';

import { expect, it } from 'vitest';

import { spikeLeftovers } from './leftBehind';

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
