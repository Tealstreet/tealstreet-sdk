/**
 * Answers a hosted server's `sign-req` frames for COSIGNED accounts. The server runs the
 * account's streams and algos; the key stays here, so every signature it needs is asked for
 * over the socket and answered by the browser.
 *
 * One reply per request copy, on the connection the copy arrived on, while its registration is
 * still current. A request this host can prove it will not sign is refused with a reason; a slow
 * one is only reported, because the server counts refusals but reads silence as a slow page.
 */
import { joinProofRequestJson, joinProofResponse, readJoinProofId } from './joinProofTransport';
import { noteSignRequestReceived, signRequest, takeSignRequestReceivedAt, warmSigningExchange } from './signingHost';
import {
  SIGN_REQUEST_TIMEOUT_MS,
  SIGN_SLOW_AFTER_MS,
  type HostSignRefusalReport,
  type SignRefusalReason,
} from './signRefusal';

const MAX_JOIN_PROOF_REPLIES = 500;
// Match the signer deadline; the SDK also enforces the original issue time.
const JOIN_PROOF_REPLY_TIMEOUT_MS = SIGN_REQUEST_TIMEOUT_MS;
const SIGN_FORWARDS_CAP = 500;

/** What the responder reads of an account's registration. A new registration is a new object. */
export interface SignResponderAccount {
  /** Which owner a forwarded request goes to, and whose reply is accepted. */
  portId: number;
  exchangeName: string;
  initPayload: Record<string, unknown> | null;
  /** Moves on whenever the account's admission is retired; replies from before it are dropped. */
  admissionRevision: number;
  /** The server holds this account's key, so the browser never signs for it. */
  delegated?: unknown;
  /** The registration has ended. */
  stopNoticesRetired?: boolean;
  /** The forwarded owner answers admission proofs. */
  joinProofOnPage?: boolean;
  /** The forwarded owner signs everything for this account. */
  pageSigns?: boolean;
}

export interface SignRequestHost<Account extends SignResponderAccount> {
  accounts: ReadonlyMap<string, Account>;
  /** Removed accounts whose algos are stopping, by `instanceId`: only `stopCancel` requests reach them. */
  stopping?: ReadonlyMap<string, Account>;
  /**
   * This host is the page itself and signs for every account it holds. There is nobody to forward
   * a signing request to, so one it cannot sign is refused at once.
   */
  isPage?: boolean;
  /** Names the current connection; it changes on every open and every close. */
  generation(): number;
  isOpen(): boolean;
  /** Send on the current socket now, never through a queue that outlives it. */
  send(message: object): void;
  /** Hand a request to the account's owner, which answers through `acceptReply` / `acceptJoinProof`. */
  forward(portId: number, payload: Record<string, unknown>): void;
  /**
   * Whether the server may still run an account of this name that was removed here
   * (`createOwedRemovals().has`). A host that can re-add an account under the same name must pass it.
   */
  removalOwed?(accountName: string): boolean;
  report(report: HostSignRefusalReport): void;
  /** An addressed request left for the account's owner. */
  onForwarded?(account: Account, request: Record<string, unknown>, receivedMonotonicAt: number): void;
}

/** Echoed back with the owner's reply to a forwarded `signing_request`. */
export type SignRoute = { generation: number; seq: number; broadcast?: true };

export interface SignReplyPayload {
  instanceId?: unknown;
  data?: unknown;
  signRoute?: unknown;
  portReceivedAt?: number;
  signedAt?: number;
}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

function signWindowOpen(receivedAt: number, receivedMonotonicAt: number): boolean {
  const age = Date.now() - receivedAt;
  return age >= 0 && age < SIGN_REQUEST_TIMEOUT_MS && performance.now() - receivedMonotonicAt < SIGN_REQUEST_TIMEOUT_MS;
}

export function createSignRequestResponder<Account extends SignResponderAccount>(host: SignRequestHost<Account>) {
  type Recipient = { accountName: string; entry: Account; admission: number };
  type Forward = { route: SignRoute; recipients: Recipient[]; receivedAt: number; receivedMonotonicAt: number };
  /** A request signed here. Compared by identity: a re-sent copy replaces it. */
  type PendingSign = { id: string; slowTimer: ReturnType<typeof setTimeout> };
  type JoinProofReply = {
    portId: number;
    accountName: string;
    id: string;
    expiresAt: number;
    complete: boolean;
    current: () => boolean;
    send: (result: unknown) => void;
  };

  const { accounts } = host;
  const pendingSigns = new Map<string, PendingSign>();
  /** The latest forwarded copy for each id, including reused IDs on the same socket. */
  const latestForwards = new Map<string, Forward>();
  const joinProofReplies = new Map<number, JoinProofReply>();
  let lastForwardSeq = 0;
  let nextJoinProofToken = 0;

  const holds = (accountName: string, entry: Account) =>
    accounts.get(accountName) === entry || host.stopping?.get(entry.initPayload?.instanceId as string) === entry;

  const isConnection = (generation: number) => generation === host.generation() && host.isOpen();

  const respond = (data: unknown, timing?: object) =>
    host.send({ t: 'sign-res', d: data, ...(timing ? { ts: timing } : {}) });

  function reportFor(
    request: Record<string, unknown> | undefined,
    reason: HostSignRefusalReport['reason'],
  ): HostSignRefusalReport {
    const accountName = request?.accountName as string | undefined;
    const exchangeName = accountName ? accounts.get(accountName)?.exchangeName : undefined;
    return {
      reason,
      ...(accountName ? { accountName } : {}),
      ...(exchangeName ? { exchangeName } : {}),
      ...(typeof request?.type === 'string' ? { kind: request.type } : {}),
    };
  }

  /**
   * Refuse a request on the connection it arrived on. The server re-sends a pending request on
   * its next socket under the same id, and that copy is answered on its own connection.
   */
  function refuse(
    generation: number,
    request: Record<string, unknown> | undefined,
    reason: SignRefusalReason,
    error: string,
  ): void {
    if (!isConnection(generation)) return;
    const id = request?.id as string | undefined;
    takeSignRequestReceivedAt(id);
    respond({ id, error, reason });
    host.report(reportFor(request, reason));
  }

  function routeFor(id: unknown, broadcast: boolean, recipients: Recipient[]): SignRoute {
    const seq = ++lastForwardSeq;
    const route = { generation: host.generation(), seq, ...(broadcast ? { broadcast: true as const } : {}) };
    if (typeof id === 'string') {
      if (latestForwards.size >= SIGN_FORWARDS_CAP) latestForwards.delete(latestForwards.keys().next().value!);
      latestForwards.set(id, { route, recipients, receivedAt: Date.now(), receivedMonotonicAt: performance.now() });
    }
    return route;
  }

  /** One reply per forwarded copy, on the socket and registration that received it. */
  function takeForward(portId: number, { instanceId, data, signRoute }: SignReplyPayload): boolean {
    const { id, error } = (data ?? {}) as { id?: unknown; error?: unknown };
    const route = signRoute as Partial<SignRoute> | undefined;
    if (typeof id !== 'string' || route?.generation !== host.generation() || !host.isOpen()) return false;
    const forward = latestForwards.get(id);
    if (!forward || forward.route.seq !== route.seq || !signWindowOpen(forward.receivedAt, forward.receivedMonotonicAt))
      return false;
    const refusal = typeof error === 'string' && error.length > 0;
    // A broadcast refusal leaves the reply slot open for another recipient.
    if (forward.route.broadcast && refusal) return false;
    const current = forward.recipients.some(
      ({ accountName, entry, admission }) =>
        entry.portId === portId &&
        holds(accountName, entry) &&
        entry.admissionRevision === admission &&
        !entry.stopNoticesRetired &&
        (instanceId === entry.initPayload?.instanceId || (instanceId === undefined && refusal)),
    );
    if (current) latestForwards.delete(id);
    return current;
  }

  /** Track a sign made here, reporting (never refusing) one still running at SIGN_SLOW_AFTER_MS. */
  function trackSign(request: Record<string, unknown>): PendingSign | undefined {
    const id = request.id;
    if (typeof id !== 'string') return undefined;
    clearTimeout(pendingSigns.get(id)?.slowTimer);
    const pending: PendingSign = {
      id,
      slowTimer: setTimeout(() => {
        if (pendingSigns.get(id) === pending)
          host.report(reportFor(request, host.isPage ? 'page_sign_slow' : 'worker_sign_slow'));
      }, SIGN_SLOW_AFTER_MS),
    };
    pendingSigns.set(id, pending);
    return pending;
  }

  /** Whether this sign may still answer: false once a re-sent copy has replaced it. */
  function settleSign(pending: PendingSign | undefined): boolean {
    if (!pending) return true;
    clearTimeout(pending.slowTimer);
    if (pendingSigns.get(pending.id) !== pending) return false;
    pendingSigns.delete(pending.id);
    return true;
  }

  function receiveJoinProof(raw: string, entry: Account, accountName: string): void {
    const instanceId = entry.initPayload?.instanceId;
    if (entry.delegated || typeof instanceId !== 'string' || !instanceId) return;
    const target = { accountName, exchangeName: entry.exchangeName, instanceId };
    const requestJson = joinProofRequestJson(raw);
    const id = requestJson === undefined ? undefined : readJoinProofId(requestJson, target);
    if (!id || requestJson === undefined) return;
    for (const [token, reply] of joinProofReplies) {
      if (reply.expiresAt <= Date.now() || !reply.current()) joinProofReplies.delete(token);
      else if (reply.accountName === accountName && reply.id === id) return;
    }
    if (joinProofReplies.size >= MAX_JOIN_PROOF_REPLIES) return;
    const generation = host.generation();
    const admission = entry.admissionRevision;
    const init = entry.initPayload;
    const token = ++nextJoinProofToken;
    const current = () =>
      isConnection(generation) &&
      accounts.get(accountName) === entry &&
      entry.initPayload === init &&
      entry.admissionRevision === admission &&
      !entry.stopNoticesRetired;
    const reply: JoinProofReply = {
      portId: entry.portId,
      accountName,
      id,
      expiresAt: Date.now() + JOIN_PROOF_REPLY_TIMEOUT_MS,
      complete: false,
      current,
      send(result) {
        if (joinProofReplies.get(token) !== reply || reply.complete || reply.expiresAt <= Date.now() || !current())
          return;
        reply.complete = true;
        respond(joinProofResponse(id, result));
      },
    };
    joinProofReplies.set(token, reply);
    if (entry.joinProofOnPage || entry.pageSigns) {
      host.forward(entry.portId, { op: 'join_proof_request', instanceId, data: requestJson, joinProofToken: token });
    } else {
      // This host cannot show who owns the account, so only the owner's own route may prove it.
      reply.send({ id, error: 'Join proof unavailable' });
    }
  }

  function signHere(accountName: string, signer: string, entry: Account, request: Record<string, unknown>): void {
    const generation = host.generation();
    const receivedAt = Date.now();
    const receivedMonotonicAt = performance.now();
    const admission = entry.admissionRevision;
    const current = () =>
      isConnection(generation) &&
      holds(accountName, entry) &&
      entry.admissionRevision === admission &&
      !entry.stopNoticesRetired &&
      signWindowOpen(receivedAt, receivedMonotonicAt);
    const pending = trackSign(request);
    void signRequest(signer, request)
      .then(({ response, timing }) => {
        if (settleSign(pending) && current()) respond(response, timing);
      })
      .catch((err: unknown) => {
        // No second signer to fall back to: this host owns the socket the request arrived on,
        // and the server already counts errored replies.
        if (!settleSign(pending) || !current()) return;
        refuse(generation, request, 'sign_failed', err instanceof Error ? err.message : 'Signing failed');
      });
  }

  /** Answer one `sign-req` frame: `raw` as received, `request` its parsed `d`. */
  function receive(raw: string, received: Record<string, unknown> | undefined): void {
    // The mark is for this host alone; the signer sees the request without it.
    const { stopCancel, ...unmarked } = received ?? {};
    const request = received && 'stopCancel' in received ? unmarked : received;
    const accountName = request?.accountName as string | undefined;
    const stopping = stopCancel === true ? host.stopping?.get(request?.instanceId as string) : undefined;
    const entry = stopping ?? (accountName ? accounts.get(accountName) : undefined);
    const signer = stopping ? (request?.instanceId as string) : accountName;
    // Admission proofs have a separate raw, single-session route; never broadcast or downgrade them.
    if (isRecord(request) && (request.type === 'join-proof' || 'joinProof' in request)) {
      if (entry && accountName) receiveJoinProof(raw, entry, accountName);
      return;
    }
    if (host.isPage && !accountName) {
      // Never guess whose key was meant, nor touch a named request that shares the id.
      respond({ id: request?.id, error: 'The signing request names no account', reason: 'no_account' });
      host.report(reportFor(request, 'no_account'));
      return;
    }
    if (accountName && request?.instanceId === undefined && host.removalOwed?.(accountName)) {
      // Only a stamped request names a registration; one that shares the id is left alone.
      const error = `The signing request names no registration of ${accountName}`;
      respond({ id: request?.id, error, reason: 'no_account' });
      host.report(reportFor(request, 'no_account'));
      return;
    }
    if (entry?.delegated || entry?.stopNoticesRetired) return;
    // A stamped request may already be in the socket queue when its registration ends.
    // Leave newer copies of its id untouched and preserve the legacy unstamped route.
    const requestInstance = request?.instanceId;
    if (
      requestInstance !== undefined &&
      (typeof requestInstance !== 'string' || !requestInstance || requestInstance !== entry?.initPayload?.instanceId)
    )
      return;
    const id = request?.id as string | undefined;
    if (typeof id === 'string') {
      latestForwards.delete(id);
      settleSign(pendingSigns.get(id));
    }
    // Stamped here because this is the first instant the browser has the request.
    noteSignRequestReceived(id);
    const dispatchedAt = Date.now();
    const receivedMonotonicAt = performance.now();

    // Before the type check, deliberately: a WS-auth request arriving first warms the
    // exchange the next HTTP request needs.
    // Signing state alone is not enough: only a registered account may sign.
    const canSignHere = signer && entry ? warmSigningExchange(signer) : false;
    // An explicit type only: a missing type is not guessed.
    const knownType = request?.type === 'http' || request?.type === 'ws-auth';
    if (canSignHere && accountName && signer && entry && request && knownType) {
      signHere(accountName, signer, entry, request);
      return;
    }

    if (accountName) {
      if (!entry) {
        // Unanswered, the server would wait out its sign timeout on every request.
        refuse(host.generation(), request, 'no_account', `No signer for ${accountName} on this page`);
        return;
      }
      if (host.isPage) {
        if (knownType)
          refuse(host.generation(), request, 'engine_disposed', `No signer for ${accountName} on this page`);
        else refuse(host.generation(), request, 'unsupported_type', 'This page cannot sign this kind of request');
        return;
      }
      if (request) host.onForwarded?.(entry, request, receivedMonotonicAt);
      const signRoute = routeFor(id, false, [{ accountName, entry, admission: entry.admissionRevision }]);
      host.forward(entry.portId, { op: 'signing_request', data: request, dispatchedAt, signRoute });
      return;
    }
    // No accountName on the request: broadcast to every account that could sign it.
    const recipients: Recipient[] = [];
    for (const [name, candidate] of accounts) {
      if (candidate.delegated || candidate.stopNoticesRetired || host.removalOwed?.(name)) continue;
      recipients.push({ accountName: name, entry: candidate, admission: candidate.admissionRevision });
    }
    const signRoute = routeFor(id, true, recipients);
    for (const recipient of recipients)
      host.forward(recipient.entry.portId, { op: 'signing_request', data: request, dispatchedAt, signRoute });
  }

  /** The owner's answer to a forwarded `signing_request`. */
  function acceptReply(portId: number, payload: SignReplyPayload): void {
    const { data, portReceivedAt, signedAt } = payload;
    // Only the single-use original-socket route may publish an admission signature.
    if (isRecord(data) && 'joinProof' in data) return;
    if (!takeForward(portId, payload)) return;
    // The browser-side split rides beside `d`, never in it: `d` is what the server signs with.
    const receivedAt = takeSignRequestReceivedAt((data as { id?: string } | undefined)?.id);
    respond(
      data,
      receivedAt === undefined
        ? undefined
        : {
            workerMs: Date.now() - receivedAt,
            portMs: portReceivedAt === undefined ? undefined : portReceivedAt - receivedAt,
            signMs: signedAt === undefined || portReceivedAt === undefined ? undefined : signedAt - portReceivedAt,
          },
    );
  }

  /** The owner's answer to a forwarded `join_proof_request`. */
  function acceptJoinProof(portId: number, token: number, instanceId: unknown, data: unknown): void {
    const reply = joinProofReplies.get(token);
    if (reply && reply.portId === portId && instanceId === accounts.get(reply.accountName)?.initPayload?.instanceId)
      reply.send(data);
  }

  return {
    receive,
    acceptReply,
    acceptJoinProof,
    /** Call on every open and close: nothing asked on one connection is answered on another. */
    connectionChanged(): void {
      joinProofReplies.clear();
      latestForwards.clear();
    },
  };
}
