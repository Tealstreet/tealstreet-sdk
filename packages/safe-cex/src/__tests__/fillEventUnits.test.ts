import { describe, expect, it } from 'vitest';

import { fillEventUnits } from '../exchanges/fillEventUnits';

describe('fillEventUnits', () => {
  it('counts a Paradex fill as one execution in the unit orders are placed in', () => {
    expect(fillEventUnits('paradex')).toBe('native');
  });

  it('leaves a venue nobody verified out', () => {
    expect(fillEventUnits('phemex')).toBeUndefined();
  });
});
