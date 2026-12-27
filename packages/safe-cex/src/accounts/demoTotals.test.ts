import { describe, expect, it } from 'vitest';

import { demoNamesOutsideTotal } from './demoTotals';

const demo = { name: 'Practice', exchange: 'paper' };

describe('demoNamesOutsideTotal', () => {
  it.each([
    ['a real account', { name: 'Main', exchange: 'bybit' }],
    ['an account of unknown venue', { name: 'Main' }],
  ])('leaves the demo out beside %s', (_, other) => {
    expect([...demoNamesOutsideTotal([other, demo])]).toEqual(['Practice']);
  });

  it('keeps a demo that is alone', () => {
    expect(demoNamesOutsideTotal([demo]).size).toBe(0);
    expect(demoNamesOutsideTotal([]).size).toBe(0);
  });
});
