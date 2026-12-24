/**
 * Accounts this page removed while the server ran an algo for them. The page keeps such an
 * account's signer in memory only until the algos have stopped, and only for the cancels of their
 * own orders. The server answers a removal that asks for this with one `account:stopped`.
 */
/** How long a removed account's signer answers; the server's own limit for the stop. */
const STOP_SIGNING_MS = 10_000;
/** The report of a stop that used all of its time still has to arrive. */
const STOP_REPORT_MS = 15_000;

export interface AlgoOrderLeft {
  symbol: string;
  side: string;
  /** Absent when the order was sent and never confirmed. */
  orderId?: string;
}

export interface AlgoStopReport {
  /** `held`: another tab or device holds the account, so its algos keep running. */
  outcome: 'stopped' | 'held' | 'unknown';
  /** Algo orders with no confirmed cancel. For `unknown`, what the page last saw running. */
  open: AlgoOrderLeft[];
}

/** An account frame this long after a start lists the algo, unless the server refused it. */
const START_UNLISTED_MS = 10_000;

interface AlgoStore {
  activeChasers?: ReadonlyArray<{ symbol: string; side: string }>;
  activeTWAPs?: ReadonlyArray<{ id?: string; symbol: string; side: string; status: string }>;
}

/** Symbol and side of every algo that may have an order resting; empty when none is running. */
export function algosRunning(
  { activeChasers = [], activeTWAPs = [] }: AlgoStore,
  justStarted: readonly AlgoOrderLeft[] = [],
): AlgoOrderLeft[] {
  const running = [...activeChasers, ...activeTWAPs.filter(({ status }) => status === 'running'), ...justStarted];
  const byMarket = new Map(running.map(({ symbol, side }) => [`${symbol} ${side}`, { symbol, side }]));
  return [...byMarket.values()];
}

/**
 * The starts this page sent that the server may not list yet. An account removed in that moment
 * still needs its signer: the algo may already have an order resting.
 */
export function createSentAlgoStarts() {
  let sent: Array<{ start: AlgoOrderLeft; at: number }> = [];

  function startOf(op: string, data: unknown, { activeTWAPs = [] }: AlgoStore): unknown {
    if (op === 'chaser:start') return data;
    if (op === 'twap:start' && isRecord(data))
      return { side: data.side, symbol: isRecord(data.activeMarket) ? data.activeMarket.symbol : undefined };
    return op === 'twap:resume' ? activeTWAPs.find(({ id }) => id === data) : undefined;
  }

  return {
    /** Call for every op that was sent; the others are ignored. */
    noteSent(op: string, data: unknown, store: AlgoStore): void {
      const start = startOf(op, data, store);
      if (!isRecord(start) || typeof start.symbol !== 'string' || typeof start.side !== 'string') return;
      sent = [...sent, { start: { symbol: start.symbol, side: start.side }, at: performance.now() }];
    },
    /** Call after each account frame. Without one, however long, a start stays unconfirmed. */
    frameApplied(): void {
      sent = sent.filter(({ at }) => performance.now() - at < START_UNLISTED_MS);
    },
    unconfirmed: (): AlgoOrderLeft[] => sent.map(({ start }) => start),
  };
}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

function readReport(data: unknown): AlgoStopReport | undefined {
  if (!isRecord(data) || !Array.isArray(data.open)) return undefined;
  const { outcome } = data;
  if (outcome !== 'stopped' && outcome !== 'held') return undefined;
  const open = data.open.filter(
    (order): order is AlgoOrderLeft =>
      isRecord(order) && typeof order.symbol === 'string' && typeof order.side === 'string',
  );
  return open.length === data.open.length ? { outcome, open } : undefined;
}

export function createSigningStops<Account>() {
  type Stop = { running: AlgoOrderLeft[]; finish: () => void; onReport: (report: AlgoStopReport) => void };
  /** The accounts that may still sign, by `instanceId`, so one added again is never affected. */
  const signing = new Map<string, Account>();
  const stops = new Map<string, Stop>();
  const idle = new Set<() => void>();

  function end(instanceId: string, report?: AlgoStopReport): void {
    const stop = stops.get(instanceId);
    if (!stop) return;
    stops.delete(instanceId);
    stop.finish();
    stop.onReport(report ?? { outcome: 'unknown', open: stop.running });
    if (stops.size > 0) return;
    for (const done of idle) done();
    idle.clear();
  }

  return {
    signing: signing as ReadonlyMap<string, Account>,

    /**
     * Call once the removal was sent. `wipe` must drop the signer: it runs once, when the page may no
     * longer sign. `onReport` runs exactly once, after it.
     */
    begin(
      { account, instanceId, running }: { account: Account; instanceId: string; running: AlgoOrderLeft[] },
      wipe: () => void,
      onReport: (report: AlgoStopReport) => void,
    ): void {
      let wiped = false;
      const endSigning = () => {
        if (wiped) return;
        wiped = true;
        signing.delete(instanceId);
        try {
          wipe();
        } catch (error) {
          // The signer is already dropped above; the report and the close must still happen.
          console.error('[cosigned] a removed account did not shut down cleanly', error);
        }
      };
      const signingTimer = setTimeout(endSigning, STOP_SIGNING_MS);
      const reportTimer = setTimeout(() => end(instanceId), STOP_REPORT_MS);
      signing.set(instanceId, account);
      stops.set(instanceId, {
        running,
        onReport,
        finish() {
          clearTimeout(signingTimer);
          clearTimeout(reportTimer);
          endSigning();
        },
      });
    },

    /** The server's `account:stopped`; a stop this page is not waiting for changes nothing. */
    settle(instanceId: unknown, data: unknown): void {
      if (typeof instanceId === 'string') end(instanceId, readReport(data));
    },

    /** The server signs over the socket the removal went out on, so its loss ends every stop. */
    connectionLost(): void {
      for (const instanceId of [...stops.keys()]) end(instanceId);
    },

    get size(): number {
      return stops.size;
    },

    whenIdle(done: () => void): void {
      if (stops.size === 0) done();
      else idle.add(done);
    },
  };
}
