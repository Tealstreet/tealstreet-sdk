import type { SpikeAccountFacts } from './rules';
import type { SpikeActionSpec } from './types';

import { describe, expect, it } from 'vitest';

import {
  armSpikeRule,
  disarmSpikeRule,
  hasRoomForSpikeRule,
  isReadableSpikeRule,
  saveSpikeDraft,
  spikeArmProblem,
  spikeDraftProblem,
  spikeRuleState,
  spikeSaveProblem,
  withoutSpikeRule,
  withSpikeRule,
} from './rules';
import { spikeProblemText, spikeRuleSummary } from './ruleText';
import { spikeRule } from './testRule';

const facts: SpikeAccountFacts = {
  signedIn: true,
  runsHere: true,
  accountKey: 'asl:key',
  market: {},
  supportsChase: true,
  stopsRestingEntries: true,
  stopStartsWhenWhole: false,
  publishesLastTrade: true,
  provesFills: true,
  autoStopOn: true,
  needsAcknowledgement: false,
  fatFingerLimit: 0,
  price: 100_000,
};
const withAction = (...actions: SpikeActionSpec[]) => spikeRule({ actions });
const close: SpikeActionSpec = { kind: 'close', percent: 50, side: 'any', execution: { style: 'market' } };

describe('the form checks', () => {
  it('accepts the example', () => expect(spikeDraftProblem(spikeRule())).toBeUndefined());

  it.each([
    ['window', spikeRule({ trigger: { ...spikeRule().trigger, windowMs: 9_999 } })],
    ['window', spikeRule({ trigger: { ...spikeRule().trigger, windowMs: 900_001 } })],
    ['threshold', spikeRule({ trigger: { ...spikeRule().trigger, threshold: { kind: 'absolute', value: 0 } } })],
    ['threshold', spikeRule({ trigger: { ...spikeRule().trigger, threshold: { kind: 'percent', value: 100 } } })],
    ['cooldown', spikeRule({ repeat: { mode: 'repeat', cooldownMs: 59_999 } })],
    ['noActions', withAction()],
    ['tooManyActions', withAction(close, close, close, close, close, close)],
    ['percent', withAction({ ...close, percent: 0.5 } as SpikeActionSpec)],
    ['size', withAction({ kind: 'open', side: 'buy', size: Number.NaN, execution: { style: 'market' } })],
    ['restTime', withAction({ ...close, execution: { style: 'limit', restMs: 999 } } as SpikeActionSpec)],
    ['openingChase', withAction({ kind: 'open', side: 'buy', size: 1, execution: { style: 'chase' } })],
  ])('refuses %s', (kind, rule) => expect(spikeDraftProblem(rule)?.kind).toBe(kind));
});

describe('what the account cannot run is refused on save', () => {
  it.each([
    ['signedOut', { signedIn: false }],
    ['cloudAccount', { runsHere: false }],
    ['noKey', { accountKey: undefined }],
    ['spot', { market: { isSpot: true } }],
    ['option', { market: { option: {} } }],
    ['noLastTrade', { publishesLastTrade: false }],
  ])('%s', (kind, over) => expect(spikeSaveProblem(spikeRule(), { ...facts, ...over })?.kind).toBe(kind));

  it('names the action whose chase the venue lacks, and what to use instead', () => {
    const problem = spikeSaveProblem(withAction(close, { ...close, execution: { style: 'chase' } }), {
      ...facts,
      supportsChase: false,
    });
    expect(problem).toEqual({ kind: 'chaseUnsupported', action: 1 });
    expect(spikeProblemText(problem!)).toBe(
      'Action 2: this exchange doesn’t support chase orders. Use market or limit.',
    );
  });
});

it('refuses an opening limit only where it could not carry its stop', () => {
  const limit = { style: 'limit' } as const;
  const none = { ...facts, stopsRestingEntries: false };
  const opening = withAction({ kind: 'open', side: 'buy', size: 1, execution: limit });
  expect(spikeSaveProblem(opening, none)).toEqual({ kind: 'openingLimit', action: 0 });
  expect(spikeSaveProblem(opening, facts)).toBeUndefined();
  expect(spikeSaveProblem(withAction({ ...close, execution: limit }), none)).toBeUndefined();
});

it('allows one action, and no more, where the exchange cannot prove a fill', () => {
  const none = { ...facts, provesFills: false };
  const armedAs = (...actions: SpikeActionSpec[]) => spikeArmProblem(withAction(...actions), none);
  expect(spikeSaveProblem(spikeRule(), none)).toEqual({ kind: 'oneActionOnly' });
  expect(armedAs(close, close)).toEqual({ kind: 'oneActionOnly' });
  // not loaded yet is not the same as able to
  const loading = { ...facts, provesFills: undefined };
  expect(spikeSaveProblem(spikeRule(), loading)).toEqual({ kind: 'exchangeLoading' });
  expect(spikeArmProblem(withAction(close), loading)).toBeUndefined();
  expect(armedAs(close)).toBeUndefined();
});

describe('arming', () => {
  it('needs Auto stop loss only for a rule that opens', () => {
    const off = { ...facts, autoStopOn: false };
    expect(spikeArmProblem(spikeRule(), off)).toEqual({ kind: 'needsAutoStop', action: 2 });
    expect(spikeArmProblem(withAction(close), off)).toBeUndefined();
  });

  it('refuses a rule saved for another key of the account, or a market not loaded', () => {
    expect(spikeArmProblem(spikeRule(), { ...facts, accountKey: 'asl:rotated' })?.kind).toBe('account');
    expect(spikeArmProblem(spikeRule(), { ...facts, market: undefined })?.kind).toBe('symbol');
  });

  it('refuses what nobody would be there to confirm', () => {
    expect(spikeArmProblem(spikeRule(), { ...facts, needsAcknowledgement: true })?.kind).toBe('needsAcknowledgement');
    expect(spikeArmProblem(spikeRule(), { ...facts, fatFingerLimit: 49_999 })).toEqual({
      kind: 'fatFinger',
      action: 2,
      limit: 49_999,
    });
    expect(spikeArmProblem(spikeRule(), { ...facts, fatFingerLimit: 50_000 })).toBeUndefined();
  });

  it('stamps every arming apart, even within one millisecond', () => {
    const first = armSpikeRule(spikeRule(), 5_000);
    const again = armSpikeRule(disarmSpikeRule(first, 5_000), 5_000);
    expect(first).toMatchObject({ armed: true, armedAt: 5_000, updatedAt: 5_000 });
    expect(again.armedAt).toBe(5_001);
    expect(again.updatedAt).toBe(5_002);
  });
});

it('saves an edit disarmed, under the same id and a later stamp', () => {
  const armed = armSpikeRule(spikeRule(), 9_000);
  const saved = saveSpikeDraft({ ...armed, name: '  Spike  ' }, 'asl:new', 100, armed);
  expect(saved).toMatchObject({ id: 'r1', name: 'Spike', armed: false, accountKey: 'asl:new', updatedAt: 9_001 });
  expect(saved).not.toHaveProperty('armedAt');
  expect(isReadableSpikeRule(saved)).toBe(true);
});

it('keeps a rule a newer client wrote through an edit of another, and writes an empty list on the last removal', () => {
  const newer = { ...spikeRule({ id: 'r2' }), trigger: { kind: 'volume' } };
  expect(isReadableSpikeRule(newer)).toBe(false);
  const setting = withSpikeRule({ rules: [newer, spikeRule()] }, spikeRule({ name: 'Edited' }));
  expect(setting.rules).toEqual([newer, spikeRule({ name: 'Edited' })]);
  expect(withoutSpikeRule({ rules: [newer] }, newer)).toEqual({ rules: [] });
});

it('counts the rules of one venue account', () => {
  const rules = Array.from({ length: 20 }, (_, index) => spikeRule({ id: `r${index}` }));
  expect(hasRoomForSpikeRule({ rules }, 'asl:key')).toBe(false);
  expect(hasRoomForSpikeRule({ rules }, 'asl:other')).toBe(true);
});

it('reads the state from the server record of what fired', () => {
  const once = armSpikeRule(spikeRule(), 5_000);
  const firing = { id: 'f', armedAt: 5_000, firedAt: 6_000, host: 'web' };
  expect(spikeRuleState(once, {}, 7_000)).toEqual({ kind: 'armed' });
  expect(spikeRuleState(once, { r1: [firing] }, 7_000)).toEqual({ kind: 'fired', id: 'f', at: 6_000 });
  expect(spikeRuleState(once, { r1: [{ ...firing, armedAt: 1 }] }, 7_000)).toEqual({ kind: 'armed' });
  const repeat = { ...once, repeat: { mode: 'repeat' as const, cooldownMs: 60_000 } };
  expect(spikeRuleState(repeat, { r1: [firing] }, 7_000)).toEqual({ kind: 'coolingDown', id: 'f', until: 66_000 });
  expect(spikeRuleState(repeat, { r1: [firing] }, 66_000)).toEqual({ kind: 'armed' });
});

it('says a rule in one line', () => {
  expect(spikeRuleSummary(spikeRule())).toBe(
    'BTCUSDT moves 300 within 1m: close 50% (market), then sell 0.5 reduce-only (market), then open buy 0.5 (market)',
  );
  expect(
    spikeRuleSummary({
      ...withAction({ ...close, side: 'long', execution: { style: 'limit' } } as SpikeActionSpec),
      trigger: { windowMs: 30_000, threshold: { kind: 'percent', value: 1.5 }, direction: 'down' },
    }),
  ).toBe('BTCUSDT falls 1.5% within 30s: close 50% of long (limit at the trigger price)');
});
