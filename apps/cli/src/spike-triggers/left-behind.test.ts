import type { SpikeUnfinished } from '@tealstreet/script-api-core/src/order/spikeTriggers/engine';

import { existsSync, readdirSync, rmSync } from 'node:fs';

import { beforeEach, expect, it } from 'vitest';

import { getStoragePath, selectStorageOwner } from '../storage-context';
import { createSpikeLeftBehind } from './left-behind';

const row = {
  firingId: 'f1',
  claimed: true,
  message: { key: 'trade.a', params: {}, text: 'not sent' },
  resting: [{ orderIds: ['o1'], order: { key: 'trade.b', params: {}, text: 'buy 1' } }],
} as SpikeUnfinished;

const files = () =>
  existsSync(getStoragePath('spike-unfinished')) ? readdirSync(getStoragePath('spike-unfinished')) : [];

beforeEach(() => {
  selectStorageOwner('user-1');
  rmSync(getStoragePath('spike-unfinished'), { recursive: true, force: true });
});

it('tells the next run once what an ended one left', () => {
  createSpikeLeftBehind('asl:abc', 'cli-1').save([row]);
  const next = createSpikeLeftBehind('asl:abc', 'cli-2');
  const { messages, open } = next.take({}, (id) => id === 'o1');
  expect([messages.length, open.length]).toEqual([1, 1]);
  expect(next.take({}, () => true)).toEqual({ messages: [], open: [] });
  expect(files()).toEqual([]);
});

it('leaves another account’s file, and one of a CLI still running', () => {
  createSpikeLeftBehind('asl:other', 'cli-1').save([row]);
  expect(createSpikeLeftBehind('asl:abc', 'cli-2').take({}, () => true).messages).toEqual([]);
  expect(files()).toHaveLength(1);
});

it('removes its own file once nothing is unfinished', () => {
  const host = createSpikeLeftBehind('asl:abc', 'cli-1');
  host.save([row]);
  expect(files()).toHaveLength(1);
  host.save([]);
  expect(files()).toEqual([]);
});
