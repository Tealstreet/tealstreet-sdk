import { diagnosticConsole } from '../../utils/diagnosticRedaction';
import { uuid } from '../../utils/uuid';
import { browserStorage } from './restartState';

/**
 * The coins an account's page engines have an unanswered order on, so the engine that replaces one
 * still holds them (TEAL-1371). Engines of one page hand them over in memory. For a page load each
 * engine keeps its own localStorage entry, written before an order leaves: coin names, when the order
 * left and until when it could still land. An engine holds a Web Lock named as its entry for as long
 * as it lives, so another one copies the entry and removes it only once that lock is free.
 */
const STORAGE_PREFIX = 'tealstreet.heldOrders\n';
/** As the engine names it: every coin of the account. */
export const WHOLE_ACCOUNT = '';
/** From the send: no hold outlives it, since a coin may be one no read ever covers. */
export const HELD_ORDER_LIMIT_MS = 10 * 60_000;

/** When an order left, and until when it could still reach the venue; both on `Date.now()`. */
type HeldTimes = { sent: number; lands: number };
type HeldOrders = Map<string, HeldTimes>;
/** One coin of a write, `open` until its answer. */
export type HeldWrite = HeldTimes & { coin: string; open: boolean };
/** What an earlier engine left, its storage entry, if it has one, and whether this page closed it. */
type Handover = { held: HeldOrders; entry?: string; closed?: boolean };

type PageEngine = {
  /** Coins with an order in flight or without an answer, comma-joined. Throws when it cannot say. */
  unanswered(): string | undefined;
  /** Hold a coin; `false` on a build that cannot, `'busy'` to be asked again at once. */
  hold(coin: string, landsInMs: number, endsInMs: number): boolean | 'busy';
  /** Something was taken over. */
  took(): void;
  /** How long a write this keeper was never told of could still land. */
  waitMs: number;
};

type AccountOptions = {
  key?: string;
  testnet?: boolean;
  accountId?: string;
  vault?: string;
  subaccount?: string;
  paradexAddress?: string;
  auth?: { userAddress?: string };
};

/**
 * `page` groups an account's engines in this page: the host's account id, else the venue. `storage`
 * names its entries: that id, else the account's public wallet address; undefined, storing nothing,
 * without either.
 */
export const heldOrdersScopes = (venue: string, options: AccountOptions): { page: string; storage?: string } => {
  const { accountId, vault, paradexAddress, auth, key, subaccount } = options;
  const id = accountId?.trim();
  if (id) return { page: `${venue}:id:${id}`, storage: `${venue}:id:${id}` };
  const address = [vault, paradexAddress, auth?.userAddress, /^0x[0-9a-f]{40}$/i.test(key ?? '') ? key : undefined]
    .find((value) => value?.trim())
    ?.trim()
    .toLowerCase();
  const network = options.testnet === true ? 'testnet' : 'live';
  return { page: venue, ...(address ? { storage: [venue, network, address, subaccount ?? ''].join(':') } : {}) };
};

const locks = (): LockManager | undefined => (globalThis as { navigator?: { locks?: LockManager } }).navigator?.locks;

const merge = (into: HeldOrders, coin: string, { sent, lands }: HeldTimes) => {
  const known = into.get(coin);
  into.set(coin, { sent: Math.max(sent, known?.sent ?? sent), lands: Math.max(lands, known?.lands ?? lands) });
};

const readEntry = (value: string | null): HeldOrders | undefined => {
  try {
    const rows: unknown = JSON.parse(value ?? '');
    if (!Array.isArray(rows) || !rows.length) return undefined;
    const held: HeldOrders = new Map();
    for (const [coin, sent, lands] of rows) {
      if (typeof coin !== 'string' || !Number.isFinite(sent) || !Number.isFinite(lands)) return undefined;
      merge(held, coin, { sent, lands });
    }
    return held;
  } catch {
    return undefined;
  }
};

/** This page's engines by account, and what closed ones left while no other was there. */
const pageEngines = new Map<string, Set<HeldOrdersKeeper>>();
const leftBehind = new Map<string, Handover[]>();

export class HeldOrdersKeeper {
  private readonly entry?: string;
  private writes: HeldWrite[] = [];
  /** What the entry names now; also the answer of an engine that can no longer say. */
  private held: HeldOrders = new Map();
  /** Taken over while the engine was busy. */
  private waiting: Handover[] = [];
  private releaseLock?: () => void;
  private closed = false;
  private saveError?: string;
  private saved?: string;

  constructor(
    private readonly name: string,
    private readonly scopes: { page: string; storage?: string },
    private readonly engine: PageEngine,
  ) {
    if (scopes.storage !== undefined && browserStorage('localStorage'))
      this.entry = `${STORAGE_PREFIX}${scopes.storage}\n${uuid()}`;
  }

  /** Join the account's engines and take over what earlier ones left. */
  start() {
    const engines = pageEngines.get(this.scopes.page) ?? new Set();
    pageEngines.set(this.scopes.page, engines.add(this));
    this.lockEntry();
    const left = leftBehind.get(this.scopes.page) ?? [];
    leftBehind.delete(this.scopes.page);
    this.take([...left, ...this.readEntries()]);
  }

  get holding(): boolean {
    return this.held.size > 0;
  }

  /** A write is about to leave: store its coins first. `settled` takes the result. */
  sending(coins: string[], waitMs: number): HeldWrite[] {
    if (!coins.length) return [];
    this.retry();
    const sent = Date.now();
    const writes = [...new Set(coins)].map((coin) => ({ coin, sent, lands: sent + waitMs, open: true }));
    this.writes.push(...writes);
    this.save();
    return writes;
  }

  /** An unanswered write is over for this engine, so it can land no later than now. */
  settled(writes: HeldWrite[], answered: boolean) {
    if (answered) this.writes = this.writes.filter((write) => !writes.includes(write));
    for (const write of writes) {
      write.open = false;
      write.lands = Math.min(write.lands, Date.now());
    }
    this.save();
  }

  /** Store what is unanswered now; false when it could not. */
  save(): boolean {
    if (this.closed) return false;
    const held = this.current();
    try {
      const text = held.size
        ? JSON.stringify([...held].map(([coin, { sent, lands }]) => [coin, sent, lands]))
        : undefined;
      if (this.entry !== undefined && text !== this.saved) {
        const store = browserStorage('localStorage');
        if (text === undefined) store?.removeItem(this.entry);
        else store?.setItem(this.entry, text);
        this.saved = text;
      }
      this.saveError = undefined;
      return true;
    } catch (error) {
      // Storage never stops an order.
      const reason = String(error);
      if (reason !== this.saveError)
        diagnosticConsole.warn(`${this.name} unanswered orders not saved for a reload`, error);
      this.saveError = reason;
      return false;
    } finally {
      this.held = held;
    }
  }

  /** The engine is going: the account's other engines, or its next one, take over what is unanswered. */
  close() {
    if (this.closed) return;
    this.save();
    this.closed = true;
    const others = pageEngines.get(this.scopes.page);
    others?.delete(this);
    if (!others?.size) pageEngines.delete(this.scopes.page);
    if (this.held.size) {
      const left = [{ held: this.held, entry: this.entry, closed: true }];
      if (others?.size) for (const other of [...others]) other.take(left);
      else this.leave(left);
    }
    this.releaseLock?.();
  }

  /** For the account's next engine in this page. */
  private leave(left: Handover[]) {
    leftBehind.set(this.scopes.page, [...(leftBehind.get(this.scopes.page) ?? []), ...left]);
  }

  private current(): HeldOrders {
    const known: HeldOrders = new Map();
    let names: string[];
    try {
      names = this.engine.unanswered()?.split(',') ?? [];
    } catch {
      names = [...this.held.keys()];
    }
    // The account speaks for every coin, so none of them can be told to be over.
    const account = names.includes(WHOLE_ACCOUNT);
    this.writes = this.writes.filter(({ open, coin }) => open || account || names.includes(coin));
    for (const write of this.writes) merge(known, write.coin, write);
    for (const { held } of this.waiting) for (const [coin, times] of held) merge(known, coin, times);
    const now = Date.now();
    for (const coin of names)
      if (!known.has(coin)) known.set(coin, this.held.get(coin) ?? { sent: now, lands: now + this.engine.waitMs });
    return known;
  }

  private take(left: Handover[]) {
    const now = Date.now();
    const held: HeldOrders = new Map();
    for (const { held: coins } of left) {
      for (const [coin, { sent, lands }] of coins) {
        // A clock set back since then must not make it last longer.
        const since = Math.min(sent, now);
        if (now - since < HELD_ORDER_LIMIT_MS)
          merge(held, coin, { sent: since, lands: Math.min(lands, since + HELD_ORDER_LIMIT_MS) });
      }
    }
    if (!held.size) return;
    for (const [coin, { sent, lands }] of [...held].sort(([, a], [, b]) => a.lands - b.lands)) {
      const taken = this.engine.hold(coin, Math.max(0, lands - now), sent + HELD_ORDER_LIMIT_MS - now);
      if (taken === 'busy') {
        this.waiting.push(...left);
        this.save();
        queueMicrotask(this.retry);
        return;
      }
      if (!taken) {
        this.leave(left);
        return;
      }
    }
    for (const [coin, times] of held) this.writes.push({ coin, ...times, open: false });
    if (this.save()) {
      for (const { entry, closed } of left) {
        if (entry !== undefined && closed) this.remove(entry);
        else if (entry !== undefined) this.removeWhenOwnerGone(entry);
      }
    }
    this.engine.took();
  }

  private retry = () => {
    if (this.closed || !this.waiting.length) return;
    this.take(this.waiting.splice(0));
  };

  /** Held until this engine closes; the browser lets go of it when the page does. */
  private lockEntry() {
    if (this.entry === undefined) return;
    void locks()
      ?.request(this.entry, () => {
        if (this.closed) return undefined;
        // An engine that came before the lock may have removed the entry.
        this.saved = undefined;
        if (this.held.size) this.save();
        return new Promise<void>((release) => (this.releaseLock = release));
      })
      .catch((error: unknown) => diagnosticConsole.warn(`${this.name} held orders lock refused`, error));
  }

  /** The account's other entries. One that is unreadable or too old holds nothing and goes. */
  private readEntries(): Handover[] {
    if (this.entry === undefined) return [];
    const left: Handover[] = [];
    try {
      const store = browserStorage('localStorage')!;
      const own = `${STORAGE_PREFIX}${this.scopes.storage}\n`;
      const keys = Array.from({ length: store.length }, (_, index) => store.key(index));
      for (const entry of keys) {
        if (!entry?.startsWith(STORAGE_PREFIX) || entry === this.entry) continue;
        const held = readEntry(store.getItem(entry));
        const live = held && [...held.values()].some(({ sent }) => Date.now() - sent < HELD_ORDER_LIMIT_MS);
        if (!live) {
          diagnosticConsole.warn(`${this.name} ignored a held orders entry: ${held ? 'too old' : 'unreadable'}`);
          this.removeWhenOwnerGone(entry, true);
        } else if (entry.startsWith(own)) left.push({ held, entry });
      }
    } catch (error) {
      diagnosticConsole.warn(`${this.name} could not read held orders`, error);
    }
    return left;
  }

  private remove(entry: string) {
    try {
      browserStorage('localStorage')?.removeItem(entry);
    } catch {
      /* It grows too old. */
    }
  }

  /** Without Web Locks nothing proves an owner gone, so only a `useless` entry goes; the rest grow too old. */
  private removeWhenOwnerGone(entry: string, useless = false) {
    const manager = locks();
    if (!manager) {
      if (useless) this.remove(entry);
      return;
    }
    void manager
      .request(entry, { ifAvailable: true }, (lock) => {
        if (lock) this.remove(entry);
      })
      .catch(() => {});
  }
}
