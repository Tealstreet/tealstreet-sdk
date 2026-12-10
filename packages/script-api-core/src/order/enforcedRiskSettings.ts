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

export type EnforcedRiskAccountOverride = { readonly maxLoss: EnforcedRiskMaxLoss } | { readonly exempt: true };

export interface EnforcedRiskModeSettings {
  readonly enabled: boolean;
  readonly maxLoss: EnforcedRiskMaxLoss;
  /** Slippage assumed on market-filled legs, in basis points. */
  readonly bufferBps: number;
  /** Keyed by account name, like the per-account max-drawdown map. */
  readonly accountOverrides: Readonly<Record<string, EnforcedRiskAccountOverride>>;
}

/** Account name -> symbol -> the planned stop price per side while flat. */
export type EnforcedRiskPlannedStops = Readonly<
  Record<string, Readonly<Record<string, { readonly long?: number; readonly short?: number }>>>
>;

export const DEFAULT_ENFORCED_RISK_MAX_LOSS: EnforcedRiskMaxLoss = { kind: 'percentOfAdjustedBalance', value: 1 };
export const DEFAULT_ENFORCED_RISK_BUFFER_BPS = 5;
/** Generous ceiling: a buffer is a slippage allowance, not a second max loss. */
export const MAX_ENFORCED_RISK_BUFFER_BPS = 1_000;

export const DEFAULT_ENFORCED_RISK_MODE: EnforcedRiskModeSettings = {
  enabled: false,
  maxLoss: DEFAULT_ENFORCED_RISK_MAX_LOSS,
  bufferBps: DEFAULT_ENFORCED_RISK_BUFFER_BPS,
  accountOverrides: {},
};

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

const isPositiveFinite = (value: unknown): value is number =>
  typeof value === 'number' && Number.isFinite(value) && value > 0;

export const parseEnforcedRiskMaxLoss = (raw: unknown): EnforcedRiskMaxLoss | undefined => {
  if (!isRecord(raw) || !isPositiveFinite(raw.value)) return undefined;
  if (raw.kind === 'percentOfAdjustedBalance' && raw.value <= 100) return { kind: raw.kind, value: raw.value };
  if (raw.kind === 'amount') return { kind: raw.kind, value: raw.value };
  return undefined;
};

const parseOverride = (raw: unknown): EnforcedRiskAccountOverride | undefined => {
  if (!isRecord(raw)) return undefined;
  if (raw.exempt === true) return { exempt: true };
  const maxLoss = parseEnforcedRiskMaxLoss(raw.maxLoss);
  return maxLoss ? { maxLoss } : undefined;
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
  return {
    enabled: raw.enabled === true,
    maxLoss: parseEnforcedRiskMaxLoss(raw.maxLoss) ?? DEFAULT_ENFORCED_RISK_MAX_LOSS,
    bufferBps,
    accountOverrides,
  };
};

/** What governs one account: off, exempt, or its max loss (the override, else the global one). */
export type EnforcedRiskAccountPolicy =
  | { readonly kind: 'off' }
  | { readonly kind: 'exempt' }
  | { readonly kind: 'enforced'; readonly maxLoss: EnforcedRiskMaxLoss; readonly bufferBps: number };

export const resolveEnforcedRiskAccount = (
  settings: EnforcedRiskModeSettings,
  account: string,
): EnforcedRiskAccountPolicy => {
  if (!settings.enabled) return { kind: 'off' };
  const override = Object.hasOwn(settings.accountOverrides, account) ? settings.accountOverrides[account] : undefined;
  if (override && 'exempt' in override) return { kind: 'exempt' };
  return { kind: 'enforced', maxLoss: override?.maxLoss ?? settings.maxLoss, bufferBps: settings.bufferBps };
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
