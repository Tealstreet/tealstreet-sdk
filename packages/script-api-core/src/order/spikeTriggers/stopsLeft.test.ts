import { expect, it } from 'vitest';

import { spikeStopsLeftMessage } from './stopsLeft';

it('tells a failed cancel apart from an order that may be another position’s', () => {
  const { text } = spikeStopsLeftMessage(
    { symbol: 'BTCUSDT', positionSide: 'long' },
    { cause: 'refused', reason: 'busy', mayOpen: true, keptUnknown: true },
  );
  expect(text).toContain('its stops couldn’t be cancelled (busy). Cancel them yourself.');
  expect(text).toContain('we couldn’t tell which position they belong to');
  expect(text).toContain('it can open a new position if it triggers');
});
