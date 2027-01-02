// TEAL-758: each trader's own builder rate on Lighter and AsterDEX.
// @vitest-environment node
import { afterEach, describe, expect, it } from 'vitest';

import {
  asterBuilderFeeRate,
  builderFeeRateProtocol,
  chargeableBuilderFeeBps,
  isBuilderFeeBps,
  lighterApprovalFeeCaps,
} from '../../exchanges/builderFeeRate';
import { RustEngineExchange } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';

const accounts: RustEngineExchange[] = [];
afterEach(() => accounts.splice(0).forEach((exchange) => exchange.dispose()));

it('gives a rate to both Lighter chains and AsterDEX only', () => {
  expect(['lighter', 'lighter-robinhood', 'asterdex'].map(builderFeeRateProtocol)).toEqual([
    'lighter',
    'lighter',
    'asterdex',
  ]);
  for (const venue of ['hyperliquid', 'hyperliquidspot', 'bybit', 'not-a-venue'])
    expect(builderFeeRateProtocol(venue)).toBeUndefined();
});

it('accepts hundredths of a basis point up to 10', () => {
  for (const bps of [0, 0.01, 1.1, 2.5, 10]) expect(isBuilderFeeBps(bps)).toBe(true);
  for (const bps of [-1, 0.001, 10.01, Number.NaN, '1', null, undefined]) expect(isBuilderFeeBps(bps)).toBe(false);
});

it("spells a rate in each venue's own unit", () => {
  expect([0, 0.01, 0.25, 1, 2.5, 10].map(asterBuilderFeeRate)).toEqual([
    '0',
    '0.000001',
    '0.000025',
    '0.0001',
    '0.00025',
    '0.001',
  ]);
  expect(lighterApprovalFeeCaps(1.1)).toEqual({
    maxPerpsMakerFee: 0,
    maxPerpsTakerFee: 110,
    maxSpotMakerFee: 0,
    maxSpotTakerFee: 0,
  });
});

describe('chargeableBuilderFeeBps', () => {
  it.each([
    ['a raise waits at the approved cap', 5, 2.5, 2.5],
    ['a lower rate applies at once', 1, 2.5, 1],
    ['no approval: the venue refuses with its reason', 5, null, 5],
    ['a zero cap is no approval', 5, 0, 5],
    ['an unreadable cap never charges above the standard fee', 5, undefined, 2.5],
    ['an unreadable cap keeps a lower rate', 1, undefined, 1],
    ['a zero rate stays free', 0, 2.5, 0],
  ])('%s', (_name, assigned, approved, charged) => {
    expect(chargeableBuilderFeeBps('lighter', assigned, approved)).toBe(charged);
  });
});

describe('setBuilderFeeBps', () => {
  const mirror = (venue: ConstructorParameters<typeof RustEngineExchange>[0]) => {
    const exchange = new RustEngineExchange(
      venue,
      { key: 'fixture', secret: '', workerMirror: true },
      new FrameStore(),
    );
    accounts.push(exchange);
    const states: unknown[] = [];
    exchange.emitter.on('ui:state', (state: unknown) => states.push(state));
    return { exchange, states };
  };

  it('tells the worker every time, and a failed read never clears a known rate', () => {
    const { exchange, states } = mirror('lighter');
    for (const bps of [null, 1, null, 1]) exchange.setBuilderFeeBps(bps);
    expect(states).toEqual([null, 1, 1, 1].map((builderFeeBps) => ({ builderFeeBps })));
    expect(() => exchange.setBuilderFeeBps(11)).toThrow('out of range');
  });

  it('is ignored where traders have no rate of their own', () => {
    const { exchange, states } = mirror('bybit');
    exchange.setBuilderFeeBps(1);
    expect(states).toEqual([]);
  });
});
