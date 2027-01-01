// The CLI gate's TypeScript as it shipped before TEAL-751 moved it into the crate, kept here only as the
// parity oracle for `cliFamilies.ts`; nothing else imports it. Change it only with `src/cli_gate.rs`,
// for a deliberate change of the CLI's rule.

/**
 * The CLI's enforced-risk wording. Where web says the same thing (`enforcedRiskRuntimeMessages.ts`, English
 * defaults) the text matches it; the refusals themselves come from the shared core's `message`.
 */

/** Whole amounts in the risk currency, trimmed of float noise: 100 USDT, 0.0021 BTC. */
export const displayLoss = (amount: number) => String(Number(amount.toPrecision(6)));
export const displaySize = (size: number) => String(Number(size.toPrecision(12)));

export const cliRiskMessages = {
  sizedDown: (from: number, to: number, maxLoss: number, currency: string) =>
    `Sized down from ${displaySize(from)} to ${displaySize(to)} to fit the max loss of ${displayLoss(maxLoss)} ${currency}.`,
  sizedDownMode: (from: number, to: number) =>
    `Sized down from ${displaySize(from)} to ${displaySize(to)} to fit enforced risk mode.`,
  closeOnly: (reducing: number, requested: number, reason: string) =>
    `Sent only the closing ${displaySize(reducing)}. The new ${displaySize(requested)} was not sent.${reason}`,
  belowMinimum: (maxLoss: string, sent: number, minimum: number) =>
    `Not sent. Sized down to fit ${maxLoss}, this order would be ${displaySize(sent)}, below the market's minimum of ${displaySize(minimum)}.`,
  maxLossDescription: (maxLoss: number, currency: string) => `the max loss of ${displayLoss(maxLoss)} ${currency}`,
  mode: () => 'enforced risk mode',
  flipRefused: () =>
    'Not sent. Enforced risk mode would send this as a close and a new order in the other direction. Close the position first, then place the new order.',
  stopSlot: () =>
    'Not sent. Enforced risk mode sends this order with the stop loss it was checked against, and the order carries a different one. Remove the order’s own stop loss, or set the planned stop to it.',
  notSent: (message: string) => `Not sent. ${message}`,
  accountNotLoaded: () => 'Not sent. The account’s data is not loaded yet.',
  accountUnknown: () => 'Not sent. Enforced risk mode cannot tell which saved account this order is for.',
  cannotConfirmFills: (venue: string, algo?: 'chase' | 'TWAP') =>
    algo
      ? `Not started. Enforced risk mode can't confirm fills on ${venue} from the CLI yet, so it can't count this ${algo} toward your max loss. A reduce-only ${algo} still starts.`
      : `Not sent. Enforced risk mode can't confirm fills on ${venue} from the CLI yet, so it can't count this order toward your max loss. Place the order from the web app.`,
  marketStopUnsupported: () =>
    "Not sent. This venue can't place a stop loss with a market order, and enforced risk mode needs one to open this position.",
  marketStopOversized: (max: number) =>
    `Not sent. This venue can't place a stop loss with a market order larger than ${displaySize(max)}, and enforced risk mode needs one to open this position.`,
  restingNeedsStop: () => "The CLI can't attach a stop loss to a resting order yet.",
  algoNeedsStop: (kind: 'chase' | 'TWAP') =>
    `Not started. A ${kind} can't carry a stop loss, so under enforced risk mode an opening ${kind} starts only beside a position whose stops already cover it. A reduce-only ${kind} still starts.`,
  algoSizedDown: (kind: 'chase' | 'TWAP', reason: string) => `${kind}: ${reason}`,
};
