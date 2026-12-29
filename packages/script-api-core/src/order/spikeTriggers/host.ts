import type { SpikeClaimAnswer } from './claimAnswers';
import type {
  SpikeAccountView,
  SpikeEngine,
  SpikeEventStep,
  SpikeMessage,
  SpikeMessageParam,
  SpikeRecordStep,
  SpikeSendStep,
  SpikeStep,
  SpikeUnfinished,
} from './engine';
import type { SpikeAnswer, SpikeExecutor, SpikeStopsWait } from './execute';
import type { SpikeFirings } from './types';
import type { SpikeElection } from './election';

import { joinSpikeMessages } from './messages';
import { isReadableSpikeRule, spikeRuleId, spikeRuleState } from './rules';
import { spikeProblemText } from './ruleText';
import { spikeStopsLeftMessage } from './stopsLeft';

/** One ticker row as `store.subscribeTickerReceipts` reports it (SDK `ticker-interest.md`). */
export type SpikePriceReceipt = {
  readonly symbol: string;
  readonly last: number;
  /** The row's last is a traded price, not a mark or mid standing in for one. */
  readonly lastIsTrade: boolean;
  /** The venue sent this last in this row, rather than the store keeping an older one. */
  readonly lastReported: boolean;
};

export type SpikeSettings = {
  /** The setting's rules as stored, unreadable ones included. */
  readonly rules: readonly unknown[];
  /** Whether this device's copy is known to match the server's, and at which revision. */
  readonly current: boolean;
  readonly revision: number | null;
};

/** What a host knows of one firing beyond the server's record that it was claimed. */
export type SpikeOutcome = {
  readonly id: string;
  readonly ruleId: string;
  /** False until its first order is handed over, so a firing whose claim was never answered reads as unsent. */
  readonly sent: boolean;
  /** Its steps as sent, not confirmed and not sent, once it stopped partway; and the stops its close left open. */
  readonly stopped?: SpikeMessage;
};

export interface SpikeHostDeps {
  readonly engine: SpikeEngine;
  /** The account the engine was made for: rules under other keys are never its to report. */
  readonly accountKey: string;
  /** Whether the exchange can report an order's fills; undefined until its engine has said, so asked each time. */
  readonly provesFills: () => boolean | undefined;
  readonly createExecutor: (answer: SpikeAnswer) => SpikeExecutor;
  readonly election: Pick<SpikeElection, 'read' | 'noteFrame' | 'release' | 'leadsBrowser'>;
  readonly readSettings: () => SpikeSettings;
  /** Whether the position list is the exchange's current one; an old empty one would spend a rule on closing nothing. */
  readonly positionsCurrent: () => boolean;
  /** Asked while an armed rule waits on a settings copy that is not current. */
  readonly requestSettingsRead: () => void;
  readonly readView: (symbols: ReadonlySet<string>, labels: ReadonlySet<string>) => SpikeAccountView;
  readonly claim: (firing: SpikeRecordStep) => Promise<SpikeClaimAnswer | undefined>;
  readonly readFirings: () => Promise<SpikeFirings | undefined>;
  readonly onFirings: (firings: SpikeFirings) => void;
  readonly onEvent: (event: SpikeEventStep) => void;
  /** Keeps how far a firing got, before the step that takes it there. */
  readonly noteOutcome: (
    firing: Pick<SpikeOutcome, 'id' | 'ruleId'>,
    change: Partial<Pick<SpikeOutcome, 'sent' | 'stopped'>>,
  ) => void;
  /** Keeps what this page would leave behind if it closed now. */
  readonly saveUnfinished: (rows: readonly SpikeUnfinished[]) => void;
  /** Reports what an earlier page of this browser left behind; false while the account's orders are not read. */
  readonly reportLeftBehind: (firings: SpikeFirings) => boolean;
  /** Which symbols' price rows to keep receiving. */
  readonly watch: (symbols: readonly string[]) => void;
  /** Monotonic ms, and the wall clock beside it: a gap only the wall clock saw is a sleep. */
  readonly now: () => number;
  readonly wallNow: () => number;
  /** The engine broke and the host has stopped for good; what it left working stays in `saveUnfinished`. */
  readonly onFailed: (error: unknown) => void;
}

/** Runs at least this often, so a lapsed settings copy or lease is noticed on a quiet account. */
export const SPIKE_TICK_MAX_MS = 1_000;
/** An earlier page's last orders have reached the account's list by then. */
export const SPIKE_LEFT_BEHIND_WAIT_MS = 5_000;
/** The two clocks part this far only across a sleep. */
const SLEEP_GAP_MS = 3_000;

const field = (rule: unknown, name: string): unknown =>
  typeof rule === 'object' && rule !== null ? (rule as Record<string, unknown>)[name] : undefined;
const textField = (rules: readonly unknown[], name: string) =>
  new Set(rules.map((rule) => field(rule, name)).filter((value): value is string => typeof value === 'string'));

const STALE_REASON = /^trade\.spike-trigger-(?:not-fired|stop)-stale-settings$/;
const POSITIONS_LATE: SpikeMessage = {
  key: 'trade.spike-trigger-stop-position-late',
  params: {},
  text: 'the position did not update in time',
};
const namedParam = (param: SpikeMessageParam): SpikeMessageParam => {
  if (typeof param !== 'object') return param;
  if ('parenthesized' in param) return { parenthesized: namedParam(param.parenthesized) };
  return STALE_REASON.test(param.key) ? POSITIONS_LATE : param;
};
/** The engine knows one reason for data that is not current, the settings; here it was the positions. */
const namingPositions = (step: SpikeEventStep): SpikeEventStep => ({
  ...step,
  message: {
    ...step.message,
    params: Object.fromEntries(Object.entries(step.message.params).map(([name, param]) => [name, namedParam(param)])),
  },
});

const english = (param: SpikeMessageParam | undefined): string => {
  if (typeof param !== 'object') return String(param ?? '');
  if (!('parenthesized' in param)) return param.text;
  const inner = english(param.parenthesized);
  return inner ? ` (${inner})` : '';
};
/** The stop with the firing's steps as they were just before it: the engine's own stop only counts what was placed. */
const namingSteps = (stopped: SpikeEventStep, before: SpikeMessage | null | undefined): SpikeEventStep => {
  if (!before || !('unsent' in before.params)) return stopped;
  const { sent, unconfirmed, unsent } = before.params;
  const { reason } = stopped.message.params;
  return {
    ...stopped,
    message: {
      key: 'trade.spike-trigger-stopped-steps',
      params: { reason: reason ?? '', sent, unconfirmed, unsent },
      text: `Spike rule stopped${english(reason)}. Sent: ${english(sent)}. Not confirmed: ${english(unconfirmed)}. Not sent: ${english(unsent)}`,
    },
  };
};

const ONE_ACTION = { kind: 'oneActionOnly' } as const;
const notRunning = (ruleId: string, symbol: string): SpikeEventStep => {
  const reason = { key: 'trade.spike-problem-one-action-only', params: {}, text: spikeProblemText(ONE_ACTION) };
  return {
    step: 'event',
    kind: 'ruleRefused',
    feed: true,
    ruleId,
    message: {
      key: 'trade.spike-trigger-rule-not-running',
      params: { symbol, reason },
      text: `The spike rule on ${symbol} is not running. ${reason.text}`,
    },
  };
};

/**
 * Runs one account's spike engine in this process: feeds it prices, the account and the settings, and carries out its
 * steps. It decides nothing itself: when a rule fires, what it sends and what the trader hears are all the engine's.
 */
export const createSpikeHost = (deps: SpikeHostDeps) => {
  const { engine } = deps;
  let disposed = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  /** The rules of the last copy known to match the server, the only ones a claim can land for. */
  let confirmed: readonly unknown[] = [];
  let configured: readonly unknown[] | undefined;
  let firings: SpikeFirings = {};
  let firingsRead = false;
  /** Whether the server's own list was read, which `firingsRead` does not promise. */
  let firingsKnown = false;
  let leftBehindReported = false;
  let saved = '[]';
  let unfinished: readonly SpikeUnfinished[] = [];
  const startedAt = deps.now();
  let standing = '';
  let watched = '';
  let clockGap = deps.wallNow() - deps.now();
  /** Symbols whose last trade is not yet known since prices were interrupted. */
  const awaitingTrade = new Set<string>();
  const traded = new Set<string>();
  const firingSymbols = new Map<string, string>();
  /** Refused rules the trader was told about, by the edit they were told for. */
  const toldNotRunning = new Set<string>();

  /** Read once per call: it crosses into wasm on every price. */
  let viewed: SpikeAccountView | undefined;
  const view = () => {
    const rules = configured ?? [];
    return (viewed ??= deps.readView(textField(rules, 'symbol'), textField(rules, 'account')));
  };

  /** Filled closes whose stops are still being dealt with, which the engine is done with. */
  const stopsWaits = new Map<number, SpikeStopsWait>();

  const keepUnfinished = () => {
    unfinished = engine.unfinished();
    const waits = [...stopsWaits.values()].map(({ firingId, ...stops }) => ({
      firingId,
      claimed: true,
      message: null,
      resting: [],
      stops,
    }));
    const rows = [...unfinished, ...waits];
    const text = JSON.stringify(rows);
    if (text === saved) return;
    saved = text;
    deps.saveUnfinished(rows);
  };

  type Notes = { readonly steps?: SpikeMessage; readonly stops?: SpikeMessage };
  /** Each firing's line in the panel: its steps and the stops it left are both kept, whichever came last. */
  const notes = new Map<string, Notes>();
  const note = (id: string, ruleId: string, added: Notes) => {
    const { steps, stops } = { ...notes.get(id), ...added };
    notes.set(id, { steps, stops });
    deps.noteOutcome({ id, ruleId }, { stopped: joinSpikeMessages([steps, stops].filter((m) => m !== undefined)) });
  };

  const report = (step: SpikeEventStep, before: readonly SpikeUnfinished[]) => {
    const named = deps.positionsCurrent() ? step : namingPositions(step);
    const event =
      step.kind === 'stopped'
        ? namingSteps(named, before.find((row) => row.firingId === step.firingId)?.message)
        : named;
    // the panel keeps saying it after the notice is gone
    if (step.firingId && step.ruleId && (event !== named || step.kind === 'partlySent'))
      note(step.firingId, step.ruleId, { steps: event.message });
    deps.onEvent(event);
  };

  const send = async (step: SpikeSendStep) => {
    const end = await executor.send(step);
    // cut short, it stays in what is saved, and the next host says that the stops were kept
    if (disposed || end === 'interrupted') return;
    if (stopsWaits.delete(step.id)) keepUnfinished();
    const { action, ruleId, firingId } = step;
    if (!end || action.kind !== 'close') return;
    const message = spikeStopsLeftMessage(action, end);
    note(firingId, ruleId, { stops: message });
    deps.onEvent({ step: 'event', kind: 'stopsLeft', feed: true, ruleId, firingId, message });
  };

  const run = (steps: readonly SpikeStep[]) => {
    const before = unfinished;
    // before anything is sent: the page may close at any point after
    if (steps.length > 0) keepUnfinished();
    for (const step of steps) {
      if (step.step === 'record') {
        deps.noteOutcome(step, {});
        const symbol = field(
          configured?.find((rule) => spikeRuleId(rule) === step.ruleId),
          'symbol',
        );
        if (typeof symbol === 'string') firingSymbols.set(step.id, symbol);
      }
      if (step.step === 'send') deps.noteOutcome({ id: step.firingId, ruleId: step.ruleId }, { sent: true });
      if (step.step === 'event') report(step, before);
      else if (step.step === 'send') void send(step);
      else if (step.step === 'cancel') void executor.cancel(step);
      else void recordFiring(step);
    }
  };

  // answered in a turn of its own: a refusal can come back while the steps around it are still being run
  const executor = deps.createExecutor((id, result, stops) => {
    if (stops) stopsWaits.set(id, stops);
    queueMicrotask(() => call((now) => engine.resolve(id, result, view(), now)));
  });

  const recordFiring = async (step: SpikeRecordStep) => {
    const answer = await deps.claim(step);
    // an unclear claim may have landed: the engine's own timeout ends it, and nothing is sent
    if (answer) call((now) => engine.recordResult(step.id, answer, view(), now));
    void refreshFirings();
  };

  /** Rules disarmed, edited or removed here stop at once; what this device added waits until the server has it. */
  const rulesToRun = ({ rules, current }: SpikeSettings): readonly unknown[] => {
    if (current) {
      confirmed = rules;
      return rules;
    }
    return confirmed.filter((rule) => {
      const local = rules.find((candidate) => spikeRuleId(candidate) === spikeRuleId(rule));
      return local !== undefined && field(local, 'updatedAt') === field(rule, 'updatedAt');
    });
  };

  /** Every rule reaches the engine through here: one stored before its exchange was checked may already be armed. */
  const refusingUnproven = (rules: readonly unknown[]): readonly unknown[] => {
    const proves = deps.provesFills();
    if (proves) return rules;
    return rules.filter((rule) => {
      const actions = field(rule, 'actions');
      if (!Array.isArray(actions) || actions.length <= 1) return true;
      // still loading: it is handed over, or refused, once the exchange has said
      if (proves === undefined || !isReadableSpikeRule(rule) || rule.accountKey !== deps.accountKey) return false;
      const edit = `${rule.id} ${rule.updatedAt}`;
      const { kind } = spikeRuleState(rule, firings, deps.wallNow());
      if (kind === 'disarmed' || kind === 'fired' || toldNotRunning.has(edit)) return false;
      toldNotRunning.add(edit);
      deps.onEvent(notRunning(rule.id, rule.symbol));
      return false;
    });
  };

  const interrupt = (now: number, symbols: Iterable<string> = engine.watchedSymbols()) => {
    for (const symbol of symbols) {
      awaitingTrade.add(symbol);
      traded.delete(symbol);
      run(engine.resetSymbol(symbol, now));
    }
  };

  /** The clocks, settings and standing are read before every call, since each can lapse without an event. */
  const prepare = (now: number) => {
    const gap = deps.wallNow() - now;
    if (Math.abs(gap - clockGap) > SLEEP_GAP_MS) interrupt(now);
    clockGap = gap;

    const settings = deps.readSettings();
    const rules = refusingUnproven(rulesToRun(settings));
    const changed =
      configured === undefined ||
      rules.length !== configured.length ||
      rules.some((rule, index) => rule !== configured?.[index]);
    if (changed) {
      configured = rules;
      viewed = undefined;
      run(engine.configure(rules, firings, view(), now));
    }
    // the engine holds a crossing for a moment on either, claims nothing meanwhile, then says it did not act
    const current = settings.current && settings.revision !== null && deps.positionsCurrent();
    run(engine.setSettingsCurrent(current, settings.revision ?? 0, view(), now));
    if (!settings.current) deps.requestSettingsRead();

    // last: a firing already claimed here may send its next step in the call that learns the lease went, as no other
    // host continues it and nothing goes out twice
    const election = deps.election.read();
    if (election.standing !== standing || election.takeover) {
      standing = election.standing;
      run(engine.setStanding(election.standing, election.takeover, now));
    }
  };

  const settle = () => {
    const active = new Set(unfinished.map(({ firingId }) => firingId));
    for (const id of firingSymbols.keys()) if (!active.has(id)) firingSymbols.delete(id);
    // a once rule is spent as it fires, and its later orders are still checked against the price
    const symbols = [...new Set([...engine.watchedSymbols(), ...firingSymbols.values()])];
    const key = symbols.join('\n');
    if (key !== watched) {
      watched = key;
      for (const symbol of symbols) if (!traded.has(symbol)) awaitingTrade.add(symbol);
      deps.watch(symbols);
    }
    clearTimeout(timer);
    const wake = engine.nextWake();
    const wait = wake === undefined ? SPIKE_TICK_MAX_MS : Math.min(Math.max(wake - deps.now(), 0), SPIKE_TICK_MAX_MS);
    timer = setTimeout(() => call((now) => engine.tick(view(), now)), wait);
  };

  const stop = () => {
    disposed = true;
    clearTimeout(timer);
    deps.watch([]);
    deps.election.release();
    executor.dispose();
    engine.free();
  };

  const call = (act: (now: number) => SpikeStep[]) => {
    // nothing is armed on a guess: until the firings are read a spent rule would look unspent
    if (disposed || !firingsRead) return;
    try {
      callEngine(act);
    } catch (error) {
      // a wasm engine that trapped answers nothing any more
      stop();
      deps.onFailed(error);
    }
  };

  const callEngine = (act: (now: number) => SpikeStep[]) => {
    const now = deps.now();
    viewed = undefined;
    prepare(now);
    run(act(now));
    keepUnfinished();
    if (
      !leftBehindReported &&
      firingsKnown &&
      now - startedAt >= SPIKE_LEFT_BEHIND_WAIT_MS &&
      deps.election.leadsBrowser()
    )
      leftBehindReported = deps.reportLeftBehind(firings);
    settle();
  };

  const refreshFirings = async () => {
    const read = await deps.readFirings();
    if (disposed) return;
    if (read) {
      firings = read;
      firingsKnown = true;
      deps.onFirings(read);
      configured = undefined;
    }
    // unread, the claim still refuses a rule that already fired
    firingsRead = true;
    call((now) => engine.tick(view(), now));
  };

  void refreshFirings();

  return {
    onPrices: (receipts: readonly SpikePriceReceipt[]) => {
      for (const { symbol, last, lastIsTrade, lastReported } of receipts) {
        // kept only for a running firing's orders
        if (!engine.watchedSymbols().includes(symbol)) continue;
        call((now) => {
          const isTrade = lastIsTrade && Number.isFinite(last) && last > 0;
          // the last fell back to a mark or mid: a move between the two is no traded move
          if (!isTrade && traded.has(symbol)) interrupt(now, [symbol]);
          if (isTrade && lastReported) {
            awaitingTrade.delete(symbol);
            traded.add(symbol);
          }
          return engine.observe(symbol, isTrade && !awaitingTrade.has(symbol) ? last : null, view(), now);
        });
      }
    },
    /** The price stream dropped or the engine behind it was replaced: nothing that crossed before may send. */
    onPricesInterrupted: () =>
      call((now) => {
        interrupt(now);
        return [];
      }),
    onAccountFrame: (health: Parameters<SpikeElection['noteFrame']>[0]) => {
      deps.election.noteFrame(health);
      call((now) => engine.onAccount(view(), now));
    },
    onSettingsChanged: () => call((now) => engine.tick(view(), now)),
    refreshFirings,
    /** Leaves the account: resting limits are cancelled and chases stopped, then nothing here acts again. */
    dispose: () => {
      if (disposed) return;
      try {
        if (firingsRead) run(engine.setStanding('off', false, deps.now()));
      } finally {
        stop();
      }
    },
  };
};

export type SpikeHost = ReturnType<typeof createSpikeHost>;
