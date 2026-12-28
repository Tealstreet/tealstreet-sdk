import type {
  SpikeActionSpec,
  SpikeFiring,
  SpikeFirings,
  SpikeRule,
  SpikeRuleDraft,
  SpikeTriggersSetting,
} from './types';

export const MIN_WINDOW_MS = 10_000;
export const MAX_WINDOW_MS = 900_000;
export const MIN_COOLDOWN_MS = 60_000;
export const DEFAULT_COOLDOWN_MS = 300_000;
export const MIN_REST_MS = 1_000;
export const MAX_REST_MS = 3_600_000;
export const MAX_ACTIONS = 5;
export const MAX_RULES_PER_ACCOUNT = 20;

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null;
const positive = (value: unknown): value is number => typeof value === 'number' && Number.isFinite(value) && value > 0;
const within = (value: unknown, min: number, max: number) => positive(value) && value >= min && value <= max;

const isReadableExecution = (value: unknown) =>
  isRecord(value) &&
  (value.style === 'market' ||
    value.style === 'chase' ||
    (value.style === 'limit' && (value.restMs === undefined || typeof value.restMs === 'number')));

const isReadableAction = (value: unknown) => {
  if (!isRecord(value) || !isReadableExecution(value.execution)) return false;
  if (value.kind === 'close')
    return typeof value.percent === 'number' && ['long', 'short', 'any'].includes(value.side as string);
  if (value.kind !== 'reduceOnly' && value.kind !== 'open') return false;
  return typeof value.size === 'number' && ['buy', 'sell'].includes(value.side as string);
};

/** Whether this client knows every part of a stored rule; one it does not is shown as unreadable, never dropped. */
export const isReadableSpikeRule = (value: unknown): value is SpikeRule => {
  if (!isRecord(value) || !isRecord(value.trigger) || !isRecord(value.trigger.threshold)) return false;
  const { trigger, repeat } = value;
  const threshold = trigger.threshold as Record<string, unknown>;
  return (
    [value.id, value.account, value.accountKey, value.symbol].every(
      (text) => typeof text === 'string' && text !== '',
    ) &&
    typeof value.armed === 'boolean' &&
    typeof value.updatedAt === 'number' &&
    typeof trigger.windowMs === 'number' &&
    (threshold.kind === 'absolute' || threshold.kind === 'percent') &&
    typeof threshold.value === 'number' &&
    ['up', 'down', 'either'].includes(trigger.direction as string) &&
    isRecord(repeat) &&
    (repeat.mode === 'once' || (repeat.mode === 'repeat' && typeof repeat.cooldownMs === 'number')) &&
    Array.isArray(value.actions) &&
    value.actions.every(isReadableAction)
  );
};

export const storedSpikeRules = (setting: SpikeTriggersSetting | undefined): readonly unknown[] =>
  Array.isArray(setting?.rules) ? setting.rules : [];

export const spikeRuleId = (value: unknown): string | undefined =>
  isRecord(value) && typeof value.id === 'string' ? value.id : undefined;

export type SpikeRuleProblem =
  | {
      kind:
        'account' | 'symbol' | 'window' | 'threshold' | 'cooldown' | 'noActions' | 'tooManyActions' | 'tooManyRules';
    }
  | { kind: 'percent' | 'size' | 'restTime' | 'openingChase' | 'chaseUnsupported' | 'openingLimit'; action: number }
  | { kind: 'signedOut' | 'cloudAccount' | 'noKey' | 'spot' | 'option' | 'noLastTrade' }
  | { kind: 'needsAutoStop'; action: number }
  | { kind: 'fatFinger'; action: number; limit: number }
  /** The venue may ask for an agreement first, and a rule fires with nobody there to answer the prompt. */
  | { kind: 'needsAcknowledgement' }
  /** A firing stops at a market order whose fill nothing proves, so the actions after it would never go. */
  | { kind: 'oneActionOnly' }
  /** Not known yet whether the exchange can prove a fill, which only a rule with several actions depends on. */
  | { kind: 'exchangeLoading' };

const actionProblem = (spec: SpikeActionSpec, action: number): SpikeRuleProblem | undefined => {
  if (spec.kind === 'close') {
    if (!within(spec.percent, 1, 100)) return { kind: 'percent', action };
  } else if (!positive(spec.size)) return { kind: 'size', action };
  const { execution } = spec;
  // a chase carries no stop, so an opening one would sit unprotected between its fill and Auto SL
  if (spec.kind === 'open' && execution.style === 'chase') return { kind: 'openingChase', action };
  if (
    execution.style === 'limit' &&
    execution.restMs !== undefined &&
    !within(execution.restMs, MIN_REST_MS, MAX_REST_MS)
  )
    return { kind: 'restTime', action };
  return undefined;
};

/** The form's own checks. The engine checks every stored rule again and has the last word. */
export const spikeDraftProblem = (draft: SpikeRuleDraft): SpikeRuleProblem | undefined => {
  if (!draft.account) return { kind: 'account' };
  if (!draft.symbol) return { kind: 'symbol' };
  const { windowMs, threshold } = draft.trigger;
  if (!Number.isInteger(windowMs) || !within(windowMs, MIN_WINDOW_MS, MAX_WINDOW_MS)) return { kind: 'window' };
  if (!positive(threshold.value) || (threshold.kind === 'percent' && threshold.value >= 100))
    return { kind: 'threshold' };
  if (
    draft.repeat.mode === 'repeat' &&
    !(positive(draft.repeat.cooldownMs) && draft.repeat.cooldownMs >= MIN_COOLDOWN_MS)
  )
    return { kind: 'cooldown' };
  if (draft.actions.length === 0) return { kind: 'noActions' };
  if (draft.actions.length > MAX_ACTIONS) return { kind: 'tooManyActions' };
  for (const [action, spec] of draft.actions.entries()) {
    const problem = actionProblem(spec, action);
    if (problem) return problem;
  }
  return undefined;
};

/** What the account and its market allow, read by `spikeAccountFacts`. */
export type SpikeAccountFacts = {
  readonly signedIn: boolean;
  /** Hosted, COSIGNED or DELEGATED: only an account this page runs itself can hold rules for now. */
  readonly runsHere: boolean;
  readonly accountKey: string | undefined;
  /** Undefined while the account's markets load: saving waits for nothing, arming needs it. */
  readonly market: { readonly isSpot?: boolean; readonly option?: unknown } | undefined;
  readonly supportsChase: boolean;
  /** Whether a resting opening order can carry its stop here; without one the max loss gate would refuse it. */
  readonly stopsRestingEntries: boolean;
  /** An entry's attached stop is live only once the entry filled whole (Hyperliquid). */
  readonly stopStartsWhenWhole: boolean;
  /** False where the venue publishes no last trade at all (Derive), so no spike could be measured. */
  readonly publishesLastTrade: boolean;
  /** Whether the exchange can report an order's fills, by its engine's own record; undefined until that is loaded. */
  readonly provesFills: boolean | undefined;
  readonly autoStopOn: boolean;
  readonly needsAcknowledgement: boolean;
  /** 0 when off. */
  readonly fatFingerLimit: number;
  /** The market's price now, for the fat-finger check; 0 while unknown. */
  readonly price: number;
};

/** Styles and markets the account cannot run, refused on save rather than at the spike. */
export const spikeSaveProblem = (draft: SpikeRuleDraft, facts: SpikeAccountFacts): SpikeRuleProblem | undefined => {
  const problem = spikeDraftProblem(draft);
  if (problem) return problem;
  if (!facts.signedIn) return { kind: 'signedOut' };
  if (!facts.runsHere) return { kind: 'cloudAccount' };
  if (!facts.accountKey) return { kind: 'noKey' };
  if (!facts.publishesLastTrade) return { kind: 'noLastTrade' };
  if (facts.market?.isSpot) return { kind: 'spot' };
  if (facts.market?.option) return { kind: 'option' };
  if (draft.actions.length > 1 && !facts.provesFills)
    return { kind: facts.provesFills === undefined ? 'exchangeLoading' : 'oneActionOnly' };
  const chase = draft.actions.findIndex((spec) => spec.execution.style === 'chase');
  if (chase >= 0 && !facts.supportsChase) return { kind: 'chaseUnsupported', action: chase };
  const openingLimit = draft.actions.findIndex((spec) => spec.kind === 'open' && spec.execution.style === 'limit');
  if (openingLimit >= 0 && !facts.stopsRestingEntries) return { kind: 'openingLimit', action: openingLimit };
  return undefined;
};

export const spikeArmProblem = (rule: SpikeRule, facts: SpikeAccountFacts): SpikeRuleProblem | undefined => {
  const problem = spikeSaveProblem(rule, facts);
  if (problem) return problem;
  // the account was re-added or its key rotated: saving the rule again stamps the new one
  if (facts.accountKey !== rule.accountKey) return { kind: 'account' };
  if (!facts.market) return { kind: 'symbol' };
  const opening = rule.actions.findIndex((spec) => spec.kind === 'open');
  if (opening >= 0 && !facts.autoStopOn) return { kind: 'needsAutoStop', action: opening };
  if (facts.needsAcknowledgement) return { kind: 'needsAcknowledgement' };
  const { fatFingerLimit: limit, price } = facts;
  const tooLarge = rule.actions.findIndex((spec) => spec.kind === 'open' && limit > 0 && spec.size * price > limit);
  if (tooLarge >= 0) return { kind: 'fatFinger', action: tooLarge, limit };
  return undefined;
};

// a claim compares these stamps for equality, so an edit in the same millisecond must still move them
const nextStamp = (now: number, previous: number | undefined) => Math.max(Math.floor(now), (previous ?? 0) + 1);

/** A saved rule is always disarmed: what fires is only ever what the trader armed. */
export const saveSpikeDraft = (
  { name, account, symbol, trigger, repeat, actions }: SpikeRuleDraft,
  accountKey: string,
  now: number,
  previous?: SpikeRule,
): SpikeRule => ({
  id: previous?.id ?? crypto.randomUUID(),
  ...(name?.trim() ? { name: name.trim() } : {}),
  account,
  accountKey,
  symbol,
  armed: false,
  trigger,
  repeat,
  actions,
  updatedAt: nextStamp(now, previous?.updatedAt),
});

export const armSpikeRule = (rule: SpikeRule, now: number): SpikeRule => ({
  ...rule,
  armed: true,
  armedAt: nextStamp(now, rule.armedAt),
  updatedAt: nextStamp(now, rule.updatedAt),
});

/** `armedAt` stays, so the next arming is always a new one whatever the clock does. */
export const disarmSpikeRule = (rule: SpikeRule, now: number): SpikeRule => ({
  ...rule,
  armed: false,
  updatedAt: nextStamp(now, rule.updatedAt),
});

/** An empty list is written, never a missing field: the server keeps the stored rules when the field is absent. */
export const withSpikeRule = (setting: SpikeTriggersSetting | undefined, rule: SpikeRule): SpikeTriggersSetting => {
  const rules = storedSpikeRules(setting);
  return rules.some((stored) => spikeRuleId(stored) === rule.id)
    ? { rules: rules.map((stored) => (spikeRuleId(stored) === rule.id ? rule : stored)) }
    : { rules: [...rules, rule] };
};

export const withoutSpikeRule = (setting: SpikeTriggersSetting | undefined, stored: unknown): SpikeTriggersSetting => ({
  rules: storedSpikeRules(setting).filter((rule) => rule !== stored),
});

export const hasRoomForSpikeRule = (setting: SpikeTriggersSetting | undefined, accountKey: string): boolean =>
  storedSpikeRules(setting).filter((rule) => isRecord(rule) && rule.accountKey === accountKey).length <
  MAX_RULES_PER_ACCOUNT;

export type SpikeRuleState =
  | { kind: 'disarmed' | 'armed' }
  | { kind: 'fired'; id: string; at: number }
  | { kind: 'coolingDown'; id: string; until: number };

export const spikeRuleState = (rule: SpikeRule, firings: SpikeFirings, now: number): SpikeRuleState => {
  if (!rule.armed) return { kind: 'disarmed' };
  const list = firings[rule.id] ?? [];
  if (rule.repeat.mode === 'once') {
    const spent = list.find((firing) => firing.armedAt === rule.armedAt);
    return spent ? { kind: 'fired', id: spent.id, at: spent.firedAt } : { kind: 'armed' };
  }
  const last = list.reduce<SpikeFiring | undefined>(
    (latest, firing) => (latest && latest.firedAt >= firing.firedAt ? latest : firing),
    undefined,
  );
  const until = (last?.firedAt ?? 0) + rule.repeat.cooldownMs;
  return last && until > now ? { kind: 'coolingDown', id: last.id, until } : { kind: 'armed' };
};
