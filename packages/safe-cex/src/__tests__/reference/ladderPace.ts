/**
 * TEAL-1219: the Rust engine's `OrderLimit` (`sdk-rs/engine/src/order_pace.rs`): a placement of
 * several orders sends `free` at once and the rest `gapMs` apart. One order alone never waits,
 * unless it is split into more than three lots (TEAL-1227).
 */
export class LadderPace {
  private pacedTo = 0;

  private constructor(
    private readonly free: number,
    private readonly gapMs: number,
  ) {}

  /** The exchange allows `orders` in any `windowMs`. */
  static per = (orders: number, windowMs: number) =>
    new LadderPace(Math.floor((orders * 12) / 100), Math.ceil((windowMs * 10) / (orders * 6)));

  /** The exchange counts orders up to `limit` and takes `perSecond` back off the count. */
  static counter = (limit: number, perSecond: number) =>
    new LadderPace(Math.floor((limit * 70) / 100), 1_000 / perSecond);

  /** Waits for the next of `orders` to be sent; `sent` counts one order's earlier requests. */
  turn = async (orders: number, sent = 0) => {
    if (orders < 2 && sent < 3) return;
    const now = Date.now();
    this.pacedTo = Math.max(now, this.pacedTo) + this.gapMs;
    const wait = this.pacedTo - (this.free + 1) * this.gapMs - now;
    if (wait > 0) await new Promise((resolve) => setTimeout(resolve, wait));
  };
}
