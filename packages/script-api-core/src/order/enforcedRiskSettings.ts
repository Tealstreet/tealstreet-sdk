/**
 * Enforced risk mode settings (TEAL-452). The types and defaults live here, beside the policy
 * that reads them, so web's settings atoms and mobile (whose `settings.atoms.ts` is a permanent
 * fork) share one definition. Stored under `trade.enforcedRiskMode` and
 * `trade.enforcedRiskPlannedStops` as global settings; defaults are applied on read.
 */

export type EnforcedRiskMaxLoss =
  | { readonly kind: 'percentOfAdjustedBalance'; readonly value: number }
  /** In the market's quote currency (USD, USDT or USDC). */
  | { readonly kind: 'amount'; readonly value: number };

export type EnforcedRiskMaxLossKind = EnforcedRiskMaxLoss['kind'];

/**
 * The last value entered for each kind, so switching kinds restores that kind's own number. A
 * number is never carried across kinds: $1000 switched to percent must not become 1000%.
 */
export type EnforcedRiskMaxLossByKind = Readonly<Partial<Record<EnforcedRiskMaxLossKind, number>>>;

export type EnforcedRiskAccountOverride =
  | {
      readonly maxLoss: EnforcedRiskMaxLoss;
      readonly maxLossByKind?: EnforcedRiskMaxLossByKind;
      /** This account's auto stop floor, in place of the global one (TEAL-737). */
      readonly minStopDistancePct?: number;
    }
  /** An exempt account keeps its remembered values, so making it governed again restores them. */
  | { readonly exempt: true; readonly maxLossByKind?: EnforcedRiskMaxLossByKind };

export interface EnforcedRiskModeSettings {
  readonly enabled: boolean;
  /** The active max loss; `maxLossByKind` only remembers values for the kind switch. */
  readonly maxLoss: EnforcedRiskMaxLoss;
  readonly maxLossByKind?: EnforcedRiskMaxLossByKind;
  /** Slippage assumed on market-filled legs, in basis points. */
  readonly bufferBps: number;
  /**
   * The nearest auto stop loss may sit, in percent of the price it sits past (TEAL-737): adding size moves the stop
   * closer, and without a floor a large add could pull it to a tick from the market. 0 is no floor; absent is the
   * default, which is on.
   */
  readonly minStopDistancePct?: number;
  /** Keyed by account name, like the per-account max-drawdown map. */
  readonly accountOverrides: Readonly<Record<string, EnforcedRiskAccountOverride>>;
  /**
   * Tealstreet places and moves each side's stop loss at the max-loss price (TEAL-517). Absent means off: stored
   * settings from before it read unchanged.
   */
  readonly autoStopLoss?: true;
}

/**
 * Auto stop loss's max loss for one side, frozen when the side opened (TEAL-517): `value` in the risk currency, and the
 * setting it was resolved from. It is used until the side goes flat or that setting changes.
 */
export interface EnforcedRiskFrozenMaxLoss {
  readonly value: number;
  readonly from: EnforcedRiskMaxLoss;
}

/** Account name -> symbol -> the frozen max loss per side. Stored as `trade.enforcedRiskAutoStopFrozen`. */
export type EnforcedRiskAutoStopFrozen = Readonly<
  Record<
    string,
    Readonly<Record<string, { readonly long?: EnforcedRiskFrozenMaxLoss; readonly short?: EnforcedRiskFrozenMaxLoss }>>
  >
>;

/** Account name -> symbol -> the planned stop price per side while flat. */
export type EnforcedRiskPlannedStops = Readonly<
  Record<string, Readonly<Record<string, { readonly long?: number; readonly short?: number }>>>
>;

export const DEFAULT_ENFORCED_RISK_MAX_LOSS: EnforcedRiskMaxLoss = { kind: 'percentOfAdjustedBalance', value: 1 };
/** First-time fixed amount: this percent of the adjusted balance, in whole quote-currency units. */
export const DEFAULT_ENFORCED_RISK_AMOUNT_PERCENT = 1;
export const DEFAULT_ENFORCED_RISK_BUFFER_BPS = 5;
/** Generous ceiling: a buffer is a slippage allowance, not a second max loss. */
export const MAX_ENFORCED_RISK_BUFFER_BPS = 1_000;
/** On by default (TEAL-737): an add that needs its stop nearer than this is capped or refused. */
export const DEFAULT_ENFORCED_RISK_MIN_STOP_DISTANCE_PCT = 0.5;
/** Inside the venue band auto stop loss already keeps (`AUTO_STOP_MAX_ADVERSE_MOVE_BPS`, 75%). */
export const MAX_ENFORCED_RISK_MIN_STOP_DISTANCE_PCT = 50;

export const DEFAULT_ENFORCED_RISK_MODE: EnforcedRiskModeSettings = {
  enabled: false,
  maxLoss: DEFAULT_ENFORCED_RISK_MAX_LOSS,
  maxLossByKind: { [DEFAULT_ENFORCED_RISK_MAX_LOSS.kind]: DEFAULT_ENFORCED_RISK_MAX_LOSS.value },
  bufferBps: DEFAULT_ENFORCED_RISK_BUFFER_BPS,
  minStopDistancePct: DEFAULT_ENFORCED_RISK_MIN_STOP_DISTANCE_PCT,
  accountOverrides: {},
};

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

const isPositiveFinite = (value: unknown): value is number =>
  typeof value === 'number' && Number.isFinite(value) && value > 0;

export type EnforcedRiskMaxLossValueError = 'required' | 'notPositive' | 'overHundredPercent';

/** Why a value cannot be a max loss of this kind: percent in (0, 100], amount above 0. */
export const enforcedRiskMaxLossValueError = (
  kind: EnforcedRiskMaxLossKind,
  value: number | null | undefined,
): EnforcedRiskMaxLossValueError | undefined => {
  if (value === null || value === undefined || Number.isNaN(value)) return 'required';
  if (!Number.isFinite(value) || value <= 0) return 'notPositive';
  if (kind === 'percentOfAdjustedBalance' && value > 100) return 'overHundredPercent';
  return undefined;
};

export type EnforcedRiskMinStopDistanceError = 'required' | 'negative' | 'overMax';

/** Why a value cannot be the auto stop floor: a percent in [0, `MAX_ENFORCED_RISK_MIN_STOP_DISTANCE_PCT`]. */
export const enforcedRiskMinStopDistanceError = (
  value: number | null | undefined,
): EnforcedRiskMinStopDistanceError | undefined => {
  if (value === null || value === undefined || Number.isNaN(value)) return 'required';
  if (value < 0) return 'negative';
  if (!Number.isFinite(value) || value > MAX_ENFORCED_RISK_MIN_STOP_DISTANCE_PCT) return 'overMax';
  return undefined;
};

const parseMinStopDistance = (raw: unknown): number | undefined =>
  typeof raw === 'number' && !enforcedRiskMinStopDistanceError(raw) ? raw : undefined;

export const parseEnforcedRiskMaxLoss = (raw: unknown): EnforcedRiskMaxLoss | undefined => {
  if (!isRecord(raw) || typeof raw.value !== 'number') return undefined;
  if (raw.kind !== 'percentOfAdjustedBalance' && raw.kind !== 'amount') return undefined;
  return enforcedRiskMaxLossValueError(raw.kind, raw.value) ? undefined : { kind: raw.kind, value: raw.value };
};

/**
 * The remembered value per kind, valid entries only, with the active max loss always winning for
 * its own kind. Settings stored before the kinds were remembered get just the active one.
 */
export const withEnforcedRiskMaxLossByKind = (
  maxLoss: EnforcedRiskMaxLoss | undefined,
  rawByKind?: unknown,
): EnforcedRiskMaxLossByKind => {
  const byKind: Partial<Record<EnforcedRiskMaxLossKind, number>> = {};
  if (isRecord(rawByKind)) {
    for (const kind of ['percentOfAdjustedBalance', 'amount'] as const) {
      const value = rawByKind[kind];
      if (typeof value === 'number' && !enforcedRiskMaxLossValueError(kind, value)) byKind[kind] = value;
    }
  }
  if (maxLoss) byKind[maxLoss.kind] = maxLoss.value;
  return byKind;
};

/**
 * The value a kind starts from when the user switches to it: its remembered value, else a
 * first-time default. Percent defaults to 1%; an amount defaults to 1% of the adjusted balance,
 * rounded to a whole unit, and stays `undefined` while that balance is unknown (or rounds to
 * zero), so the UI asks for a number instead of guessing one. Never the other kind's number.
 */
export const enforcedRiskMaxLossValueFor = (
  kind: EnforcedRiskMaxLossKind,
  byKind: EnforcedRiskMaxLossByKind | undefined,
  adjustedBalance?: number | null,
): number | undefined => {
  const remembered = byKind?.[kind];
  if (remembered !== undefined && !enforcedRiskMaxLossValueError(kind, remembered)) return remembered;
  if (kind === 'percentOfAdjustedBalance') return DEFAULT_ENFORCED_RISK_MAX_LOSS.value;
  if (typeof adjustedBalance !== 'number' || !Number.isFinite(adjustedBalance) || adjustedBalance <= 0)
    return undefined;
  const amount = Math.round((adjustedBalance * DEFAULT_ENFORCED_RISK_AMOUNT_PERCENT) / 100);
  return amount > 0 ? amount : undefined;
};

const parseOverride = (raw: unknown): EnforcedRiskAccountOverride | undefined => {
  if (!isRecord(raw)) return undefined;
  if (raw.exempt === true) {
    const maxLossByKind = withEnforcedRiskMaxLossByKind(undefined, raw.maxLossByKind);
    return Object.keys(maxLossByKind).length > 0 ? { exempt: true, maxLossByKind } : { exempt: true };
  }
  const maxLoss = parseEnforcedRiskMaxLoss(raw.maxLoss);
  if (!maxLoss) return undefined;
  // Only when it remembers the other kind too, so an override that never switched keeps its old shape
  const maxLossByKind = withEnforcedRiskMaxLossByKind(maxLoss, raw.maxLossByKind);
  const minStopDistancePct = parseMinStopDistance(raw.minStopDistancePct);
  return {
    maxLoss,
    ...(Object.keys(maxLossByKind).length > 1 ? { maxLossByKind } : {}),
    ...(minStopDistancePct === undefined ? {} : { minStopDistancePct }),
  };
};

/** Stored settings with defaults applied field by field; an invalid field falls back alone. */
export const withEnforcedRiskDefaults = (raw: unknown): EnforcedRiskModeSettings => {
  if (!isRecord(raw)) return DEFAULT_ENFORCED_RISK_MODE;
  const bufferBps =
    typeof raw.bufferBps === 'number' &&
    Number.isFinite(raw.bufferBps) &&
    raw.bufferBps >= 0 &&
    raw.bufferBps <= MAX_ENFORCED_RISK_BUFFER_BPS
      ? raw.bufferBps
      : DEFAULT_ENFORCED_RISK_BUFFER_BPS;
  // fromEntries defines own properties, so an account named `__proto__` keeps its override
  const accountOverrides: Record<string, EnforcedRiskAccountOverride> = Object.fromEntries(
    Object.entries(isRecord(raw.accountOverrides) ? raw.accountOverrides : {}).flatMap(([account, value]) => {
      const override = parseOverride(value);
      return override ? [[account, override]] : [];
    }),
  );
  // An unreadable active max loss falls back to percent, at the percent the user last entered
  const maxLoss = parseEnforcedRiskMaxLoss(raw.maxLoss) ?? {
    kind: DEFAULT_ENFORCED_RISK_MAX_LOSS.kind,
    value:
      enforcedRiskMaxLossValueFor(
        DEFAULT_ENFORCED_RISK_MAX_LOSS.kind,
        withEnforcedRiskMaxLossByKind(undefined, raw.maxLossByKind),
      ) ?? DEFAULT_ENFORCED_RISK_MAX_LOSS.value,
  };
  return {
    enabled: raw.enabled === true,
    maxLoss,
    maxLossByKind: withEnforcedRiskMaxLossByKind(maxLoss, raw.maxLossByKind),
    bufferBps,
    minStopDistancePct: parseMinStopDistance(raw.minStopDistancePct) ?? DEFAULT_ENFORCED_RISK_MIN_STOP_DISTANCE_PCT,
    accountOverrides,
    ...(raw.autoStopLoss === true ? { autoStopLoss: true as const } : {}),
  };
};

/** What governs one account: off, exempt, or its max loss (the override, else the global one). */
export type EnforcedRiskAccountPolicy =
  | { readonly kind: 'off' }
  | { readonly kind: 'exempt' }
  | {
      readonly kind: 'enforced';
      readonly maxLoss: EnforcedRiskMaxLoss;
      readonly bufferBps: number;
      /** Auto stop loss's floor (TEAL-737); absent is none, as for a policy built before it. */
      readonly minStopDistancePct?: number;
    };

export const resolveEnforcedRiskAccount = (
  settings: EnforcedRiskModeSettings,
  account: string,
): EnforcedRiskAccountPolicy => {
  if (!settings.enabled) return { kind: 'off' };
  const override = Object.hasOwn(settings.accountOverrides, account) ? settings.accountOverrides[account] : undefined;
  if (override && 'exempt' in override) return { kind: 'exempt' };
  return {
    kind: 'enforced',
    maxLoss: override?.maxLoss ?? settings.maxLoss,
    bufferBps: settings.bufferBps,
    minStopDistancePct:
      override?.minStopDistancePct ?? settings.minStopDistancePct ?? DEFAULT_ENFORCED_RISK_MIN_STOP_DISTANCE_PCT,
  };
};

export const plannedStopFor = (
  plannedStops: EnforcedRiskPlannedStops | undefined,
  account: string,
  symbol: string,
  side: 'long' | 'short',
): number | undefined => {
  const price = plannedStops?.[account]?.[symbol]?.[side];
  return isPositiveFinite(price) ? price : undefined;
};

/**
 * The side's frozen max loss while it still applies: positive, and resolved from the max loss now in force. Undefined
 * once the setting changed, so the host freezes the new one (TEAL-517).
 */
export const frozenMaxLossFor = (
  frozen: EnforcedRiskAutoStopFrozen | undefined,
  account: string,
  symbol: string,
  side: 'long' | 'short',
  current: EnforcedRiskMaxLoss,
): number | undefined => {
  const record = isRecord(frozen) && Object.hasOwn(frozen, account) ? frozen[account] : undefined;
  const bySymbol = isRecord(record) && Object.hasOwn(record, symbol) ? record[symbol] : undefined;
  const entry = isRecord(bySymbol) ? bySymbol[side] : undefined;
  if (!isRecord(entry) || !isPositiveFinite(entry.value)) return undefined;
  const from = parseEnforcedRiskMaxLoss(entry.from);
  return from && from.kind === current.kind && from.value === current.value ? entry.value : undefined;
};
