import type { ExchangeName, ExchangeOptions } from '../types';
import type { VenueAccount } from './venueAccounts';

import { claimVenueOf, isClaimableVenue, lighterVenueAccountId, resolveVenueAccount } from './venueAccounts';

/**
 * Tell Tealstreet which venue-side account each of the user's accounts is, so
 * the venue's revenue on its fills can be attributed to them (TEAL-573).
 *
 * **One implementation for every client.** Web, mobile (through its sync) and
 * the CLI all claim through `createVenueAccountClaimer`; each supplies only how
 * to send the request with its own session and where its one telemetry line
 * goes. A client that never claimed is invisible server-side: its traders'
 * fills simply paid no affiliate, which is how mobile and the CLI went unnoticed.
 *
 * **The claim always comes from the user's own authenticated session.** The
 * server reads the user from that session and never from the request; the
 * `expectedUser` the host sends with it is only a precondition, so a claim
 * collected under one login is refused if the session has since changed.
 *
 * **Deduped per user and account for the claimer's lifetime, failures
 * forgotten.** The claim is idempotent and cheap, so every pass may ask again;
 * the dedupe only keeps it off the wire. A failure is forgotten so the next
 * pass retries, except a malformed claim, which repeating cannot fix.
 */

/** What a claim needs from the account's running engine. */
export type VenueClaimEngine = {
  readonly options: Pick<ExchangeOptions, 'testnet'> & Partial<ExchangeOptions>;
  /** The engine's identity read: a Lighter account configured by L1 address names its index only here. */
  readonly getAccount?: () => Promise<{ userId?: string } | undefined>;
};

export type VenueClaimTarget = {
  readonly exchange: ExchangeName;
  /** The user's label for the account; stored beside the claim, never keyed on. */
  readonly name: string;
  /**
   * The engine this account runs on now, or undefined when it has none (not
   * started, retired, or no longer this user's). Read again after every await,
   * so an account that changed engine mid-claim is skipped rather than claimed
   * from a stale one.
   */
  readonly engine: () => VenueClaimEngine | undefined;
};

export type VenueClaimBody = {
  readonly venue: VenueAccount['venue'];
  readonly venueAccountId: string;
  readonly exchange: string;
  readonly account: string;
};

/** The host's answer: the HTTP status and, for a 5xx, the server's error code. */
export type VenueClaimResponse = { readonly status: number; readonly code?: string };

/**
 * One telemetry line per account per failure streak. Never carries the venue
 * account id: a wallet address or account index is customer data.
 */
export type VenueClaimReport =
  | { readonly kind: 'unresolved'; readonly exchange: ExchangeName; readonly account: string }
  | {
      readonly kind: 'failed';
      readonly exchange: ExchangeName;
      readonly account: string;
      readonly status: number | 'network';
      readonly code?: string;
    };

export type VenueClaimerOptions = {
  /** Send the claim with the user's own session; resolve with the status, reject on a network failure. */
  readonly post: (body: VenueClaimBody, expectedUser: string) => Promise<VenueClaimResponse>;
  readonly report: (report: VenueClaimReport) => void;
};

export type VenueClaimContext = {
  readonly userSub: string;
  /** False once the session or caller that started this pass is gone; the pass stops sending. */
  readonly isCurrent: () => boolean;
};

export const VENUE_ACCOUNT_CLAIM_PATH = '/api/historical-ingest/venue-account';

/** Statuses that mean "try again later": the session changed or expired, or the server failed. */
const isRetryable = (status: number) => status === 401 || status === 409 || status >= 500;

export const createVenueAccountClaimer = ({ post, report }: VenueClaimerOptions) => {
  const claimed = new Set<string>();
  const reported = new Set<string>();
  const inFlight = new Map<string, Promise<void>>();
  let identityLookups = new WeakMap<VenueClaimEngine, Promise<VenueAccount | undefined>>();

  /** Asked once per engine; a failed lookup is forgotten so the next pass retries. */
  const resolveByIdentity = (exchange: ExchangeName, engine: VenueClaimEngine): Promise<VenueAccount | undefined> => {
    if (claimVenueOf(exchange) !== 'lighter' || engine.options.testnet || !engine.getAccount) {
      return Promise.resolve(undefined);
    }
    const known = identityLookups.get(engine);
    if (known) return known;
    const lookup = Promise.resolve()
      .then(() => engine.getAccount?.())
      .then((identity): VenueAccount | undefined => {
        const venueAccountId = lighterVenueAccountId(exchange, engine.options, identity?.userId);
        return venueAccountId ? { venue: 'lighter', venueAccountId } : undefined;
      })
      .catch(() => undefined)
      .then((resolved) => {
        if (!resolved) identityLookups.delete(engine);
        return resolved;
      });
    identityLookups.set(engine, lookup);
    return lookup;
  };

  const send = async (key: string, body: VenueClaimBody, target: VenueClaimTarget, userSub: string) => {
    claimed.add(key);
    let status: number | 'network';
    let code: string | undefined;
    try {
      ({ status, code } = await post(body, userSub));
    } catch {
      status = 'network';
    }
    if (status !== 'network' && status < 300) {
      reported.delete(key);
      return;
    }
    if (status === 'network' || isRetryable(status)) claimed.delete(key);
    if (reported.has(key)) return;
    reported.add(key);
    report({ kind: 'failed', exchange: target.exchange, account: target.name, status, ...(code ? { code } : {}) });
  };

  const claim = async (targets: readonly VenueClaimTarget[], context: VenueClaimContext): Promise<void> => {
    for (const target of targets) {
      if (!context.isCurrent()) return;
      const engine = target.engine();
      if (!engine) continue;

      let resolved = resolveVenueAccount(target.exchange, engine.options as ExchangeOptions);
      if (!resolved) {
        resolved = await resolveByIdentity(target.exchange, engine);
        // The lookup awaited the network; the account must still be this engine's.
        if (!context.isCurrent()) return;
        if (target.engine() !== engine) continue;
      }
      if (!resolved) {
        const venue = claimVenueOf(target.exchange);
        const unresolvedKey = `${context.userSub}:unresolved:${target.exchange}:${target.name}`;
        // Testnet accounts never appear in a revenue feed, so there is nothing to miss.
        if (venue && isClaimableVenue(venue) && !engine.options.testnet && !reported.has(unresolvedKey)) {
          reported.add(unresolvedKey);
          report({ kind: 'unresolved', exchange: target.exchange, account: target.name });
        }
        continue;
      }

      const key = `${context.userSub}:${resolved.venue}:${resolved.venueAccountId}`;
      // A replacement pass still needs the result before anything that depends on the claim.
      const pending = inFlight.get(key);
      if (pending) {
        await pending;
        continue;
      }
      if (claimed.has(key)) continue;
      const request = send(
        key,
        {
          venue: resolved.venue,
          venueAccountId: resolved.venueAccountId,
          exchange: target.exchange,
          account: target.name,
        },
        target,
        context.userSub,
      );
      inFlight.set(key, request);
      try {
        await request;
      } finally {
        if (inFlight.get(key) === request) inFlight.delete(key);
      }
    }
  };

  /** For tests, which must not inherit another test's claims. */
  const reset = () => {
    claimed.clear();
    reported.clear();
    inFlight.clear();
    identityLookups = new WeakMap();
  };

  return { claim, reset };
};
