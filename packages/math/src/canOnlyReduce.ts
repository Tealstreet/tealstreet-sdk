/**
 * Whether an order can only reduce a position (TEAL-1400): it is `flagged` reduce-only or close, or it is an `exit`
 * (stop loss, take profit, trailing stop, or a linked pair of them). Spot holds no position, so an exit that buys there
 * is an ordinary buy. Rust: `can_only_reduce` in `sdk-rs/position-math`.
 */
export const canOnlyReduce = (flagged: boolean, exit: boolean, spotBuy: boolean): boolean =>
  flagged || (exit && !spotBuy);
