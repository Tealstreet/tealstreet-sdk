/** Per-trader builder rates on Lighter and AsterDEX (TEAL-758); basis points everywhere but the venue's own unit. */
import type { LighterBuilderApprovalFeeCaps } from './lighter/lighter.builder-approval';

import { builderFeeDecision } from './rust/builderFeeDecision';

/** What a trader with no rate of their own pays, by fee protocol. */
export const STANDARD_BUILDER_FEE_BPS = { asterdex: 1, lighter: 2.5 } as const;
/** Neither venue lets a builder charge more. */
export const MAX_BUILDER_FEE_BPS = 10;

export type BuilderFeeRateProtocol = keyof typeof STANDARD_BUILDER_FEE_BPS;

/** The venue's protocol when each trader can pay their own rate there. */
export function builderFeeRateProtocol(venue: string): BuilderFeeRateProtocol | undefined {
  const protocol = builderFeeDecision(venue, 'trading', false);
  return protocol === 'lighter' || protocol === 'asterdex' ? protocol : undefined;
}

/** Whole hundredths of a basis point: both venues' 1e-6 of notional. */
function rateUnits(bps: number): number {
  const units = Math.round(bps * 100);
  if (!(units >= 0 && units <= MAX_BUILDER_FEE_BPS * 100) || Math.abs(bps * 100 - units) > 1e-6)
    throw new Error(`A builder rate must be 0 to ${MAX_BUILDER_FEE_BPS} bps in steps of 0.01`);
  return units;
}

export function isBuilderFeeBps(value: unknown): value is number {
  if (typeof value !== 'number') return false;
  try {
    rateUnits(value);
    return true;
  } catch {
    return false;
  }
}

/** The approval a Lighter trader signs: takers at their own rate, nothing for makers or spot. */
export function lighterApprovalFeeCaps(bps: number): LighterBuilderApprovalFeeCaps {
  return { maxPerpsMakerFee: 0, maxPerpsTakerFee: rateUnits(bps), maxSpotMakerFee: 0, maxSpotTakerFee: 0 };
}

/** Aster's decimal `feeRate` / `maxFeeRate`, never in exponent form. */
export function asterBuilderFeeRate(bps: number): string {
  const units = rateUnits(bps);
  return units === 0 ? '0' : `0.${String(units).padStart(6, '0').replace(/0+$/, '')}`;
}

/**
 * The rate to give the engine. A trader never pays more than they approved, so a raised
 * rate waits at the old cap until they approve it.
 *
 * `approvedBps`: the cap read from the venue, 0 or `null` when there is no approval (the
 * venue then refuses with the reason), `undefined` when it could not be read.
 */
export function chargeableBuilderFeeBps(
  protocol: BuilderFeeRateProtocol,
  assignedBps: number,
  approvedBps: number | null | undefined,
): number {
  if (approvedBps === undefined) return Math.min(assignedBps, STANDARD_BUILDER_FEE_BPS[protocol]);
  return approvedBps ? Math.min(assignedBps, approvedBps) : assignedBps;
}
