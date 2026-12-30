import { sha256 } from '@noble/hashes/sha2.js';
import { bytesToHex, utf8ToBytes } from '@noble/hashes/utils.js';
import { computeAddress } from 'ethers/transaction';

import { diagnosticConsole } from '../../utils/diagnosticRedaction';
import { uuid } from '../../utils/uuid';
import { browserStorage } from './restartState';

/**
 * The coins an account's page engines have an unanswered order on, so the engine that replaces one
 * still holds them (TEAL-1371). Engines of one page hand them over in memory. For a page load each
 * engine keeps its own localStorage entry, written before an order leaves: coin names, when the order
 * left, until when it could still land, and the stops that are not that order (TEAL-1409). A release
 * without that last part reads an entry with it, and the other way round. An engine holds a Web Lock
 * named as its entry for as long as it lives, so another one copies the entry and removes it only once
 * that lock is free.
 */
const STORAGE_PREFIX = 'tealstreet.heldOrders\n';
/** As the engine names it: every coin of the account. */
export const WHOLE_ACCOUNT = '';
/** From the send: no hold outlives it, since a coin may be one no read ever covers. */
export const HELD_ORDER_LIMIT_MS = 10 * 60_000;

/**
 * When an order left, and until when it could still reach the venue; both on `Date.now()`. `apart`: the
 * coin's stops known to be other orders, which may still move; without it none may.
 */
type HeldTimes = { sent: number; lands: number; apart?: string[] };
type HeldOrders = Map<string, HeldTimes>;
/** One coin of a write, `open` until its answer. */
export type HeldWrite = HeldTimes & { coin: string; open: boolean };
/** What an earlier engine left, its storage entry, if it has one, and its account if this page closed it. */
type Handover = {
  held: HeldOrders;
  entry?: string;
  from?: HeldOrdersAccount;
  /** Accounts that took it over and whose orders were read since: it is over for them. */
  freedFor?: HeldOrdersAccount[];
};

type PageEngine = {
  /** Coins with an order in flight or without an answer, comma-joined. Throws when it cannot say. */
  unanswered(): string | undefined;
  /** The stops on one of those coins that are none of those orders. */
  stopsApart(coin: string): string[] | undefined;
  /** Hold a coin; `false` on a build that cannot, `'busy'` to be asked again at once. */
  hold(coin: string, landsInMs: number, endsInMs: number, apart?: string[]): boolean | 'busy';
  /** Something was taken over. */
  took(): void;
  /** How long a write this keeper was never told of could still land. */
  waitMs: number;
};

type AccountOptions = {
  key?: string;
  secret?: string;
  testnet?: boolean;
  accountId?: string;
  vault?: string;
  applicationId?: string;
  subaccount?: string;
  paradexAddress?: string;
  auth?: { userAddress?: string };
};

/** Whose orders they are, as far as the host says. */
export type HeldOrdersAccount = {
  venue: string;
  testnet: boolean;
  /** The saved account's id. */
  id?: string;
  /** Its public wallet or number. */
  wallet?: string;
  /**
   * What `wallet` is when the account may also be saved under another name: a Lighter `address`, whose
   * account also has a number, or the Hyperliquid `apiWallet` itself, which says nothing about its owner.
   */
  unsure?: 'address' | 'apiWallet';
  /** `pageMark` of the API key or API wallet, where nothing public names the account for sure. Never stored. */
  signer?: string;
  /** On Hyperliquid, whether orders act for a vault or sub-account, which is never the API wallet's owner. */
  forVault?: boolean;
};

type Named = Pick<HeldOrdersAccount, 'wallet' | 'unsure' | 'signer' | 'forVault'>;

const plain = (value?: string): string => value?.trim().toLowerCase() ?? '';

const PAGE_SALT = uuid();
/** Equal for equal keys in this page only, so what a removed account leaves in memory holds no key. */
const pageMark = (key: string): string | undefined =>
  key ? bytesToHex(sha256(utf8ToBytes(`${PAGE_SALT}\0${key}`))) : undefined;

/** The wallet that signs. `key` may instead be the account's own, so it only stands in for a secret that is no key. */
const signingWallet = ({ key, secret }: AccountOptions): string => {
  const hex = plain(secret).replace(/^0x/, '');
  try {
    if (/^[0-9a-f]{64}$/.test(hex)) return plain(computeAddress(`0x${hex}`));
  } catch {
    /* Not a usable key. */
  }
  return plain(key);
};

/** An order without a vault acts for the owner of the API wallet, whatever `applicationId` says. */
const hyperliquidNames = (options: AccountOptions): Named => {
  const vault = plain(options.vault);
  if (vault) return { wallet: vault, forVault: true };
  const [wallet, signer] = [plain(options.applicationId), signingWallet(options)];
  return { wallet, signer: pageMark(signer), unsure: wallet === signer ? 'apiWallet' : undefined, forVault: false };
};

/** The largest account number the engine takes; it looks a larger one up by wallet. */
const LIGHTER_LARGEST_NUMBER = BigInt('9223372036854775807');

/** The number decides, as in the engine. A wallet address may stand for an account also saved by number. */
const lighterNames = ({ key, applicationId }: AccountOptions): Named => {
  const number = plain(applicationId);
  if (/^\d+$/.test(number) && BigInt(number) <= LIGHTER_LARGEST_NUMBER) return { wallet: `${BigInt(number)}` };
  return { wallet: `${number} ${plain(key)}`.match(/0x[0-9a-f]{40}(?![0-9a-f])/)?.[0], unsure: 'address' };
};

/** One API key trades one account, or the sub-account named beside it. Only asked for where there is no wallet. */
const otherNames = ({ key, vault, paradexAddress, auth, subaccount }: AccountOptions): Named => {
  const wallet = plain(vault) || plain(paradexAddress) || plain(auth?.userAddress);
  if (wallet) return { wallet };
  return { signer: key?.trim() && pageMark(`${key.trim()}\0${subaccount ?? ''}`) };
};

/**
 * Never named by the API key: where it is an address (Hyperliquid, AsterDEX) it is the signer's, not the
 * account's. On Lighter an address there is the account's own wallet.
 */
export const heldOrdersAccount = (venue: string, options: AccountOptions): HeldOrdersAccount => {
  const { accountId, subaccount } = options;
  const id = accountId?.trim();
  let named = otherNames(options);
  if (/^hyperliquid(spot)?$/.test(venue)) named = hyperliquidNames(options);
  if (/^lighter(-robinhood)?$/.test(venue)) named = lighterNames(options);
  return {
    venue,
    testnet: options.testnet === true,
    ...(id ? { id } : {}),
    ...(named.wallet ? { wallet: `${named.wallet}:${subaccount ?? ''}` } : {}),
    ...(named.unsure ? { unsure: named.unsure } : {}),
    ...(named.signer ? { signer: named.signer } : {}),
    ...(named.forVault === undefined ? {} : { forVault: named.forVault }),
  };
};

/** What the account's entries may be named by, its own first; without any it stores nothing. */
export const entryNames = ({ venue, testnet, id, wallet }: HeldOrdersAccount): string[] => [
  ...(id ? [`${venue}:id:${id}`] : []),
  ...(wallet ? [`${venue}:${testnet ? 'testnet' : 'live'}:${wallet}`] : []),
];

/**
 * Undefined when they may be the same: nothing tells them apart, as when an account gets its first id,
 * or their ids differ but the wallet or API key does not, or a wallet is unsure, as when it is removed and
 * added again.
 */
export const sameAccount = (a: HeldOrdersAccount, b: HeldOrdersAccount): boolean | undefined => {
  if (a.venue !== b.venue) return false;
  if (a.id && a.id === b.id) return true;
  if (a.testnet !== b.testnet) return false;
  const differentIds = Boolean(a.id && b.id);
  if (a.wallet && a.wallet === b.wallet) return differentIds ? undefined : true;
  if (a.signer && a.signer === b.signer) return undefined;
  if (a.forVault !== b.forVault) return false;
  if (!a.wallet || !b.wallet) return differentIds ? false : undefined;
  // Two different Lighter addresses are two accounts to anyone who gives accounts ids.
  if (a.unsure === 'address' && b.unsure === 'address') return differentIds ? false : undefined;
  return a.unsure || b.unsure ? undefined : false;
};

/**
 * They share an id, wallet or key, so what a read says of one it says of the other. An API wallet saved
 * as the account is no such wallet: a read of it does not show its owner's orders.
 */
const surelySame = (a: HeldOrdersAccount, b: HeldOrdersAccount): boolean => {
  if (sameAccount(a, b) === false) return false;
  const named = a.unsure !== 'apiWallet' && b.unsure !== 'apiWallet';
  return Boolean(
    (a.id && a.id === b.id) || (named && a.wallet && a.wallet === b.wallet) || (a.signer && a.signer === b.signer),
  );
};

const locks = (): LockManager | undefined => (globalThis as { navigator?: { locks?: LockManager } }).navigator?.locks;

const merge = (into: HeldOrders, coin: string, { sent, lands, apart }: HeldTimes) => {
  const known = into.get(coin);
  into.set(coin, {
    sent: Math.max(sent, known?.sent ?? sent),
    lands: Math.max(lands, known?.lands ?? lands),
    apart: known ? known.apart?.filter((id) => apart?.includes(id)) : apart,
  });
};

const stopIds = (value: unknown): string[] | undefined =>
  Array.isArray(value) && value.every((id) => typeof id === 'string') ? value : undefined;

const readEntry = (value: string | null): HeldOrders | undefined => {
  try {
    const rows: unknown = JSON.parse(value ?? '');
    if (!Array.isArray(rows) || !rows.length) return undefined;
    const held: HeldOrders = new Map();
    for (const [coin, sent, lands, apart] of rows) {
      if (typeof coin !== 'string' || !Number.isFinite(sent) || !Number.isFinite(lands)) return undefined;
      merge(held, coin, { sent, lands, apart: stopIds(apart) });
    }
    return held;
  } catch {
    return undefined;
  }
};

const isRecent = ({ sent }: HeldTimes) => Date.now() - sent < HELD_ORDER_LIMIT_MS;

/** This page's engines, and what closed ones left for their account's next one. */
const pageEngines = new Set<HeldOrdersKeeper>();
const leftBehind = new Set<Handover>();

export class HeldOrdersKeeper {
  private readonly entry?: string;
  private writes: HeldWrite[] = [];
  /** What the entry names now; also the answer of an engine that can no longer say. */
  private held: HeldOrders = new Map();
  /** Taken over while the engine was busy. */
  private waiting: Handover[] = [];
  /** Taken over from this page's closed engines, and not yet freed by a read. */
  private takenOver: Handover[] = [];
  private releaseLock?: () => void;
  private closed = false;
  private saveError?: string;
  private saved?: string;

  constructor(
    private readonly name: string,
    private readonly account: HeldOrdersAccount,
    private readonly engine: PageEngine,
  ) {
    // Its own name comes first; its wallet, if that is another one, ends the entry's name.
    const [ownName, ...others] = entryNames(account);
    if (ownName && browserStorage('localStorage'))
      this.entry = `${STORAGE_PREFIX}${[ownName, uuid(), ...others].join('\n')}`;
  }

  /** Join the account's engines and take over what earlier ones left. */
  start() {
    pageEngines.add(this);
    this.lockEntry();
    const left: Handover[] = [];
    for (const handover of [...leftBehind]) {
      const same = sameAccount(handover.from!, this.account);
      const recent = [...handover.held.values()].some(isRecent);
      const freed = handover.freedFor?.some((account) => surelySame(account, this.account));
      if (recent && same !== false && !freed) left.push(handover);
      // One that may be another account's stays for that account's next engine.
      if (same || !recent) leftBehind.delete(handover);
    }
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
        ? JSON.stringify(
            [...held].map(([coin, { sent, lands, apart }]) => [coin, sent, lands, ...(apart?.length ? [apart] : [])]),
          )
        : undefined;
      if (this.entry !== undefined && text !== this.saved) {
        const store = browserStorage('localStorage');
        if (text === undefined) store?.removeItem(this.entry);
        else store?.setItem(this.entry, text);
        this.saved = text;
        this.saveError = undefined;
      }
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
      this.noteFreed();
    }
  }

  /** What this engine no longer holds must not come back with its next one. */
  private noteFreed() {
    if (this.held.has(WHOLE_ACCOUNT)) return;
    this.takenOver = this.takenOver.filter((handover) => {
      if ([...handover.held.keys()].some((coin) => this.held.has(coin))) return true;
      (handover.freedFor ??= []).push(this.account);
      if (surelySame(handover.from!, this.account)) {
        leftBehind.delete(handover);
        if (handover.entry !== undefined) this.remove(handover.entry);
      }
      return false;
    });
  }

  /**
   * The engine is going: the account's next engine takes over what is unanswered, and so do the open
   * ones that are not known to be another account's.
   */
  close() {
    if (this.closed) return;
    this.save();
    this.closed = true;
    pageEngines.delete(this);
    if (this.held.size) {
      const left = { held: this.held, entry: this.entry, from: this.account };
      leftBehind.add(left);
      for (const other of [...pageEngines]) if (sameAccount(this.account, other.account) !== false) other.take([left]);
    }
    this.releaseLock?.();
  }

  private current(): HeldOrders {
    const known: HeldOrders = new Map();
    let names: string[];
    // An engine that can no longer say knows of no stop apart: its last answer may be older than a move.
    const apart = new Map<string, string[] | undefined>();
    try {
      names = this.engine.unanswered()?.split(',') ?? [];
      try {
        for (const coin of names) apart.set(coin, this.engine.stopsApart(coin));
      } catch {
        apart.clear();
      }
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
    for (const [coin, times] of known) {
      // The engine does not know yet what is only on its way to it or to the venue.
      const unheard =
        this.writes.some((write) => write.open && (write.coin === coin || write.coin === WHOLE_ACCOUNT)) ||
        this.waiting.some(({ held }) => held.has(coin) || held.has(WHOLE_ACCOUNT));
      known.set(coin, { ...times, apart: unheard ? undefined : apart.get(coin) });
    }
    return known;
  }

  private take(left: Handover[]) {
    const now = Date.now();
    const held: HeldOrders = new Map();
    for (const { held: coins } of left) {
      for (const [coin, { sent, lands, apart }] of coins) {
        // A clock set back since then must not make it last longer.
        const since = Math.min(sent, now);
        if (now - since < HELD_ORDER_LIMIT_MS)
          merge(held, coin, { sent: since, lands: Math.min(lands, since + HELD_ORDER_LIMIT_MS), apart });
      }
    }
    if (!held.size) return;
    for (const [coin, { sent, lands, apart }] of [...held].sort(([, a], [, b]) => a.lands - b.lands)) {
      const taken = this.engine.hold(coin, Math.max(0, lands - now), sent + HELD_ORDER_LIMIT_MS - now, apart);
      if (taken === 'busy') {
        this.waiting.push(...left);
        this.save();
        queueMicrotask(this.retry);
        return;
      }
      if (!taken) {
        // An entry read from storage is still there.
        for (const handover of left) if (handover.from) leftBehind.add(handover);
        return;
      }
    }
    for (const [coin, times] of held) this.writes.push({ coin, ...times, open: false });
    this.takenOver.push(...left.filter(({ from }) => from));
    if (this.save()) {
      for (const { entry, from } of left) {
        if (entry === undefined) continue;
        if (!from) this.removeWhenOwnerGone(entry);
        else if (sameAccount(from, this.account)) this.remove(entry);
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
      const own = entryNames(this.account);
      const isOwn = (entry: string) =>
        own.some((name) => entry.startsWith(`${STORAGE_PREFIX}${name}\n`) || entry.endsWith(`\n${name}`));
      const keys = Array.from({ length: store.length }, (_, index) => store.key(index));
      for (const entry of keys) {
        if (!entry?.startsWith(STORAGE_PREFIX) || entry === this.entry) continue;
        const held = readEntry(store.getItem(entry));
        const live = held && [...held.values()].some(isRecent);
        if (!live) {
          diagnosticConsole.warn(`${this.name} ignored a held orders entry: ${held ? 'too old' : 'unreadable'}`);
          this.removeWhenOwnerGone(entry, true);
        } else if (isOwn(entry)) left.push({ held, entry });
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
