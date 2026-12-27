import { expect, it, vi } from 'vitest';

import { createOwedRemovals } from './owedRemovals';

const dispose = (accountName: string) => [{ t: 'dispose', d: { accountName } }];

it('sends a removal again on each resumed connection until a later ping is answered', () => {
  const send = vi.fn(() => false);
  const removals = createOwedRemovals(send);
  removals.remove('Main');
  removals.connectionOpened(true);
  removals.pingSent();
  removals.connectionOpened(true);
  expect(send.mock.calls).toEqual([dispose('Main'), dispose('Main'), dispose('Main')]);
  removals.pingSent();
  expect(removals.has('Main')).toBe(true);
  removals.pongReceived();
  expect(removals.has('Main')).toBe(false);
});

it('does not take the answer to an earlier ping for its own', () => {
  const removals = createOwedRemovals(() => true);
  removals.connectionOpened(false);
  removals.pingSent();
  removals.remove('Main');
  removals.pongReceived();
  expect(removals.has('Main')).toBe(true);
});

it('owes nothing once the account is back or its session is gone', () => {
  const send = vi.fn(() => true);
  const removals = createOwedRemovals(send);
  removals.remove('Main');
  removals.remove('Other');
  removals.readmitted('Main');
  expect([removals.has('Main'), removals.has('Other')]).toEqual([false, true]);
  send.mockClear();
  removals.connectionOpened(false);
  expect(removals.has('Other')).toBe(false);
  expect(send).not.toHaveBeenCalled();
});

it('asks to sign the stop only on the removal itself, and says whether that was sent', () => {
  const send = vi.fn(() => true);
  const removals = createOwedRemovals(send);
  expect(removals.remove('Main', true)).toBe(true);
  removals.connectionOpened(true);
  expect(send.mock.calls).toEqual([[{ t: 'dispose', d: { accountName: 'Main', signStop: true } }], dispose('Main')]);
  send.mockReturnValue(false);
  expect(removals.remove('Main', true)).toBe(false);
});
