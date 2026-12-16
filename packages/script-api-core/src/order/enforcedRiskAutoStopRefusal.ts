import { AUTO_STOP_MAX_ADVERSE_MOVE_BPS } from './enforcedRisk';

/**
 * TEAL-643: what a venue's refusal of an auto stop for its distance from the market teaches about the venue's band, as
 * the farthest adverse move from the reference in basis points (the book's `autoStopMaxAdverseMoveBps` for the side). It is
 * relative to the reference, so a band learned before the market moves still holds after.
 *
 * Read from the refusal's own words, never from a list of venues:
 * - Bybit names the bound as a share of its base price (`StopLoss(0):1000 < 10_pcnt of base:451101000`): a long's
 *   stop must stay above it, a short's below. The direction must match the side, or nothing is learned.
 * - Hyperliquid names the distance (`Order price cannot be more than 80% away from the reference price`).
 * - Any other refusal must say the price is too far from the market (`DISTANCE_REFUSAL`) and must not be about
 *   something else (`NOT_DISTANCE`); it halves the refused price's distance, never nearer than `MIN_GUESSED_BPS`.
 *
 * Undefined when the refusal is not about distance, or teaches nothing nearer than both the band the stop was priced in
 * and the refused price: the caller then backs off as for any refusal, so no price loops. A nearer band can still price
 * the same stop (an entry resting past it), so the caller compares the final price with the refused one before resending.
 */
export const autoStopMoveAfterRefusal = (input: {
  readonly isLong: boolean;
  readonly reference: number;
  readonly message: string;
  /** The stop price the venue refused, when the caller knows it: required for a refusal that names no bound. */
  readonly rejectedPrice?: number;
  /** The band the refused stop was priced in, when one was already learned (bps). */
  readonly maxAdverseMoveBps?: number;
}): number | undefined => {
  const { isLong, reference, message, rejectedPrice } = input;
  if (!(reference > 0) || typeof message !== 'string') return undefined;
  const current =
    typeof input.maxAdverseMoveBps === 'number' && input.maxAdverseMoveBps > 0
      ? Math.min(input.maxAdverseMoveBps, AUTO_STOP_MAX_ADVERSE_MOVE_BPS)
      : AUTO_STOP_MAX_ADVERSE_MOVE_BPS;
  // a refused price nearer the market than the reference was not refused for being too far
  const refused =
    typeof rejectedPrice === 'number' && rejectedPrice > 0
      ? ((isLong ? reference - rejectedPrice : rejectedPrice - reference) / reference) * 10_000
      : undefined;
  if (refused !== undefined && !(refused > 0)) return undefined;
  const learned = learnedMove(isLong, message, refused);
  if (learned === undefined || !(learned > 0) || learned >= current) return undefined;
  if (refused !== undefined && learned >= refused) return undefined;
  return learned;
};

/** A stated bound is the venue's base or reference, not ours: stay this share of the allowed move inside it. */
const STATED_BOUND_SHARE = 0.9;
/** The nearest band a refusal that names no bound can teach: the stop never comes nearer than a 25% adverse move. */
const MIN_GUESSED_BPS = 2_500;

const BYBIT_BOUND = /\b(?:Partial)?StopLoss\(\d+\):\d+\s*([<>])\s*(\d+(?:\.\d+)?)_pcnt of base:\d+/i;
const PERCENT_AWAY = /\bmore than (\d+(?:\.\d+)?)% away from the (?:reference|oracle|mark) price\b/i;
const DISTANCE_REFUSAL =
  /\b(?:price|trigger)\b.*?(?:\baway from\b|\btoo far\b|\bdeviat\w*|\bout of (?:the )?(?:\w+ )?range\b|\boutside (?:the )?(?:\w+ )?range\b|\bprice (?:band|limit)\b)/i;
const NOT_DISTANCE = /\b(?:liquidation|precision|count|quantity|qty|size|tick|decimal)\b/i;

/**
 * The refusal is about the stop's distance from the market (the shapes `autoStopMoveAfterRefusal` reads), whether or not
 * it teaches a nearer band: the host never sends that price again.
 */
export const autoStopRefusedForDistance = (message: string): boolean =>
  typeof message === 'string' &&
  (BYBIT_BOUND.test(message) ||
    PERCENT_AWAY.test(message) ||
    (DISTANCE_REFUSAL.test(message) && !NOT_DISTANCE.test(message)));

const learnedMove = (isLong: boolean, message: string, refused: number | undefined): number | undefined => {
  const bybit = BYBIT_BOUND.exec(message);
  if (bybit) {
    // a long's stop refused for sitting under the bound, a short's for sitting over it; anything else is not ours
    if (bybit[1] !== (isLong ? '<' : '>')) return undefined;
    const share = Number(bybit[2]) / 100;
    return withinStatedBound((isLong ? 1 - share : share - 1) * 10_000, refused);
  }
  const away = PERCENT_AWAY.exec(message);
  if (away) return withinStatedBound(Number(away[1]) * 100, refused);
  if (refused === undefined || !DISTANCE_REFUSAL.test(message) || NOT_DISTANCE.test(message)) return undefined;
  return Math.max(refused / 2, MIN_GUESSED_BPS);
};

/** Headroom inside a stated bound; a refused price inside the bound itself cannot be the one the venue refused. */
const withinStatedBound = (bound: number, refused: number | undefined): number | undefined =>
  bound > 0 && (refused === undefined || refused >= bound) ? bound * STATED_BOUND_SHARE : undefined;
