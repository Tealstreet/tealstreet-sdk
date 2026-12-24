import { HttpPreparationError } from '@tealstreet/safe-cex-wasm/host';
import { diagnosticConsole } from '../utils/diagnosticRedaction';

// Leave 200 of the documented 1,200 weight/minute for exchange actions and other clients.
const MS_PER_WEIGHT = 60;
const BUCKET_WINDOW_MS = 60_000;
const MAX_PAUSE_MS = 300_000;
const STORAGE_TIMEOUT_MS = 1500;
const STORAGE_COOLDOWN_MS = 30_000;
const DISPATCH_POLL_MS = 100;
const DISPATCH_LEASE_MS = 2000;
const MAX_DISPATCH_WAITERS = 128;
// A chart read queued this long ranks ahead of normal work, still behind Orders and critical reads (AGT-299).
const CHART_AGE_MS = 5000;
const dispatchRealm = Math.random().toString(36).slice(2);
let dispatchSequence = 0;
const availableRefundSlots: number[] = [];
let refundSlotCount = 0;
let refundSequence = 0;
export type InfoReadClass = 'critical' | 'reconciliation' | 'normal' | 'bulk';
export type InfoBudgetOwner = 'page-candle-source' | 'page-frame-fed-writer' | 'account-worker' | 'public-only';
const owners = new Set<InfoBudgetOwner>([
  'page-candle-source',
  'page-frame-fed-writer',
  'account-worker',
  'public-only',
]);
export const closedInfoOwner = (owner: InfoBudgetOwner): InfoBudgetOwner => owners.has(owner) ? owner : 'public-only';
const classes = new Set<InfoReadClass>(['critical', 'reconciliation', 'normal', 'bulk']);
const MAX_SPEND_ROWS = 128;
const MAX_SPEND_KEYS = 64;
let engineSequence = 0;
export const infoBudgetEngine = () => `${dispatchRealm}:${++engineSequence}`;
type Spend = {
  id: string;
  at: number;
  owner: InfoBudgetOwner;
  readClass: InfoReadClass;
  engine: string;
  count: number;
  weight: number;
  ms: number;
};
type SpendFields = Record<`info_spend_${string}`, string | number | boolean>;

function truncationExpiry(value: unknown, now = Date.now()): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) && value > now &&
    value <= now + BUCKET_WINDOW_MS + MAX_PAUSE_MS ? value : undefined;
}

// Retain at most 128 immutable handoffs with exact receipt-clock timestamps.
function recordSpend(state: BudgetState, spend: Spend): void {
  const now = Date.now();
  if (!Number.isFinite(spend.at) || spend.at <= now - BUCKET_WINDOW_MS || spend.at > now) return;
  const rows = (state.spend ?? []).filter((row) => row.at > now - BUCKET_WINDOW_MS && row.at <= now);
  const index = rows.findIndex((row) => row.id === spend.id);
  if (index >= 0) {
    // A transaction can commit before its completion callback times out. Replays
    // merge the same handoff identity, so an uncertain commit never counts twice.
    // An existing handoff is immutable, including its original timestamp.
  } else {
    if (rows.length === MAX_SPEND_ROWS)
      state.spendTruncatedUntil = Math.max(truncationExpiry(state.spendTruncatedUntil, now) ?? 0, rows.shift()!.at + BUCKET_WINDOW_MS);
    rows.push(spend);
  }
  state.spend = rows;
}

function spendFields(state: BudgetState): SpendFields {
  const groups = new Map<
    string,
    {
      owner: InfoBudgetOwner;
      readClass: InfoReadClass;
      count: number;
      weight: number;
      ms: number;
      engines: Set<string>;
    }
  >();
  const now = Date.now();
  for (const row of state.spend ?? []) {
    if (row.at <= now - BUCKET_WINDOW_MS || row.at > now) continue;
    const key = `${row.owner}:${row.readClass}`;
    let group = groups.get(key);
    if (!group) {
      group = { owner: row.owner, readClass: row.readClass, count: 0, weight: 0, ms: 0, engines: new Set() };
      groups.set(key, group);
    }
    group.count += row.count;
    group.weight += row.weight;
    group.ms += row.ms;
    group.engines.add(row.engine);
  }
  const fields: SpendFields = {
    info_spend_window_ms: BUCKET_WINDOW_MS,
    info_spend_truncated: truncationExpiry(state.spendTruncatedUntil, now) !== undefined,
  };
  [...groups.values()]
    .sort((a, b) => b.ms - a.ms)
    .slice(0, 3)
    .forEach((row, i) => {
      const prefix = `info_spend_${i + 1}` as const;
      fields[`${prefix}_owner`] = row.owner;
      fields[`${prefix}_class`] = row.readClass;
      fields[`${prefix}_count`] = Math.min(3_600_000, Math.round(row.count));
      fields[`${prefix}_weight`] = Math.min(3_600_000, Math.round(row.weight));
      fields[`${prefix}_ms`] = Math.min(3_600_000, Math.round(row.ms));
      fields[`${prefix}_engines`] = row.engines.size;
    });
  return fields;
}

const rank = (readClass: InfoReadClass = 'normal') =>
  readClass === 'critical' ? 0 : readClass === 'reconciliation' ? 1 : readClass === 'normal' ? 2 : 3;
const capacity = (readClass: InfoReadClass) =>
  readClass === 'critical' || readClass === 'reconciliation' ? 1000 : 800;
const BACKGROUND_POOL_PREFIX = 'background-issuance:';
const MAX_BACKGROUND_SLOTS = 12;
const MAX_BACKGROUND_ENTRIES = 128;
// Outlives the venue's unchanged 20 s background read deadline, so expiry only
// recovers a slot whose worker vanished, never one a live read still holds.
const BACKGROUND_LEASE_MS = 30_000;
const BACKGROUND_WAIT_LEASE_MS = 2000;
const BACKGROUND_DEBT_LIMIT_MS = capacity('bulk') * MS_PER_WEIGHT - 2000;
type DispatchWaiter = { id: string; until: number; readClass?: InfoReadClass; agesAt?: number };
const queueRank = (row: DispatchWaiter, now: number) =>
  row.readClass === 'bulk' && row.agesAt !== undefined && row.agesAt <= now ? 1.5 : rank(row.readClass);
let indexedDBOpenedInRealm = false;
// c0705fca9 replaces d732927cb30's established-store blackout: local admission
// spends twice the clock debt, halving burst and refill without weakening known pauses.
const admissionCost = (weight: number, shared: boolean) =>
  weight * MS_PER_WEIGHT * (!shared && indexedDBOpenedInRealm ? 2 : 1);
type StateUpdate<T> = (state: BudgetState, shared: boolean, peer?: BudgetState) => T;
type Issuance = { until: number; cost: number; active: boolean; core: boolean };
type BudgetState = {
  issuance?: ReadonlyMap<string, Issuance>;
  spend?: Spend[];
  spendTruncatedUntil?: number;
  legacyInherited?: boolean;
  nextAt: number;
  pausedUntil: number;
  generation: number;
  failures: number;
  dispatchQueue?: DispatchWaiter[];
  refundReceipts?: ReadonlyMap<string, number>;
};
const emptyState = (): BudgetState => ({ nextAt: 0, pausedUntil: 0, generation: 0, failures: 0 });
function mergeRefundReceipts(a: BudgetState, b: BudgetState): BudgetState['refundReceipts'] {
  if (a.generation !== b.generation) return a.generation > b.generation ? a.refundReceipts : b.refundReceipts;
  if (!a.refundReceipts || !b.refundReceipts) return a.refundReceipts ?? b.refundReceipts;
  const receipts = new Map(a.refundReceipts);
  for (const [slot, sequence] of b.refundReceipts) {
    receipts.set(slot, Math.max(sequence, receipts.get(slot) ?? 0));
  }
  return receipts;
}
const mergeState = (a: BudgetState, b: BudgetState): BudgetState => ({
  ...(a.issuance || b.issuance ? { issuance: new Map([...(a.issuance ?? []), ...(b.issuance ?? [])]) } : {}),
  ...combineSpend(a, b),
  legacyInherited: a.legacyInherited || b.legacyInherited,
  nextAt: Math.max(a.nextAt, b.nextAt),
  pausedUntil: Math.max(a.pausedUntil, b.pausedUntil),
  generation: Math.max(a.generation, b.generation),
  failures: Math.max(a.failures, b.failures),
  dispatchQueue: a.dispatchQueue,
  refundReceipts: mergeRefundReceipts(a, b),
});
class StorageTimeoutError extends Error {}
let warned = false;
export function warnHyperliquidInfoBudgetUnavailable(): void {
  if (warned) return;
  warned = true;
  try {
    diagnosticConsole.warn('Hyperliquid /info budget storage is unavailable');
  } catch {
    /* Diagnostics cannot interrupt a venue read. */
  }
}

// Sentry keeps console breadcrumbs; these carry closed labels only, never keys or storage errors.
function storageBreadcrumb(transition: string, facts: Record<string, string | boolean>): void {
  try {
    diagnosticConsole.info(`Hyperliquid /info budget storage ${transition}`, facts);
  } catch {
    /* Diagnostics cannot interrupt a venue read. */
  }
}

// Absolute performance time is comparable across browser realms and does not
// jump with the system wall clock while a native request still owns its slot.
const issuanceNow = () =>
  typeof performance !== 'undefined' && Number.isFinite(performance.timeOrigin)
    ? performance.timeOrigin + performance.now()
    : Date.now();

let backgroundIssuanceWarned = false;
function warnBackgroundIssuanceUnavailable(): void {
  if (backgroundIssuanceWarned) return;
  backgroundIssuanceWarned = true;
  try {
    diagnosticConsole.warn('Hyperliquid background issuance storage is unavailable');
  } catch {
    /* Observation only. */
  }
}

function normalizedIssuance(raw: BudgetState['issuance'], observedAt?: number): Map<string, Issuance> | undefined {
  if (!(raw instanceof Map)) return undefined;
  const now = observedAt ?? issuanceNow();
  const rows = new Map<string, Issuance>();
  let inspected = 0;
  for (const [id, row] of Map.prototype.entries.call(raw) as Iterable<[string, Issuance]>) {
    if (inspected++ === MAX_BACKGROUND_ENTRIES) break;
    if (
      typeof id !== 'string' ||
      !/^[a-z0-9]+:[0-9]+$/.test(id) ||
      id.length > 64 ||
      !row ||
      !Number.isFinite(row.until) ||
      row.until <= now ||
      row.until > now + MAX_PAUSE_MS + BACKGROUND_LEASE_MS ||
      !Number.isFinite(row.cost) ||
      row.cost <= 0 ||
      row.cost > 14_400 ||
      typeof row.active !== 'boolean' ||
      typeof row.core !== 'boolean'
    )
      continue;
    rows.set(id, {
      until: Math.min(row.until, now + (row.active ? BACKGROUND_LEASE_MS : BACKGROUND_WAIT_LEASE_MS)),
      cost: row.cost,
      active: row.active,
      core: row.core,
    });
  }
  return rows;
}

function boundedState(raw: Partial<BudgetState> = {}): BudgetState {
  const now = Date.now();
  const timestamp = (value: number | undefined, maximum: number) =>
    typeof value === 'number' && Number.isFinite(value) ? Math.max(now, Math.min(value, now + maximum)) : now;
  return {
    ...(raw.issuance instanceof Map ? { issuance: normalizedIssuance(raw.issuance) } : {}),
    spend: Array.isArray(raw.spend)
      ? Array.from(Array.prototype.slice.call(raw.spend, 0, MAX_SPEND_ROWS) as Spend[]).flatMap((row) => {
          if (
            !row ||
            typeof row.id !== 'string' ||
            !/^[a-z0-9]+:[0-9]+$/.test(row.id) ||
            row.id.length > 64 ||
            !owners.has(row.owner) ||
            !classes.has(row.readClass) ||
            typeof row.engine !== 'string' ||
            !/^[a-z0-9]+:[0-9]+$/.test(row.engine) ||
            row.engine.length > 64 ||
            !Number.isFinite(row.at) ||
            !Number.isFinite(row.count) ||
            !Number.isFinite(row.weight) ||
            !Number.isFinite(row.ms) ||
            row.at <= now - BUCKET_WINDOW_MS ||
            row.at > now ||
            row.count !== 1 ||
            row.weight <= 0 ||
            row.ms <= 0
          )
            return [];
          return [
            {
              id: row.id,
              at: row.at,
              owner: row.owner,
              readClass: row.readClass,
              engine: row.engine,
              count: row.count,
              weight: row.weight,
              ms: row.ms,
            },
          ];
        })
      : undefined,
    spendTruncatedUntil: truncationExpiry(raw.spendTruncatedUntil, now),
    legacyInherited: raw.legacyInherited === true || undefined,
    dispatchQueue: Array.isArray(raw.dispatchQueue)
      ? raw.dispatchQueue
          .filter(
            (row) =>
              row && typeof row.id === 'string' && row.id.length <= 64 && Number.isFinite(row.until) && row.until > now,
          )
          .slice(0, MAX_DISPATCH_WAITERS)
          .map((row) => ({
            id: row.id,
            until: Math.min(row.until, now + DISPATCH_LEASE_MS),
            readClass:
              row.readClass === 'critical' || row.readClass === 'reconciliation' || row.readClass === 'bulk'
                ? row.readClass
                : ('normal' as const),
            ...(row.readClass === 'bulk' && Number.isFinite(row.agesAt)
              ? { agesAt: Math.min(row.agesAt!, now + CHART_AGE_MS) }
              : {}),
          }))
      : [],
    refundReceipts: raw.refundReceipts instanceof Map ? raw.refundReceipts : undefined,
    nextAt: timestamp(raw.nextAt, MAX_PAUSE_MS + BUCKET_WINDOW_MS),
    pausedUntil: timestamp(raw.pausedUntil, MAX_PAUSE_MS),
    generation: Number.isSafeInteger(raw.generation) && raw.generation! >= 0 ? raw.generation! : 0,
    failures:
      typeof raw.failures === 'number' && Number.isFinite(raw.failures) ? Math.max(0, Math.min(5, raw.failures)) : 0,
  };
}

function storageAttempt<T>(
  start: (done: (value: T) => boolean, fail: (error?: unknown) => void) => (() => void) | void,
): Promise<T> {
  return new Promise((resolve, reject) => {
    let settled = false;
    let cancel: (() => void) | void;
    const fail = (error?: unknown) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      try {
        cancel?.();
      } catch {
        /* A failed storage operation may already be closed. */
      }
      reject(error ?? new Error('Hyperliquid budget storage unavailable'));
    };
    const timer = setTimeout(
      () => fail(new StorageTimeoutError('Hyperliquid budget storage timed out')),
      STORAGE_TIMEOUT_MS,
    );
    try {
      cancel = start((value) => {
        if (settled) return false;
        settled = true;
        clearTimeout(timer);
        resolve(value);
        return true;
      }, fail);
    } catch (error) {
      fail(error);
    }
  });
}

type SpendState = Pick<BudgetState, 'spend' | 'spendTruncatedUntil'>;
function combineSpend(a: SpendState, b: SpendState): SpendState {
  const now = Date.now();
  const cutoff = now - BUCKET_WINDOW_MS;
  const counters = new Map<string, Spend>();
  for (const ledger of [a, b]) {
    for (const row of ledger.spend ?? []) {
      if (!row || row.at <= cutoff || row.at > now) continue;
      const previous = counters.get(row.id);
      if (!previous && row.count === 1) counters.set(row.id, row);
    }
  }
  const rows = [...counters.values()].sort((x, y) => x.at - y.at);
  let truncatedUntil = Math.max(truncationExpiry(a.spendTruncatedUntil, now) ?? 0, truncationExpiry(b.spendTruncatedUntil, now) ?? 0);
  const omitted = Math.max(0, rows.length - MAX_SPEND_ROWS);
  for (let i = 0; i < omitted; i++) truncatedUntil = Math.max(truncatedUntil, rows[i].at + BUCKET_WINDOW_MS);
  return { spend: rows.slice(omitted), spendTruncatedUntil: truncatedUntil };
}

function pruneSpendCache(cache: Map<string, SpendState>): void {
  const now = Date.now();
  for (const [key, value] of cache) {
    value.spendTruncatedUntil = truncationExpiry(value.spendTruncatedUntil, now);
    if (
      value.spendTruncatedUntil === undefined &&
      !value.spend?.some((row) => row.at > now - BUCKET_WINDOW_MS && row.at <= now)
    )
      cache.delete(key);
  }
  while (cache.size > MAX_SPEND_KEYS) cache.delete(cache.keys().next().value!);
}

function normalizedSpend(raw: unknown): SpendState {
  try {
    const state = boundedState(raw && typeof raw === 'object' ? raw : {});
    return { spend: state.spend, spendTruncatedUntil: state.spendTruncatedUntil };
  } catch {
    return {};
  }
}

const spendCaches = new WeakMap<IDBFactory, Map<string, SpendState>>();
// Independent database: neither diagnostic reads nor queued writes lock clock storage.
class IndexedSpendStorage {
  private database?: IDBDatabase;
  private opening = false;
  private readonly openWaiters = new Set<{ done: (db: IDBDatabase) => boolean; fail: (error?: unknown) => void }>();
  private readonly pending = new Map<string, { queued?: SpendState; done: Promise<void> }>();
  private readonly cache: Map<string, SpendState>;
  private readonly reading = new Set<string>();
  private readonly refreshedAt = new Map<string, number>();
  private prune(): void {
    const now = Date.now();
    pruneSpendCache(this.cache);
    for (const [key, at] of this.refreshedAt) if (at > now || at <= now - BUCKET_WINDOW_MS) this.refreshedAt.delete(key);
    while (this.refreshedAt.size > MAX_SPEND_KEYS) this.refreshedAt.delete(this.refreshedAt.keys().next().value!);
  }
  snapshot(key: string): SpendState {
    this.prune();
    return this.cache.get(key) ?? {};
  }
  prefetch(key: string): void {
    this.prune();
    if (this.reading.size >= MAX_SPEND_KEYS) return;
    const elapsed = Date.now() - (this.refreshedAt.get(key) ?? -Infinity);
    if (
      this.pending.has(key) ||
      this.reading.has(key) ||
      (elapsed >= 0 && elapsed < DISPATCH_POLL_MS)
    )
      return;
    this.reading.add(key);
    this.refreshedAt.set(key, Date.now());
    this.prune();
    void this.read(key)
      .catch(() => undefined)
      .finally(() => this.reading.delete(key));
  }
  constructor(private readonly factory: IDBFactory) {
    let cache = spendCaches.get(factory);
    if (!cache) spendCaches.set(factory, (cache = new Map()));
    this.cache = cache;
  }
  private open(): Promise<IDBDatabase> {
    return storageAttempt<IDBDatabase>((done, fail) => {
      if (this.database) {
        done(this.database);
        return;
      }
      const waiter = { done, fail };
      this.openWaiters.add(waiter);
      const failed = (error?: unknown) => {
        this.opening = false;
        for (const pending of this.openWaiters) pending.fail(error);
        this.openWaiters.clear();
      };
      if (!this.opening) {
        this.opening = true;
        try {
          const request = this.factory.open('safe-cex-hyperliquid-info-spend', 1);
          request.onupgradeneeded = () => {
            try {
              request.result.createObjectStore('spend');
            } catch (error) {
              failed(error);
            }
          };
          request.onerror = () => failed(request.error);
          request.onsuccess = () => {
            const database = request.result;
            this.database = database;
            database.onclose = () => {
              if (this.database === database) this.database = undefined;
            };
            this.opening = false;
            for (const pending of this.openWaiters) pending.done(request.result);
            this.openWaiters.clear();
          };
        } catch (error) {
          failed(error);
        }
      }
      return () => {
        this.openWaiters.delete(waiter);
      };
    });
  }

  private async transact(key: string, incoming?: SpendState): Promise<SpendState> {
    const database = await this.open();
    return storageAttempt<SpendState>((done, fail) => {
      const tx = database.transaction('spend', incoming ? 'readwrite' : 'readonly');
      const store = tx.objectStore('spend');
      const read = store.get(key);
      let result: SpendState = {};
      read.onsuccess = () => {
        try {
          const normalized = normalizedSpend(read.result);
          result = { spend: normalized.spend, spendTruncatedUntil: normalized.spendTruncatedUntil };
          if (incoming) {
            result = combineSpend(result, incoming);
            store.put({ ...result, touchedAt: Date.now() }, key);
            const retained: { key: IDBValidKey; at: number }[] = [];
            const scan = store.openCursor();
            scan.onsuccess = () => {
              const cursor = scan.result;
              if (cursor) {
                const at = cursor.value?.touchedAt;
                const now = Date.now();
                const live = normalizedSpend(cursor.value);
                const marker = truncationExpiry(live.spendTruncatedUntil, now);
                let newest: number | undefined;
                for (const row of live.spend ?? []) newest = Math.max(newest ?? row.at, row.at);
                const retainedAt = newest ?? (marker === undefined ? undefined : Math.min(now, marker - BUCKET_WINDOW_MS));
                if (retainedAt === undefined) cursor.delete();
                else {
                  if (at !== retainedAt || cursor.value?.spend?.length !== live.spend?.length ||
                      cursor.value?.spendTruncatedUntil !== live.spendTruncatedUntil)
                    cursor.update({ ...live, touchedAt: retainedAt });
                  retained.push({ key: cursor.key, at: retainedAt });
                }
                cursor.continue();
              } else {
                retained.sort((a, b) => b.at - a.at);
                for (const row of retained.slice(MAX_SPEND_KEYS)) store.delete(row.key);
              }
            };
          }
        } catch (error) {
          fail(error);
        }
      };
      tx.oncomplete = () => {
        this.cache.set(key, combineSpend(this.snapshot(key), result));
        this.prune();
        done(this.snapshot(key));
      };
      tx.onerror = tx.onabort = () => fail(tx.error);
      return () => tx.abort();
    });
  }
  write(key: string, incoming: SpendState): void {
    incoming = normalizedSpend(incoming);
    if (!incoming.spend?.length && !incoming.spendTruncatedUntil) return;
    this.cache.set(key, combineSpend(this.snapshot(key), incoming));
    this.prune();
    if (!this.pending.has(key) && this.pending.size >= MAX_SPEND_KEYS) return;
    const existing = this.pending.get(key);
    if (existing) {
      existing.queued = combineSpend(existing.queued ?? {}, incoming);
      return;
    }
    const entry: { queued?: SpendState; done: Promise<void> } = { queued: incoming, done: Promise.resolve() };
    this.pending.set(key, entry);
    entry.done = Promise.resolve().then(async () => {
      while (entry.queued) {
        const snapshot = entry.queued;
        entry.queued = undefined;
        try {
          await this.transact(key, snapshot);
        } catch {
          /* Continue with the one merged pending snapshot. */
        }
      }
      // Retire in the same continuation that observes an empty queue; a later
      // microtask must start a new drain rather than append to a finished one.
      if (this.pending.get(key) === entry) this.pending.delete(key);
    });
  }

  read(key: string): Promise<SpendState> {
    return storageAttempt<SpendState>((done, fail) => {
      void Promise.resolve(this.pending.get(key)?.done)
        .then(() => this.transact(key))
        .then(done, fail);
    });
  }
}

export interface InfoBudgetStorage {
  needsPeerRecovery?(key: string): boolean;
  readSpend?(key: string): Promise<SpendState>;
  spendSnapshot?(key: string): SpendState;
  /** Read peerKey atomically with key; only key is written. */
  update<T>(key: string, change: StateUpdate<T>, peerKey?: string): Promise<T>;
}

/** One origin database coordinates separate account workers without retaining account data. */
export class IndexedInfoBudgetStorage implements InfoBudgetStorage {
  private database?: Promise<IDBDatabase>;
  private retryAt = 0;
  private issuanceRetryAt = 0;
  private localRevision = 0;
  private failureRevision = 0;
  private readonly localKeys = new Set<string>();
  // The latest generation a fallback 429 minted for each key, until shared storage merges it.
  private readonly unseen429 = new Map<string, number>();
  private readonly snapshots = new Map<string, BudgetState>();
  private readonly diagnostics: IndexedSpendStorage;
  constructor(private readonly factory: IDBFactory) {
    this.diagnostics = new IndexedSpendStorage(factory);
  }
  needsPeerRecovery(key: string): boolean {
    return this.localKeys.has(key) || this.issuanceRetryAt > 0;
  }
  readSpend(key: string): Promise<SpendState> {
    return this.diagnostics.read(key);
  }
  spendSnapshot(key: string): SpendState {
    return this.diagnostics.snapshot(key);
  }
  private open(): Promise<IDBDatabase> {
    if (this.database) return this.database;
    const attempt = storageAttempt<IDBDatabase>((done, fail) => {
      const open = this.factory.open('safe-cex-hyperliquid-info-budget', 1);
      let expired = false;
      open.onupgradeneeded = () => {
        try {
          if (expired) open.transaction?.abort();
          else open.result.createObjectStore('budgets');
        } catch (error) {
          fail(error);
        }
      };
      open.onsuccess = () => {
        indexedDBOpenedInRealm = true;
        if (!done(open.result)) open.result.close();
      };
      open.onerror = () => fail(open.error);
      open.onblocked = () => fail();
      return () => {
        expired = true;
      };
    });
    this.database = attempt;
    void attempt.catch(() => {
      if (this.database === attempt) this.database = undefined;
    });
    return attempt;
  }
  update<T>(key: string, change: StateUpdate<T>, peerKey?: string): Promise<T> {
    return new Promise((resolve, reject) => {
      // Delivery may refuse early; the independent completion path still owns
      // connection retirement, cooldown and fallback reporting on failure.
      void this.updateClock(key, change, reject, peerKey).then(resolve, reject);
    });
  }
  private async updateClock<T>(
    key: string,
    change: StateUpdate<T>,
    refuse: (error: unknown) => void,
    peerKey?: string,
  ): Promise<T> {
    const issuancePool = key.startsWith(BACKGROUND_POOL_PREFIX);
    const local = () => {
      if (issuancePool) {
        // Per-realm staging keeps the slot and headroom checks; the last shared clock
        // this realm saw still bounds headroom, and fallback admission costs double.
        const clock = peerKey ? this.snapshots.get(peerKey) : undefined;
        return memoryStorage.update(
          key,
          (state, shared, peer) => change(state, shared, clock && peer ? mergeState(peer, clock) : (clock ?? peer)),
          peerKey,
        );
      }
      const snapshot = this.snapshots.get(key);
      if (snapshot) {
        memoryStorage.remember(key, snapshot);
        this.snapshots.delete(key);
      }
      this.localKeys.add(key);
      this.localRevision += 1;
      const before = memoryStorage.snapshot(key).generation;
      return memoryStorage.update(key, change, peerKey).finally(() => {
        const after = memoryStorage.snapshot(key).generation;
        if (after > before) this.unseen429.set(key, after);
      });
    };
    this.retryAt = Math.min(this.retryAt, Date.now() + STORAGE_COOLDOWN_MS);
    this.issuanceRetryAt = Math.min(this.issuanceRetryAt, Date.now() + STORAGE_COOLDOWN_MS);
    if (this.retryAt > Date.now() || (issuancePool && this.issuanceRetryAt > Date.now())) return local();
    for (let attempt = 0; ; attempt++) {
      let callbackFailed = false;
      let callbackError: unknown;
      try {
        const database = await this.open();
        if (!issuancePool) this.diagnostics.prefetch(key);
        if (this.retryAt > Date.now()) return local();
        const failureRevision = this.failureRevision;
        return await storageAttempt<T>((done, fail) => {
          const transaction = database.transaction('budgets', 'readwrite');
          const store = transaction.objectStore('budgets');
          const read = store.get(key);
          const peer = peerKey ? store.get(peerKey) : undefined;
          let applied = false;
          let value: T;
          let saved: BudgetState | undefined;
          let expired = false;
          let mergedRevision = this.localRevision;
          let recovered: { local429: number | undefined } | undefined;
          const apply = () => {
            if (expired || applied || read.readyState !== 'done' || (peer && peer.readyState !== 'done')) return;
            applied = true;
            try {
              const {
                spend: _ignoredSpend,
                spendTruncatedUntil: _ignoredTruncation,
                issuance: storedIssuance,
                ...storedClock
              } = read.result ?? emptyState();
              let state = boundedState(issuancePool ? { ...storedClock, issuance: storedIssuance } : storedClock);
              if (!issuancePool) Object.assign(state, this.diagnostics.snapshot(key));
              mergedRevision = this.localRevision;
              if (this.localKeys.has(key)) {
                // Grants reserve nothing, so recovery keeps the generation unless a fallback 429 never
                // reached the shared row: then its charged grants cannot refund against shared debt.
                const local = memoryStorage.snapshot(key);
                const local429 = this.unseen429.get(key);
                const generation = Math.max(state.generation, local.generation);
                state = mergeState(state, local);
                if (local429 !== undefined) {
                  state.generation = generation + 1;
                  state.refundReceipts = undefined;
                }
                recovered = { local429 };
              }
              const changed = { ...state };
              try {
                value = change(
                  changed,
                  true,
                  peer ? boundedState({ ...peer.result, spend: undefined, spendTruncatedUntil: undefined, issuance: undefined }) : undefined,
                );
              } catch (error) {
                callbackFailed = true;
                callbackError = error;
              }
              // Commit clock normalization even when admission refuses this read.
              saved = callbackFailed ? state : changed;
              const { spend, spendTruncatedUntil, ...clock } = saved;
              store.put(clock, key);
              // Deliver a proved deadline refusal while the clock write and its
              // timeout/abort protection continue independently.
              if (
                callbackFailed &&
                callbackError instanceof HttpPreparationError &&
                callbackError.code === 'HTTP_PREPARATION_TIMED_OUT'
              )
                refuse(callbackError);
              if (
                !issuancePool &&
                (recovered || spend !== state.spend || spendTruncatedUntil !== state.spendTruncatedUntil)
              )
                void Promise.resolve()
                  .then(() => this.diagnostics.write(key, { spend, spendTruncatedUntil }))
                  .catch(() => undefined);
            } catch (error) {
              fail(error);
            }
          };
          read.onsuccess = apply;
          if (peer) peer.onsuccess = apply;
          transaction.oncomplete = () => {
            if (issuancePool && saved) this.issuanceRetryAt = 0;
            if (saved) {
              const { spend: _spend, spendTruncatedUntil: _truncated, ...clock } = saved;
              this.snapshots.set(key, clock);
            }
            if (recovered?.local429 !== undefined && this.unseen429.get(key) === recovered.local429)
              this.unseen429.delete(key);
            // An earlier transaction cannot clear newer fallback admissions.
            if (mergedRevision === this.localRevision && failureRevision === this.failureRevision) {
              this.retryAt = 0;
              if (recovered) storageBreadcrumb('recovered', { local_429: recovered.local429 !== undefined });
              this.localKeys.delete(key);
            }
            return callbackFailed ? fail(callbackError) : done(value);
          };
          transaction.onabort = transaction.onerror = () => fail(transaction.error);
          return () => {
            expired = true;
            transaction.abort();
          };
        });
      } catch (error) {
        // Deadline/abort refusals are admission decisions, never storage failures.
        if (callbackFailed && error === callbackError) throw error;
        if (issuancePool) {
          this.issuanceRetryAt = Date.now() + STORAGE_COOLDOWN_MS;
          warnBackgroundIssuanceUnavailable();
          return local();
        }
        void this.database?.then((database) => database.close()).catch(() => undefined);
        this.database = undefined;
        if (!callbackFailed && error instanceof StorageTimeoutError && attempt === 0) continue;
        this.failureRevision += 1;
        this.retryAt = Date.now() + STORAGE_COOLDOWN_MS;
        storageBreadcrumb('fell back to local admission', {
          storage_failure: error instanceof StorageTimeoutError ? 'timeout' : 'error',
        });
        warnHyperliquidInfoBudgetUnavailable();
        if (callbackFailed) throw callbackError;
        return local();
      }
    }
  }
}

class MemoryInfoBudgetStorage implements InfoBudgetStorage {
  private readonly states = new Map<string, BudgetState>();
  private readonly spend = new Map<string, SpendState>();
  private save(key: string, state: BudgetState): void {
    const { spend, spendTruncatedUntil, ...clock } = state;
    this.states.set(key, clock);
    if (!key.startsWith(BACKGROUND_POOL_PREFIX)) {
      this.spend.set(key, { spend, spendTruncatedUntil });
      pruneSpendCache(this.spend);
    }
  }
  remember(key: string, snapshot: BudgetState): void {
    this.save(key, mergeState(this.snapshot(key), snapshot));
  }
  snapshot(key: string): BudgetState {
    pruneSpendCache(this.spend);
    return boundedState({ ...this.states.get(key), ...this.spend.get(key) });
  }
  async update<T>(key: string, change: StateUpdate<T>, peerKey?: string): Promise<T> {
    const state = this.snapshot(key);
    this.save(key, state);
    const changed = { ...state };
    const result = change(changed, false, peerKey ? this.snapshot(peerKey) : undefined);
    this.save(key, changed);
    return result;
  }
}
const memoryStorage = new MemoryInfoBudgetStorage();
let sharedStorage: InfoBudgetStorage | undefined;
const storage = () => {
  if (sharedStorage) return sharedStorage;
  try {
    return (sharedStorage = typeof indexedDB === 'undefined' ? memoryStorage : new IndexedInfoBudgetStorage(indexedDB));
  } catch {
    // A denied global accessor can become usable after the same cooldown.
    return (sharedStorage = new IndexedInfoBudgetStorage({
      open: (name: string, version?: number) => indexedDB.open(name, version),
    } as IDBFactory));
  }
};

const LOW_WEIGHT = new Set([
  'l2Book',
  'allMids',
  'clearinghouseState',
  'orderStatus',
  'spotClearinghouseState',
  'exchangeStatus',
]);
const LIST_READS = new Set([
  'recentTrades',
  'historicalOrders',
  'userFills',
  'userFillsByTime',
  'fundingHistory',
  'userFunding',
  'userNonFundingLedgerUpdates',
  'nonUserFundingUpdates',
  'twapHistory',
  'userTwapSliceFills',
  'userTwapSliceFillsByTime',
  'delegatorHistory',
  'delegatorRewards',
  'validatorStats',
]);

const MINUTE_MS = 60_000;
const DAY_MS = 1440 * MINUTE_MS;
// Hyperliquid's 1M candle is a fixed, epoch-aligned 30-day bucket, not a calendar month.
const CANDLE_STEP_MS = new Map([
  ['1m', MINUTE_MS],
  ['3m', 3 * MINUTE_MS],
  ['5m', 5 * MINUTE_MS],
  ['15m', 15 * MINUTE_MS],
  ['30m', 30 * MINUTE_MS],
  ['1h', 60 * MINUTE_MS],
  ['2h', 120 * MINUTE_MS],
  ['4h', 240 * MINUTE_MS],
  ['8h', 480 * MINUTE_MS],
  ['12h', 720 * MINUTE_MS],
  ['1d', DAY_MS],
  ['3d', 3 * DAY_MS],
  ['1w', 7 * DAY_MS],
  ['1M', 30 * DAY_MS],
]);

// A full reply was seen past 5,000 rows (5,182), so the cap is 6,000 rows: 120 weight.
const MAX_CANDLE_ROWS = 6000;
const MAX_CANDLE_WEIGHT = 20 + MAX_CANDLE_ROWS / 60;

/**
 * 20 plus one per 60 candles, from the span the body asks for: both boundary candles
 * are returned, so at most ceil(span/step)+1. A flat 104 queued a chart's 330-bar reads
 * ~15 s each (AGT-113); an unreadable body reserves the maximum.
 */
function candleSnapshotWeight(req: unknown): number {
  const { interval, startTime, endTime } = (req ?? {}) as Record<string, unknown>;
  const step = typeof interval === 'string' ? CANDLE_STEP_MS.get(interval) : undefined;
  if (!step || typeof startTime !== 'number' || typeof endTime !== 'number') return MAX_CANDLE_WEIGHT;
  const span = endTime - startTime;
  if (!Number.isFinite(span) || span < 0) return MAX_CANDLE_WEIGHT;
  return 20 + Math.ceil(Math.min(MAX_CANDLE_ROWS, Math.ceil(span / step) + 1) / 60);
}

export function hyperliquidInfoWeight(body: string | undefined): number {
  let parsed: { type?: unknown; req?: unknown };
  try {
    parsed = JSON.parse(body ?? '{}') ?? {};
  } catch {
    return 20;
  }
  const type = parsed.type;
  if (type === 'userRole') return 60;
  if (typeof type === 'string' && LOW_WEIGHT.has(type)) return 2;
  // Reserve the SDK's maximum 2,000-row history page before sending.
  if (typeof type === 'string' && LIST_READS.has(type)) return 120;
  if (type === 'candleSnapshot') return candleSnapshotWeight(parsed.req);
  return 20;
}

function waitUntil(at: number, signal: AbortSignal): Promise<void> {
  signal.throwIfAborted();
  const delay = at - Date.now();
  if (delay <= 0) return Promise.resolve();
  return new Promise((resolve, reject) => {
    const abort = () => {
      clearTimeout(timer);
      reject(signal.reason);
    };
    const timer = setTimeout(() => {
      signal.removeEventListener('abort', abort);
      resolve();
    }, delay);
    signal.addEventListener('abort', abort, { once: true });
  });
}

function isChartRead(body: string | undefined): boolean {
  try {
    return JSON.parse(body ?? '{}')?.type === 'candleSnapshot';
  } catch {
    return false;
  }
}

function readClassFor(body: string | undefined, readClass: InfoReadClass): InfoReadClass {
  if (readClass === 'critical') return 'critical';
  try {
    const type: unknown = JSON.parse(body ?? '{}').type;
    if (type === 'candleSnapshot' || (typeof type === 'string' && LIST_READS.has(type))) return 'bulk';
  } catch {
    /* Malformed bodies get no priority. */
  }
  return readClass === 'reconciliation' ? 'reconciliation' : readClass === 'bulk' ? 'bulk' : 'normal';
}
export type InfoBudgetGrant = {
  generation: number;
  weight: number;
  readClass?: InfoReadClass;
  agesAt?: number;
  waiterId?: string;
  cancelWait?: () => void;
};

/** Closed admission state at a refusal: bounded counts, durations and labels, never keys or bodies. */
export type InfoAdmissionFacts = {
  info_weight: number;
  info_read_class: InfoReadClass;
  info_admission_stage: 'prepare' | 'dispatch';
  info_queue_depth: number;
  info_queue_ahead: number;
  info_debt_ms: number;
  info_pause_ms: number;
  info_generation_changed: boolean;
  info_storage: 'shared' | 'fallback' | 'memory';
} & SpendFields;
type AdmissionObservation = Omit<InfoAdmissionFacts, 'info_weight' | 'info_read_class' | 'info_admission_stage'> & {
  spendState: BudgetState;
};

function observeAdmission(
  state: BudgetState,
  shared: boolean,
  waiterId: string | undefined,
  generation: number | undefined,
): AdmissionObservation {
  const now = Date.now();
  const queue = (state.dispatchQueue ?? []).filter((row) => row.until > now);
  const ordered = [...queue].sort((a, b) => queueRank(a, now) - queueRank(b, now));
  const position = waiterId ? ordered.findIndex((row) => row.id === waiterId) : -1;
  return {
    spendState: state,
    info_queue_depth: queue.length,
    info_queue_ahead: position < 0 ? ordered.length : position,
    info_debt_ms: Math.max(0, Math.round(state.nextAt - now)),
    info_pause_ms: Math.max(0, Math.round(state.pausedUntil - now)),
    info_generation_changed: generation !== undefined && state.generation !== generation,
    info_storage: shared ? 'shared' : indexedDBOpenedInRealm ? 'fallback' : 'memory',
  };
}

// Only an existing deadline refusal inside admission gets this diagnostic label and its facts.
const infoAdmissionFailure = (
  error: unknown,
  facts: Pick<InfoAdmissionFacts, 'info_weight' | 'info_read_class' | 'info_admission_stage'>,
  observed: AdmissionObservation | undefined,
  lookup?: () => SpendState,
): unknown => {
  if (!(error instanceof HttpPreparationError) || error.code !== 'HTTP_PREPARATION_TIMED_OUT') return error;
  const refusal = new HttpPreparationError('timedOut', 'info_admission');
  if (!observed) return refusal;
  const { spendState, ...observation } = observed;
  let summary: SpendFields = {};
  try {
    let recent: SpendState = spendState;
    if (lookup) {
      try {
        recent = combineSpend(spendState, lookup());
      } catch {
        /* Keep local evidence. */
      }
    }
    summary = spendFields({ ...spendState, ...recent });
  } catch {
    /* Malformed diagnostics cannot replace the refusal. */
  }
  const admission: InfoAdmissionFacts = Object.freeze({ ...facts, ...observation, ...summary });
  Object.defineProperty(refusal, 'admission', { value: admission });
  try {
    diagnosticConsole.info('Hyperliquid /info admission refused', admission);
  } catch {
    /* Diagnostics cannot change the refusal. */
  }
  return refusal;
};

/** Resolve one public network budget, never an account or credential identity. */
export function hyperliquidInfoBudgetKey(origin: string, endpoint?: string, tunnel = false): string {
  if (!endpoint) return origin;
  const route = new URL(endpoint);
  let egress = `${tunnel ? 'tunnel' : 'proxy'}:${route.origin}`;
  // Tokyo's HOW regions/ports and HTTP private fallback use the same private fleet;
  // its public CORS path leaves from the tunnel hosts instead (09bc5a90a regression).
  if (route.hostname === 'fsjnpy143pbz-tyo.tealstreet.io') {
    if (
      (tunnel && /^\/tunnel(?:-staging)?\/?$/.test(route.pathname)) ||
      (!tunnel && /^\/api\/exchange_proxy\/?$/.test(route.pathname))
    )
      egress = 'fleet:private:tyo';
    else if (!tunnel && /^\/api\/public_proxy\/?$/.test(route.pathname)) egress = 'fleet:public:tyo';
  }
  return `${origin}|egress=${egress}`;
}

/** Admission precedes managed HTTP claim; only a physical handoff consumes tokens. */
export class HyperliquidInfoBudget {
  private readonly inherited = new Map<string, Promise<boolean>>();
  private readonly owner: InfoBudgetOwner;
  constructor(
    private readonly backend: InfoBudgetStorage = storage(),
    owner: InfoBudgetOwner = 'public-only',
    private readonly engine: string = infoBudgetEngine(),
  ) {
    this.owner = closedInfoOwner(owner);
  }

  private update<T>(key: string, change: StateUpdate<T>): Promise<T> {
    const boundary = key.indexOf('|egress=');
    if (boundary < 0) return this.backend.update(key, change);
    return this.updateInherited(key, key.slice(0, boundary), change);
  }

  private async updateInherited<T>(
    key: string,
    legacyKey: string,
    change: (state: BudgetState, shared: boolean) => T,
  ): Promise<T> {
    for (;;) {
      let inherited = this.inherited.get(key);
      if (!inherited) {
        // Memory inheritance is provisional: only a shared legacy read followed
        // by a committed shared target write may retire migration (e0166af6c).
        inherited = this.backend
          .update(legacyKey, (state, shared) => ({
            state: { ...state, dispatchQueue: [], refundReceipts: undefined },
            shared,
          }))
          .then((legacy) =>
            this.backend.update(key, (state, shared) => {
              if (state.legacyInherited) return true;
              const durable = legacy.shared && shared;
              Object.assign(state, mergeState(state, legacy.state), {
                spend: state.spend,
                spendTruncatedUntil: state.spendTruncatedUntil,
                legacyInherited: durable || undefined,
              });
              return durable;
            }),
          );
        this.inherited.set(key, inherited);
      }
      try {
        if (!(await inherited) && this.inherited.get(key) === inherited) this.inherited.delete(key);
      } catch (error) {
        if (this.inherited.get(key) === inherited) this.inherited.delete(key);
        throw error;
      }
      const result = await this.backend.update(key, (state, shared) => {
        // Recovery can happen after the provisional migration transaction.
        // Read legacy shared state before admitting on the recovered backend.
        if (shared && !state.legacyInherited) return { retry: true } as const;
        return { retry: false, value: change(state, shared) } as const;
      });
      if (!result.retry) return result.value;
      if (this.inherited.get(key) === inherited) this.inherited.delete(key);
    }
  }

  async wait(
    origin: string,
    body: string | undefined,
    deadline: number,
    signal: AbortSignal,
    readClass: InfoReadClass = 'normal',
  ): Promise<InfoBudgetGrant> {
    // A cancellation predating this stage is not an admission diagnosis.
    const abortedBeforeAdmission = signal.aborted;
    readClass = readClassFor(body, readClass);
    const weight = hyperliquidInfoWeight(body);
    const agesAt = isChartRead(body) ? Date.now() + CHART_AGE_MS : undefined;
    let observed: AdmissionObservation | undefined;
    let waiterId: string | undefined;
    let cancelled = false;
    const cancelWait = () => {
      if (cancelled) return;
      cancelled = true;
      signal.removeEventListener('abort', cancelWait);
      if (waiterId)
        void this.update(origin, (state) => {
          state.dispatchQueue = state.dispatchQueue?.filter((row) => row.id !== waiterId);
        }).catch(() => warnHyperliquidInfoBudgetUnavailable());
    };
    try {
      for (;;) {
        signal.throwIfAborted();
        const grant = await this.update(origin, (state, shared) => {
          observed = observeAdmission(state, shared, waiterId, undefined);
          signal.throwIfAborted();
          const now = Date.now();
          const at = Math.max(
            now,
            state.nextAt + admissionCost(weight, shared) - capacity(readClass) * MS_PER_WEIGHT,
            state.pausedUntil,
          );
          if (at >= deadline) throw new HttpPreparationError('timedOut');
          if (at > now || waiterId) {
            const queue = (state.dispatchQueue ?? []).filter((row) => row.until > now);
            if (
              !waiterId &&
              queue.length >= (readClass === 'critical' ? MAX_DISPATCH_WAITERS : readClass !== 'bulk' ? 96 : 64)
            )
              return { at: Math.min(deadline, now + DISPATCH_POLL_MS), ready: false, generation: state.generation };
            if (!waiterId) {
              waiterId = `${dispatchRealm}:${++dispatchSequence}`;
              signal.addEventListener('abort', cancelWait, { once: true });
            }
            const row = {
              id: waiterId,
              until: Math.min(deadline, now + DISPATCH_LEASE_MS),
              readClass,
              ...(agesAt ? { agesAt } : {}),
            };
            state.dispatchQueue = queue.some((entry) => entry.id === waiterId)
              ? queue.map((entry) => (entry.id === waiterId ? row : entry))
              : [...queue, row];
          }
          return { at: Math.min(at, now + DISPATCH_POLL_MS), ready: at <= now, generation: state.generation };
        });
        if (!grant.ready) {
          await waitUntil(grant.at, signal);
          continue;
        }
        signal.throwIfAborted();
        const current = await this.update(origin, (state, shared) => {
          observed = observeAdmission(state, shared, waiterId, grant.generation);
          return state.generation === grant.generation;
        });
        if (Date.now() >= deadline) throw new HttpPreparationError('timedOut');
        if (current)
          return {
            generation: grant.generation,
            weight,
            readClass,
            ...(agesAt ? { agesAt } : {}),
            ...(waiterId ? { waiterId, cancelWait } : {}),
          };
      }
    } catch (error) {
      cancelWait();
      throw abortedBeforeAdmission
        ? error
        : infoAdmissionFailure(
            error,
            { info_weight: weight, info_read_class: readClass, info_admission_stage: 'prepare' },
            observed,
            this.backend.spendSnapshot ? () => this.backend.spendSnapshot!(origin) : undefined,
          );
    }
  }

  async admitDispatch<T>(
    origin: string,
    grant: InfoBudgetGrant,
    deadline: number,
    signal: AbortSignal,
    send: () => T,
    wasSent: () => boolean = () => true,
    wasHandedOff: () => boolean = wasSent,
    handedOffAt: () => number | undefined = Date.now,
  ): Promise<T> {
    // A cancellation predating this stage is not an admission diagnosis.
    const abortedBeforeAdmission = signal.aborted;
    let cost = 0;
    const readClass = grant.readClass ?? 'normal';
    const diagnosticClass = classes.has(readClass) ? readClass : 'normal';
    const waiterId = grant.waiterId ?? `${dispatchRealm}:${++dispatchSequence}`;
    const lease = () => ({
      id: waiterId,
      until: Math.min(deadline, Date.now() + DISPATCH_LEASE_MS),
      readClass: diagnosticClass,
      ...(grant.agesAt ? { agesAt: grant.agesAt } : {}),
    });
    let observed: AdmissionObservation | undefined;
    let charged = false;
    let dispatched = false;
    let handoffStarted = false;
    let provenRefusal = false;
    let spend: Spend | undefined;

    const noteSpend = (state: BudgetState) => {
      try {
        if (!spend) {
          if (!wasHandedOff()) return;
          spend = {
            id: `${dispatchRealm}:${++dispatchSequence}`,
            at: handedOffAt() ?? NaN,
            owner: this.owner,
            engine: this.engine,
            readClass: diagnosticClass,
            count: 1,
            weight: grant.weight,
            ms: cost,
          };
        }
        recordSpend(state, spend);
      } catch {
        /* Diagnostics cannot affect a physical handoff. */
      }
    };
    const active = () => {
      signal.throwIfAborted();
      if (Date.now() >= deadline) throw new HttpPreparationError('timedOut');
    };
    try {
      for (;;) {
        const reservation = await this.update(origin, (state, shared) => {
          observed = observeAdmission(state, shared, waiterId, grant.generation);
          active();
          const reservationCost = admissionCost(grant.weight, shared);
          const now = Date.now();
          const at = Math.max(
            now,
            state.nextAt + reservationCost - capacity(readClass) * MS_PER_WEIGHT,
            state.pausedUntil,
          );
          if (at >= deadline || state.generation !== grant.generation) throw new HttpPreparationError('timedOut');
          const queue = (state.dispatchQueue ?? []).filter((row) => row.until > now);
          const existing = queue.find((row) => row.id === waiterId);
          if (
            !existing &&
            queue.length >= (readClass === 'critical' ? MAX_DISPATCH_WAITERS : readClass !== 'bulk' ? 96 : 64)
          )
            return { at: Math.min(deadline, now + DISPATCH_POLL_MS) };
          // Leases order dispatch attempts across realms without charging queued work.
          state.dispatchQueue = existing
            ? queue.map((row) => (row.id === waiterId ? lease() : row))
            : [...queue, lease()];
          // FIFO within each class; critical work can pass queued bulk without spending its tokens,
          // and an aged chart read passes normal work, never Orders or critical reads.
          state.dispatchQueue.sort((a, b) => queueRank(a, now) - queueRank(b, now));
          if (state.dispatchQueue[0]?.id !== waiterId) return { at: Math.min(deadline, now + DISPATCH_POLL_MS) };
          if (at > now) return { at: Math.min(at, now + DISPATCH_POLL_MS) };
          state.nextAt = Math.max(now, state.nextAt) + reservationCost;
          cost = reservationCost;
          state.dispatchQueue = state.dispatchQueue.filter((row) => row.id !== waiterId);
          return undefined;
        });
        if (!reservation) {
          charged = true;
          break;
        }
        await waitUntil(reservation.at, signal);
      }
      for (;;) {
        let handoffCalled = false;
        const decision = await new Promise<{ at: number } | { value: T }>((resolve, reject) => {
          void this.update(origin, (state, shared) => {
            if (handoffCalled) {
              if (dispatched) noteSpend(state);
              return;
            }
            observed = observeAdmission(state, shared, undefined, grant.generation);
            active();
            if (state.pausedUntil > Date.now() || state.generation !== grant.generation)
              throw new HttpPreparationError('timedOut');
            // Storage can fail after the reservation: charge its degraded remainder
            // before the same synchronous handoff, never replaying a physical send.
            const extraCost = Math.max(0, admissionCost(grant.weight, shared) - cost);
            if (extraCost) {
              const now = Date.now();
              const at = Math.max(now, state.nextAt + extraCost - capacity(readClass) * MS_PER_WEIGHT);
              if (at >= deadline) throw new HttpPreparationError('timedOut');
              if (at > now) return { at: Math.min(at, now + DISPATCH_POLL_MS) };
              state.nextAt = Math.max(now, state.nextAt) + extraCost;
              cost += extraCost;
            }
            handoffCalled = true;
            try {
              handoffStarted = true;
              resolve({ value: send() });
            } catch (error) {
              reject(error);
            } finally {
              dispatched = wasSent();
              if (dispatched) noteSpend(state);
            }
          })
            .then((waiting) => {
              if (!handoffCalled && waiting) resolve(waiting);
            })
            .catch((error) => {
              if (!handoffCalled) reject(error);
              else warnHyperliquidInfoBudgetUnavailable();
            });
        });
        if ('value' in decision) return await decision.value;
        await waitUntil(decision.at, signal);
      }
    } catch (error) {
      const failure =
        handoffStarted || abortedBeforeAdmission
          ? error
          : infoAdmissionFailure(
              error,
              { info_weight: grant.weight, info_read_class: diagnosticClass, info_admission_stage: 'dispatch' },
              observed,
              this.backend.spendSnapshot ? () => this.backend.spendSnapshot!(origin) : undefined,
            );
      provenRefusal = failure instanceof HttpPreparationError && failure.cause === 'info_admission';
      throw failure;
    } finally {
      grant.cancelWait?.();
      if (!dispatched) {
        // Reuse a slot only after its update settles so concurrent refunds retain separate receipts.
        const slot = availableRefundSlots.pop() ?? refundSlotCount++;
        const receiptKey = `${dispatchRealm}:${slot}`;
        const sequence = ++refundSequence;
        const cleanup = this.update(origin, (state) => {
          state.dispatchQueue = state.dispatchQueue?.filter((row) => row.id !== waiterId);
          // A 429 replaced the old token generation; refunds cannot weaken that floor.
          if (
            charged &&
            state.generation === grant.generation &&
            (state.refundReceipts?.get(receiptKey) ?? 0) < sequence
          ) {
            state.nextAt = Math.max(Date.now(), state.nextAt - cost);
            state.refundReceipts = new Map(state.refundReceipts).set(receiptKey, sequence);
          }
        })
          .catch(() => warnHyperliquidInfoBudgetUnavailable())
          .finally(() => {
            availableRefundSlots.push(slot);
          });
        if (provenRefusal) void cleanup;
        else await cleanup;
      }
    }
  }

  /** Park venue intents before their managed context exists; this never charges admission. */
  async backgroundIssuance(
    origin: string,
    weight: number,
    core: boolean,
    signal: AbortSignal,
  ): Promise<{ remainingMs(): number; release(): Promise<void> }> {
    if (!Number.isInteger(weight) || weight < 1 || weight > 120) throw new HttpPreparationError('invalid');
    core = core === true;
    const id = `${dispatchRealm}:${++dispatchSequence}`;
    // Old clients only write the clock key and cannot erase these anonymous staging leases.
    const pool = `${BACKGROUND_POOL_PREFIX}${origin}`;
    const forget = (state: BudgetState) => {
      const rows = new Map(state.issuance);
      rows.delete(id);
      state.issuance = rows;
    };
    // A grant may have come from this realm's fallback pool; release both.
    const release = async () => {
      if (this.backend !== memoryStorage) await memoryStorage.update(pool, forget);
      await this.backend.update(pool, forget);
    };
    try {
      for (;;) {
        signal.throwIfAborted();
        if ((origin.includes('|egress=') && !this.inherited.has(origin)) || this.backend.needsPeerRecovery?.(origin))
          await this.update(origin, () => undefined);
        let waitMs = DISPATCH_POLL_MS;
        const expiresAt = await this.backend.update(
          pool,
          (state, shared, clock) => {
            if (!clock) return undefined;
            const debt = {
              ms: Math.max(0, clock.nextAt - Date.now()),
              pause: clock.pausedUntil,
              cost: admissionCost(weight, shared),
            };
            const now = Date.now();
            waitMs = Math.min(
              1000,
              Math.max(DISPATCH_POLL_MS, debt.pause - now, debt.ms + debt.cost - BACKGROUND_DEBT_LIMIT_MS),
            );
            const leaseNow = issuanceNow();
            const rows = normalizedIssuance(state.issuance, leaseNow) ?? new Map<string, Issuance>();
            let own = rows.get(id);
            if (!own && rows.size < MAX_BACKGROUND_ENTRIES) {
              own = { until: leaseNow + BACKGROUND_WAIT_LEASE_MS, cost: debt.cost, active: false, core };
              rows.set(id, own);
            }
            if (!own) return undefined;
            if (own.active) return own.until;
            let count = 0;
            let reserved = 0;
            let first: string | undefined;
            for (const [key, row] of rows) {
              if (row.active) {
                count++;
                reserved += row.cost;
              } else if (!first || (row.core && !rows.get(first)!.core)) first = key;
            }
            // Staging leaves ordinary admission headroom; critical sends retain the full shared budget.
            const ready =
              first === id &&
              count < MAX_BACKGROUND_SLOTS &&
              debt.pause <= now &&
              debt.ms + reserved + own.cost <= BACKGROUND_DEBT_LIMIT_MS;
            own = { ...own, active: ready, until: leaseNow + (ready ? BACKGROUND_LEASE_MS : BACKGROUND_WAIT_LEASE_MS) };
            rows.set(id, own);
            state.issuance = rows;
            return ready ? own.until : undefined;
          },
          origin,
        );
        signal.throwIfAborted();
        if (expiresAt !== undefined) return { remainingMs: () => Math.max(0, expiresAt - issuanceNow()), release };
        await waitUntil(Date.now() + waitMs, signal);
      }
    } catch (error) {
      void release().catch(() => warnBackgroundIssuanceUnavailable());
      throw error;
    }
  }

  async response(origin: string, status: number, headers: string): Promise<void> {
    if (status >= 200 && status < 300) {
      await this.update(origin, (state) => {
        if (Date.now() >= state.pausedUntil) state.failures = 0;
      });
      return;
    }
    if (status !== 429) return;
    const value = headers
      .split(/\r?\n/)
      .find((line) => /^retry-after\s*:/i.test(line))
      ?.split(':')
      .slice(1)
      .join(':')
      .trim();
    const seconds = value === undefined ? NaN : Number(value);
    const delay = seconds > 0 ? Math.min(seconds * 1000, MAX_PAUSE_MS) : value ? Date.parse(value) - Date.now() : NaN;
    await this.update(origin, (state) => {
      state.failures = Math.min((state.failures ?? 0) + 1, 5);
      const fallback = Math.min(60_000, 5000 * 2 ** (state.failures - 1));
      const pause = Number.isFinite(delay) && delay > 0 ? Math.min(delay, MAX_PAUSE_MS) : fallback;
      state.pausedUntil = Math.max(state.pausedUntil, Date.now() + pause);
      // A rate limit empties the bucket; queued reads refill only after the pause.
      state.nextAt = state.pausedUntil + BUCKET_WINDOW_MS;
      state.generation += 1;
      state.refundReceipts = undefined;
    });
  }
}
