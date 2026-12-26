import type { DelegatedAction, DelegatedActionResult } from './delegatedActions';
import type { DelegatedActivationCapabilities, DelegatedActivationFlags } from './delegatedActivation';
import type { ExchangeName } from './types';

import { utf8ToBytes } from '@noble/hashes/utils.js';

import {
  delegatedActionFingerprint,
  isDelegatedAction,
  isDelegatedActionResult,
  isDelegatedFullWriteAction,
} from './delegatedActions';
import { DelegatedActivationError, requireDelegatedAction, requireDelegatedActivation } from './delegatedActivation';
import { unsupportedAlgoAmendField } from './delegatedAlgoActions';
import {
  createDelegatedIntentId,
  DELEGATED_ACK_MAX,
  DELEGATED_OUTCOME_MAX,
  DELEGATED_SUBMIT_MAX,
  delegatedIntentFingerprint,
  delegatedIntentTime,
  delegatedLegResults,
  type DelegatedCapacityRefusal,
  type DelegatedLegResult,
} from './delegatedOrderFrames';
import { deriveRemoteSigningPolicy } from './exchanges/rust/construction';

export type { DelegatedAction, DelegatedActionResult, DelegatedActionOutcome } from './delegatedActions';
export { createDelegatedIntentId } from './delegatedOrderFrames';

const unknownWriteCauses = [
  'WRITE_HTTP_4XX',
  'WRITE_HTTP_5XX',
  'WRITE_TIMEOUT',
  'WRITE_DECODE_UNPROVEN',
  'WRITE_INTERRUPTED',
] as const;
type UnknownWriteCause = (typeof unknownWriteCauses)[number];
const readUnknownWriteCause = (value: unknown) => unknownWriteCauses.find((cause) => cause === value);
const readCapacityRefusal = (venue: ExchangeName, error: Record<string, unknown>): DelegatedCapacityRefusal | undefined =>
  venue === 'phemex' && error.outcome === 'notSent' &&
  error.kind === 'rateLimited' && error.causeCode === 'PHEMEX_TRADING_CAPACITY'
    ? { kind: 'rateLimited', causeCode: 'PHEMEX_TRADING_CAPACITY' }
    : undefined;

export interface OutboxScope {
  owner: string;
  accountName: string;
  venue: ExchangeName;
  /** Stable through reconnect; replaced when the account's admission identity changes. */
  accountId: string;
}
const delegatedNotSentBrand = Symbol('delegatedNotSent');
const delegatedReplayBrand = Symbol('delegatedReplay');
type ProvenNotSent = 'notSent' & { readonly [delegatedNotSentBrand]: true };
export type DelegatedReplayableIntent = DelegatedIntent & { readonly [delegatedReplayBrand]: true };
export type IntentState =
  | 'queued'
  | 'sending'
  | 'acknowledged'
  | 'applied'
  | 'placed'
  | 'refused'
  | 'unsupported'
  | 'unknown'
  | ProvenNotSent
  | 'canceled';

export type DelegatedNotSentEvidence =
  | { kind: 'noHandoff'; source: 'local'; attempted: false }
  | { kind: 'noHandoff'; source: 'adapter'; handedOff: false }
  | { kind: 'routerRefusal'; receipt: 'ack'; received: false }
  | {
      kind: 'routerRefusal';
      receipt: 'outcome';
      outcome: 'refused';
      errorOutcome: 'notSent';
      venueOrderId: null;
    };
type NoHandoffEvidence = Extract<DelegatedNotSentEvidence, { kind: 'noHandoff' }>;
interface EvidenceBinding extends OutboxScope {
  version: 1;
  intentId: string;
  seq: number;
  fingerprint: string;
}
export type StoredDelegatedNotSentEvidence = Readonly<DelegatedNotSentEvidence & EvidenceBinding>;
export type StoredDelegatedNoHandoffEvidence = Readonly<NoHandoffEvidence & EvidenceBinding>;

export interface DelegatedIntent extends OutboxScope {
  /** Persistence schema: action rows use 2; every typed WS action uses v1. */
  version: 1 | 2;
  action?: DelegatedAction;
  result?: DelegatedActionResult;
  fingerprint: string;
  intentId: string;
  /** On version-1 storage, caller keys remain reserved after their completed history ages. */
  callerSuppliedIntentId?: true;
  seq: number;
  params: Record<string, unknown>;
  clockEpoch: string;
  createdAt: number;
  state: IntentState;
  notSentEvidence?: StoredDelegatedNotSentEvidence;
  noHandoffEvidence?: StoredDelegatedNoHandoffEvidence;
  cancelPending: boolean;
  /**
   * The box ACKed this intent and may still execute it after a relaunch (AGT-163), so hosts never
   * settle it "not placed" from age or lookup misses. Absent only on rows written before this field.
   */
  boxAcknowledged?: boolean;
  /** Unknown history expired after 24 hours; never evidence of non-forwarding. */
  retentionExpired?: boolean;
  venueOrderId?: string;
  /** `elements`: an unknown placement's per-leg results (AGT-185); never outcome evidence. */
  error?: {
    message: string;
    outcome?: 'unknown' | 'unsupported' | ProvenNotSent;
    elements?: DelegatedLegResult[];
    kind?: DelegatedCapacityRefusal['kind'];
    causeCode?: UnknownWriteCause | DelegatedCapacityRefusal['causeCode'];
  };
}
export interface OutboxStorage {
  load(scope: Readonly<OutboxScope>): Promise<DelegatedIntent[] | OutboxSnapshot>;
  put(scope: Readonly<OutboxScope>, intent: DelegatedIntent): Promise<void>;
  /** Atomically delete the listed IDs and advance (never lower) the checkpoint. */
  compact(scope: Readonly<OutboxScope>, checkpoint: OutboxCompaction): Promise<void>;
}
export type OutboxSnapshot = {
  sequence: number;
  intents: DelegatedIntent[];
} & ({ version: 1 } | { version: 2; retiredIntentBefore: number });
export type OutboxCompaction = {
  sequence: number;
  retiredIntentIds: string[];
} & ({ version: 1 } | { version: 2; retiredIntentBefore: number });
export interface OutboxOptions extends OutboxScope {
  storage: OutboxStorage;
  clock: { epoch: string; now(): number; unix(): number };
  random(bytes: Uint8Array): void;
  schedule(callback: () => void, delayMs: number): () => void;
  changed?(intent: DelegatedIntent): void;
}
export interface OutboxConnection extends OutboxScope {
  signingMode: 'delegated';
  ready: boolean;
  capabilities: DelegatedActivationCapabilities & {
    delegatedFullWriteActionsV1?: boolean;
    delegatedFullWriteLedgerV1?: boolean;
  };
  instanceId?: string;
  /**
   * True only for physical handoff; explicit false proves no send or buffering.
   * Any other non-true value or a throw is unknown, never no-handoff evidence.
   */
  send(frame: string): boolean;
}

/** Admission budget: an intent not handed off by now was never sent. */
const MAX_AGE_MS = 10_000;
/**
 * A handed-off intent awaits its router/box receipt. Both admit a key until it is 10 s
 * old by their own clocks (5 s future tolerance), so a receipt can land after the budget.
 */
export const DELEGATED_RECEIPT_MAX_AGE_MS = 20_000;
/**
 * A box-ACKed intent is admitted and may wait in the venue's write queue; that wait is not
 * the admission budget. It waits for its outcome this long (the receipt bound + the engine's
 * 120 s command wait + one 20 s venue write attempt), then is unknown (AGT-125). A write
 * plan's own span can run longer, so this age never proves the box is done. Pinned by
 * `delegatedOutboxBounds.test.ts` against the Rust sources.
 */
export const DELEGATED_ACKNOWLEDGED_MAX_AGE_MS = 160_000;
/** The box refuses a key more than 5 s ahead of its clock (`order_contract::key_age`). */
const KEY_FUTURE_MS = 5_000;
/**
 * A row raises the retirement floor only once the box would refuse its key anyway, so the
 * floor never refuses an id the box could still accept (sibling legs share a timestamp).
 */
const RETIREMENT_MARGIN_MS = MAX_AGE_MS + KEY_FUTURE_MS;
/** One past the largest UUIDv7 time. A floor ahead of the clock is legal: a corrected fast
 * clock leaves one, and it only refuses caller ids as Unknown while minted ids skip it. */
const MAX_INTENT_FLOOR = 2 ** 48;
const MAX_PENDING = 1024;
const UNKNOWN_RETENTION_MS = 24 * 60 * 60 * 1000;
const COMPLETED_HISTORY = 32;
const STATES: readonly string[] = [
  'queued',
  'sending',
  'acknowledged',
  'placed',
  'applied',
  'refused',
  'unsupported',
  'unknown',
  'notSent',
  'canceled',
];
const clone = <T>(value: T): T => JSON.parse(JSON.stringify(value)) as T;

function readNotSentEvidence(value: unknown): DelegatedNotSentEvidence | undefined {
  if (!record(value)) return;
  if (value.kind === 'noHandoff') {
    if (value.source === 'local' && value.attempted === false)
      return { kind: 'noHandoff', source: 'local', attempted: false };
    if (value.source === 'adapter' && value.handedOff === false)
      return { kind: 'noHandoff', source: 'adapter', handedOff: false };
  }
  if (value.kind === 'routerRefusal') {
    if (value.receipt === 'ack' && value.received === false)
      return { kind: 'routerRefusal', receipt: 'ack', received: false };
    if (
      value.receipt === 'outcome' &&
      value.outcome === 'refused' &&
      value.errorOutcome === 'notSent' &&
      value.venueOrderId === null
    )
      return {
        kind: 'routerRefusal',
        receipt: 'outcome',
        outcome: 'refused',
        errorOutcome: 'notSent',
        venueOrderId: null,
      };
  }
}

function validBinding(value: { venue: ExchangeName; accountId: string }): boolean {
  return (
    typeof value.accountId === 'string' &&
    value.accountId.length > 0 &&
    deriveRemoteSigningPolicy(value.venue)?.enabled === true
  );
}

function sameScope(value: unknown, expected: OutboxScope): boolean {
  return (
    record(value) &&
    value.owner === expected.owner &&
    value.accountName === expected.accountName &&
    value.venue === expected.venue &&
    value.accountId === expected.accountId
  );
}

function storedEvidence(row: DelegatedIntent, value: unknown): DelegatedNotSentEvidence | undefined {
  if (
    !record(value) ||
    value.version !== 1 ||
    !sameScope(value, row) ||
    value.intentId !== row.intentId ||
    value.seq !== row.seq ||
    value.fingerprint !== row.fingerprint
  )
    return;
  return readNotSentEvidence(value);
}

function storedNotSentEvidence(row: DelegatedIntent): DelegatedNotSentEvidence | undefined {
  return storedEvidence(row, row.notSentEvidence);
}

function storedNoHandoffEvidence(row: DelegatedIntent): NoHandoffEvidence | undefined {
  const proof = storedEvidence(row, row.noHandoffEvidence);
  return proof?.kind === 'noHandoff' ? proof : undefined;
}

function unprovenNotSent(row: DelegatedIntent): void {
  row.state = 'unknown';
  delete row.notSentEvidence;
  delete row.noHandoffEvidence;
  if (record(row.error) && row.error.outcome === 'notSent') row.error.outcome = 'unknown';
}

/** Only positive evidence for this intent can construct a notSent result. */
export function markDelegatedNotSent(row: DelegatedIntent, evidence: DelegatedNotSentEvidence): boolean {
  const proof = readNotSentEvidence(evidence);
  if (
    !validBinding(row) ||
    !proof ||
    (proof.kind === 'noHandoff' && !['queued', 'canceled', 'notSent'].includes(row.state))
  ) {
    unprovenNotSent(row);
    return false;
  }
  row.notSentEvidence = Object.freeze({
    ...proof,
    version: 1,
    owner: row.owner,
    accountName: row.accountName,
    venue: row.venue,
    accountId: row.accountId,
    intentId: row.intentId,
    seq: row.seq,
    fingerprint: row.fingerprint,
  });
  Object.defineProperty(row, delegatedNotSentBrand, {
    value: true,
    configurable: false,
    enumerable: false,
    writable: false,
  });
  row.state = 'notSent' as ProvenNotSent;
  delete row.noHandoffEvidence;
  delete row.retentionExpired;
  if (record(row.error)) row.error.outcome = row.state;
  return true;
}

/** Only whole-intent no-handoff evidence can authorize a queued submission. */
export function markDelegatedReplayable(
  row: DelegatedIntent,
  evidence: DelegatedNotSentEvidence,
): row is DelegatedReplayableIntent {
  const proof = readNotSentEvidence(evidence);
  if (!validBinding(row) || !proof || proof.kind !== 'noHandoff' || row.state !== 'queued') {
    unprovenNotSent(row);
    return false;
  }
  delete row.notSentEvidence;
  delete row.noHandoffEvidence;
  // Keep the removable proof field after the non-serialized runtime brand.
  Object.defineProperty(row, delegatedReplayBrand, {
    value: true,
    configurable: false,
    enumerable: false,
    writable: false,
  });
  row.noHandoffEvidence = Object.freeze({
    ...proof,
    version: 1,
    owner: row.owner,
    accountName: row.accountName,
    venue: row.venue,
    accountId: row.accountId,
    intentId: row.intentId,
    seq: row.seq,
    fingerprint: row.fingerprint,
  });
  if (record(row.error) && row.error.outcome === 'notSent') row.error.outcome = 'unknown';
  return true;
}

export interface EnqueueOptions {
  intentId: string;
}

export class DelegatedIntentError extends Error {
  constructor(readonly code: 'invalidIntentId' | 'intentConflict' | 'intentNotDurable' | 'intentRetired') {
    super(
      {
        invalidIntentId: 'Caller intent id must be a canonical UUIDv7',
        intentConflict: 'Intent id is already bound to different parameters',
        intentNotDurable: 'Original intent was not persisted; it cannot be submitted again',
        intentRetired: 'This intent was retired; reconcile its original outcome instead of sending it again',
      }[code],
    );
    this.name = 'DelegatedIntentError';
  }

  get outcome(): 'unknown' | undefined {
    return this.code === 'invalidIntentId' ? undefined : 'unknown';
  }
}

export class DelegatedOutbox {
  private readonly scope: Readonly<OutboxScope>;
  private readonly intents = new Map<string, DelegatedIntent>();
  private readonly timers = new Map<string, () => void>();
  private readonly sent = new Map<string, Readonly<OutboxConnection>>();
  private readonly canceled = new Map<string, Readonly<OutboxConnection>>();
  private readonly durable = new Set<string>();
  // A metadata-only retry must preserve the committed state, even when a newer
  // in-memory transition failed to persist or handoff stopped after write-ahead.
  private readonly persistedIntents = new Map<string, DelegatedIntent>();
  // Only current, durably completed rows can release capacity or retire.
  private readonly completedIntents = new Map<string, DelegatedIntent>();
  // Rows whose retirement awaits compaction; a cancel waits for it to settle.
  private readonly retiring = new Set<string>();
  private connection?: Readonly<OutboxConnection>;
  private activationConnection?: Readonly<OutboxConnection>;
  private active = true;
  private sequence = 0;
  private checkpointVersion: 1 | 2 = 1;
  private retiredIntentBefore = 0;
  private readonly outcomeSequences = new Map<string, number>();
  private work: Promise<unknown> = Promise.resolve();

  static async open(options: OutboxOptions): Promise<DelegatedOutbox> {
    const box = new DelegatedOutbox(options);
    try {
      const saved = await options.storage.load(box.scope);
      const rows = Array.isArray(saved) ? saved : saved.intents;
      if (!Array.isArray(saved)) {
        if (
          ![1, 2].includes(saved.version) ||
          !Number.isSafeInteger(saved.sequence) ||
          saved.sequence < 0 ||
          (saved.version === 2 &&
            (!Number.isSafeInteger(saved.retiredIntentBefore) ||
              saved.retiredIntentBefore < 0 ||
              saved.retiredIntentBefore > MAX_INTENT_FLOOR))
        )
          throw new Error('Invalid outbox checkpoint');
        box.sequence = saved.sequence;
        box.checkpointVersion = saved.version;
        if (saved.version === 2) box.retiredIntentBefore = saved.retiredIntentBefore;
      }
      if (!Array.isArray(rows) || rows.length > MAX_PENDING + COMPLETED_HISTORY)
        throw new Error('Outbox capacity exceeded');
      // Reject the entire load before any persistence or compaction, including
      // legacy records whose initiating account cannot be established.
      if (rows.some((row) => !sameScope(row, box.scope))) throw new Error('Persisted outbox scope differs');
      for (const saved of [...rows]) {
        const row = clone(saved);
        if (
          ![1, 2].includes(row.version) ||
          !sameScope(row, box.scope) ||
          delegatedIntentTime(row.intentId) < 0 ||
          !Number.isSafeInteger(row.seq) ||
          row.seq < 1 ||
          !Number.isFinite(row.createdAt) ||
          row.createdAt < 0 ||
          !STATES.includes(row.state) ||
          !row.params ||
          typeof row.params !== 'object' ||
          Array.isArray(row.params) ||
          typeof row.cancelPending !== 'boolean' ||
          (row.boxAcknowledged !== undefined && typeof row.boxAcknowledged !== 'boolean') ||
          (row.callerSuppliedIntentId !== undefined && row.callerSuppliedIntentId !== true) ||
          (row.retentionExpired !== undefined && (row.retentionExpired !== true || row.state !== 'unknown')) ||
          box.intents.has(row.intentId)
        )
          throw new Error('Invalid persisted intent');
        if (
          (row.version === 2 &&
            (!isDelegatedAction(row.action) || Object.keys(row.params).length > 0 || row.state === 'placed')) ||
          (row.version === 1 && (row.action !== undefined || row.state === 'applied'))
        )
          throw new Error('Invalid persisted action');
        if (
          row.state === 'applied' &&
          (!row.action || !isDelegatedActionResult(row.result, row.action.kind, row.action))
        )
          throw new Error('Invalid persisted action result');
        if (
          row.state === 'unsupported' &&
          (!row.action ||
            row.result !== undefined ||
            row.cancelPending ||
            !record(row.error) ||
            row.error.outcome !== 'unsupported' ||
            typeof row.error.message !== 'string' ||
            [...row.error.message].length > 512)
        )
          throw new Error('Invalid persisted unsupported action');
        const fingerprint = row.action
          ? delegatedActionFingerprint(row.accountName, row.intentId, row.action, row.seq)
          : delegatedIntentFingerprint(row.accountName, row.intentId, row.params, row.seq);
        if (row.fingerprint !== fingerprint) throw new Error('Persisted fingerprint differs');
        box.sequence = Math.max(box.sequence, row.seq);
        // An older row may have been ACKed before going unknown; assume the box holds it.
        row.boxAcknowledged ??= ['sending', 'acknowledged', 'unknown'].includes(row.state);
        // A stored ACKed state is the evidence, even beside a stale false an older build kept.
        if (row.state === 'acknowledged') row.boxAcknowledged = true;
        // JSON cannot carry the private runtime brand. Validate and reissue it.
        if (row.state === 'notSent' || row.state === 'refused') {
          const proof = storedNotSentEvidence(row);
          if (proof) markDelegatedNotSent(row, proof);
          else unprovenNotSent(row);
        }
        // A persisted handoff can have crossed the physical socket boundary.
        if (row.state === 'sending' || row.state === 'acknowledged') {
          row.state = 'unknown';
          row.cancelPending = false;
        }
        // Legacy terminal labels cannot settle a still-pending router cancellation.
        if (row.cancelPending && ['notSent', 'canceled'].includes(row.state)) unprovenNotSent(row);
        if (row.state === 'queued') {
          const proof = storedNoHandoffEvidence(row);
          if (
            row.clockEpoch !== options.clock.epoch ||
            box.expired(row) ||
            !proof ||
            !markDelegatedReplayable(row, proof)
          )
            unprovenNotSent(row);
        }
        // A stored leg list is display data for a row still unknown: drop any other, keep the row.
        if (record(row.error) && row.error.elements !== undefined) {
          const elements =
            row.version === 1 && row.state === 'unknown' ? delegatedLegResults(row.error.elements) : undefined;
          if (elements) row.error.elements = elements;
          else delete row.error.elements;
        }
        if (record(row.error) && (row.state !== 'notSent' || !readCapacityRefusal(row.venue, row.error))) {
          delete row.error.kind;
          if (row.state !== 'unknown' || !readUnknownWriteCause(row.error.causeCode)) delete row.error.causeCode;
        }
        box.intents.set(row.intentId, row);
        await box.persist(row);
      }
      if (box.pendingCount() > MAX_PENDING) throw new Error('Outbox capacity exceeded');
      await box.compact();
      for (const row of box.intents.values()) box.arm(row);
      return box;
    } catch (error) {
      box.close();
      throw error;
    }
  }

  private constructor(private readonly options: OutboxOptions) {
    if (!options.owner || !options.accountName || !options.clock.epoch || !validBinding(options))
      throw new Error('Outbox scope is required');
    if (typeof options.storage.compact !== 'function') throw new Error('Outbox storage requires atomic compaction');
    this.scope = Object.freeze({
      owner: options.owner,
      accountName: options.accountName,
      venue: options.venue,
      accountId: options.accountId,
    });
  }

  /** Explicit host admission for the place/reduce-only-close protocol slice. */
  activate(connection: OutboxConnection, flags: DelegatedActivationFlags): Readonly<OutboxConnection> {
    // Even a refused replacement retires the previous ticket and deferred work.
    if (this.connection) this.disconnect(this.connection);
    requireDelegatedActivation(connection.capabilities, flags, connection.venue);
    if (!connection.ready)
      throw new DelegatedActivationError('delegatedConnectionNotAdmitted', 'The trading connection is still getting ready');
    const captured = this.connect(connection);
    this.activationConnection = captured;
    return captured;
  }

  /** Low-level connection: the host must already have completed admission. */
  connect(connection: OutboxConnection): Readonly<OutboxConnection> {
    if (this.connection) this.disconnect(this.connection);
    if (
      !this.active ||
      !sameScope(connection, this.scope) ||
      deriveRemoteSigningPolicy(connection.venue)?.enabled !== true ||
      connection.signingMode !== 'delegated'
    )
      throw new Error('Outbox connection scope differs');
    this.sent.clear();
    this.canceled.clear();
    this.outcomeSequences.clear();
    this.connection = Object.freeze({
      ...connection,
      capabilities: Object.freeze({
        ...connection.capabilities,
        ...(connection.capabilities.delegatedActivationScopeV1
          ? {
              delegatedActivationScopeV1: Object.freeze({ ...connection.capabilities.delegatedActivationScopeV1 }),
            }
          : {}),
      }),
      instanceId: connection.instanceId || undefined,
    });
    return this.connection;
  }

  disconnect(connection: Readonly<OutboxConnection>): void {
    if (this.connection !== connection) return;
    this.connection = undefined;
    this.activationConnection = undefined;
    for (const row of this.intents.values()) {
      if (row.state !== 'sending' && row.state !== 'acknowledged') continue;
      row.state = 'unknown';
      this.stopTimer(row.intentId);
      this.changed(row);
      this.arm(row);
      void this.serial(async () => {
        if (!this.active) return;
        await this.persist(row);
        if (this.active) await this.compact();
      }).catch(() => {
        /* Write-ahead sending still restores as unknown. */
      });
    }
  }

  close(): void {
    this.active = false;
    this.connection = undefined;
    this.activationConnection = undefined;
    for (const row of this.intents.values()) {
      if (row.state !== 'sending' && row.state !== 'acknowledged') continue;
      row.state = 'unknown';
      this.changed(row);
    }
    for (const cancel of this.timers.values()) cancel();
    this.timers.clear();
    this.sent.clear();
    this.canceled.clear();
    this.outcomeSequences.clear();
  }

  entries(): DelegatedIntent[] {
    return [...this.intents.values()].map((row) => {
      this.normalizeNotSent(row);
      return clone(row);
    });
  }

  enqueueAction(action: string, params: Record<string, unknown>): Promise<string>;
  enqueueAction(action: DelegatedAction, options?: EnqueueOptions): Promise<string>;
  async enqueueAction(
    action: string | DelegatedAction,
    paramsOrOptions?: Record<string, unknown> | EnqueueOptions,
  ): Promise<string> {
    if (typeof action === 'string') {
      const connection = this.connection;
      if (!connection || this.activationConnection !== connection || !this.current(connection))
        throw new DelegatedActivationError(
          'delegatedConnectionNotAdmitted',
          'This connection isn’t ready to make changes yet',
        );
      if (action !== 'place' && action !== 'close') requireDelegatedAction(action, {});
      const params = clone(paramsOrOptions as Record<string, unknown>);
      requireDelegatedAction(action, params);
      return this.enqueue(params);
    }
    if (!isDelegatedAction(action)) throw new Error(unsupportedAlgoAmendField(action) ?? 'Invalid delegated action');
    return this.enqueueIntent({}, clone(action), paramsOrOptions as EnqueueOptions | undefined);
  }

  async enqueue(params: Record<string, unknown>, options?: EnqueueOptions): Promise<string> {
    return this.enqueueIntent(params, undefined, options);
  }

  private enqueueIntent(
    params: Record<string, unknown>,
    action?: DelegatedAction,
    options?: EnqueueOptions,
    compacted = false,
  ): Promise<string> {
    const createdAt = this.options.clock.now();
    if (!this.active) return Promise.reject(new Error('Outbox is closed or full'));
    if (!params || Array.isArray(params) || typeof params !== 'object' || params.clientOrderId !== undefined)
      return Promise.reject(new Error('Outbox owns the client order id'));
    if (options !== undefined) {
      try {
        if (typeof options?.intentId !== 'string') throw new Error('Invalid key');
        delegatedIntentTime(options.intentId);
      } catch {
        return Promise.reject(new DelegatedIntentError('invalidIntentId'));
      }
      const existing = this.intents.get(options.intentId);
      if (existing) {
        const fingerprint = action
          ? delegatedActionFingerprint(this.scope.accountName, existing.intentId, action, existing.seq)
          : delegatedIntentFingerprint(this.scope.accountName, existing.intentId, params, existing.seq);
        if (!!existing.action !== !!action || existing.fingerprint !== fingerprint)
          return Promise.reject(new DelegatedIntentError('intentConflict'));
        // Serialize behind the original put: a retry must not report durability
        // before that write commits, or turn its failure into another submission.
        return this.serial(async () => {
          if (!this.active) throw new Error('Outbox is closed or full');
          const committed = this.persistedIntents.get(existing.intentId);
          if (!committed) throw new DelegatedIntentError('intentNotDurable');
          if (!committed.callerSuppliedIntentId) {
            const reservation = clone(committed);
            // JSON snapshots carry evidence, not runtime brands. Reissue only
            // from the same constructors used by restore; never infer no send
            // from the current in-memory label or a failed storage operation.
            if (reservation.state === 'notSent') {
              const proof = storedNotSentEvidence(reservation);
              if (proof) markDelegatedNotSent(reservation, proof);
              else unprovenNotSent(reservation);
            } else if (reservation.state === 'queued') {
              const proof = storedNoHandoffEvidence(reservation);
              if (proof) markDelegatedReplayable(reservation, proof);
              else unprovenNotSent(reservation);
            }
            reservation.callerSuppliedIntentId = true;
            await this.options.storage.put(this.scope, reservation);
            this.persistedIntents.set(existing.intentId, reservation);
          }
          // A failed reservation put leaves this false so the next retry must
          // commit it again. Do not mark a newer business outcome durable.
          existing.callerSuppliedIntentId = true;
          this.refreshCompleted(existing);
          return existing.intentId;
        });
      }
    }
    if (this.pendingCount() >= MAX_PENDING) return Promise.reject(new Error('Outbox is closed or full'));
    if (this.intents.size >= MAX_PENDING + COMPLETED_HISTORY) {
      // Completed rows inside the key window can fill the total and have no timer of their own.
      if (compacted) return Promise.reject(new Error('Outbox is closed or full'));
      return this.serial(() => this.compact()).then(
        () => this.enqueueIntent(params, action, options, true),
        () => Promise.reject(new Error('Outbox is closed or full')),
      );
    }
    const intentId =
      options?.intentId ?? createDelegatedIntentId(Math.floor(this.options.clock.unix()), this.options.random);
    if (options) {
      const time = delegatedIntentTime(intentId);
      if (time > this.options.clock.unix() + KEY_FUTURE_MS)
        return Promise.reject(new DelegatedIntentError('invalidIntentId'));
      // Only a caller's id can be a replay; one minted here is fresh whatever the clock did.
      if (time < this.retiredIntentBefore) return Promise.reject(new DelegatedIntentError('intentRetired'));
    }
    if (this.intents.has(intentId) || !Number.isSafeInteger(this.sequence + 1))
      return Promise.reject(new Error('Intent id or sequence exhausted'));
    const row: DelegatedIntent = {
      ...this.scope,
      version: action ? 2 : 1,
      ...(action ? { action } : {}),
      fingerprint: action
        ? delegatedActionFingerprint(this.scope.accountName, intentId, action, this.sequence + 1)
        : delegatedIntentFingerprint(this.scope.accountName, intentId, params, this.sequence + 1),
      intentId,
      ...(options ? { callerSuppliedIntentId: true as const } : {}),
      seq: this.sequence + 1,
      params: clone(params),
      clockEpoch: this.options.clock.epoch,
      createdAt,
      state: 'queued',
      cancelPending: false,
      boxAcknowledged: false,
    };
    if (!Number.isFinite(row.createdAt) || row.createdAt < 0)
      return Promise.reject(new Error('Invalid monotonic clock'));
    if (JSON.stringify(row.params).length > 60 * 1024)
      return Promise.reject(new Error('Order parameters are too large'));
    this.sequence = row.seq;
    this.intents.set(intentId, row);
    markDelegatedReplayable(row, { kind: 'noHandoff', source: 'local', attempted: false });
    this.arm(row);
    this.changed(row);
    const connection = this.connection;
    return this.serial(async () => {
      if (!this.active) return intentId;
      try {
        await this.persist(row);
      } catch (error) {
        markDelegatedNotSent(row, { kind: 'noHandoff', source: 'local', attempted: false });
        this.stopTimer(row.intentId);
        this.changed(row);
        throw error;
      }
      if (connection && this.replayable(row)) await this.sendIntent(row, connection);
      await this.compact().catch(() => {
        // Keep retirement pending for a later flush without hiding the durable
        // intent ID after a successful physical handoff.
      });
      return intentId;
    });
  }

  flush(connection: Readonly<OutboxConnection>): Promise<void> {
    return this.serial(async () => {
      for (const row of [...this.intents.values()].sort((a, b) => a.seq - b.seq)) {
        if (!this.current(connection)) return;
        this.normalizeNotSent(row);
        if (!this.durable.has(row.intentId)) await this.persist(row);
        if (this.replayable(row)) await this.sendIntent(row, connection);
        if (row.cancelPending) await this.sendCancellation(row, connection);
      }
      await this.compact();
    });
  }

  receive(connection: Readonly<OutboxConnection>, frame: unknown): Promise<void> {
    return this.serial(async () => {
      if (!this.current(connection)) return;
      let parsed: unknown = frame;
      let wireSize: number | undefined;
      if (typeof parsed === 'string') {
        // Bound the actual received bytes before parsing can discard whitespace
        // or normalize escaped text. ACKs get their smaller bound below.
        if (parsed.length > DELEGATED_OUTCOME_MAX) return;
        wireSize = utf8ToBytes(parsed).length;
        if (wireSize > DELEGATED_OUTCOME_MAX) return;
        try {
          parsed = JSON.parse(parsed);
        } catch {
          return;
        }
      }
      if (
        !record(parsed) ||
        !['order.ack', 'order.outcome', 'order.actionAck', 'order.actionOutcome'].includes(
          typeof parsed.t === 'string' ? parsed.t : '',
        ) ||
        !record(parsed.d)
      )
        return;
      const d = parsed.d;
      if (d.accountName !== this.scope.accountName || d.instanceId !== connection.instanceId) return;
      const size = wireSize ?? utf8ToBytes(JSON.stringify(parsed)).length;
      if (
        size > (parsed.t === 'order.ack' || parsed.t === 'order.actionAck' ? DELEGATED_ACK_MAX : DELEGATED_OUTCOME_MAX)
      )
        return;
      const data = d;
      if (typeof data.intentId !== 'string') return;
      const row = this.intents.get(data.intentId);
      if (!row || data.seq !== row.seq) return;
      if (row.action) {
        if (!this.actionCurrent(connection, row.action) || !this.actionReceipt(row, parsed.t, data)) return;
      } else if (parsed.t === 'order.ack' && typeof data.received === 'boolean') {
        if (!['queued', 'sending', 'unknown', 'notSent', 'canceled'].includes(row.state)) return;
        if (row.retentionExpired && data.received) return;
        if (data.received) {
          row.state = 'acknowledged';
          row.boxAcknowledged = true;
        } else {
          markDelegatedNotSent(row, { kind: 'routerRefusal', receipt: 'ack', received: false });
          // The router refused the whole intent, so the box holds nothing, whatever a default claimed.
          row.boxAcknowledged = false;
        }
        delete row.retentionExpired;
      } else if (
        parsed.t === 'order.outcome' &&
        (data.outcome === 'placed' || data.outcome === 'refused' || data.outcome === 'unknown')
      ) {
        // SDK #3630 / NX #9945 preserve the same intent bits in native caller IDs.
        // Accept only these lossless forms, never arbitrary or foreign IDs.
        if (
          data.clientOrderId !== null &&
          data.clientOrderId !== row.intentId &&
          data.clientOrderId !== row.intentId.replaceAll('-', '') &&
          data.clientOrderId !== `0x${row.intentId.replaceAll('-', '')}`
        )
          return;
        // Router counters describe delivery on this captured socket, not the
        // business result. Another intent's live/replayed result is no fence.
        if (
          !Number.isSafeInteger(data.outcomeSeq) ||
          Number(data.outcomeSeq) <= (this.outcomeSequences.get(row.intentId) ?? 0)
        )
          return;
        if (data.outcome === 'placed' && (typeof data.venueOrderId !== 'string' || !data.venueOrderId)) return;
        if (
          record(data.error) &&
          data.error.outcome === 'notSent' &&
          (data.outcome !== 'refused' || data.venueOrderId !== null)
        )
          return;
        this.outcomeSequences.set(row.intentId, Number(data.outcomeSeq));
        // A refusal without admitted no-forwarding evidence is uncertainty,
        // never a terminal result. Only the constructor below can prove it.
        row.state = data.outcome === 'refused' ? 'unknown' : data.outcome;
        delete row.retentionExpired;
        if (record(data.error) && typeof data.error.message === 'string') {
          row.error = { message: data.error.message };
          // A plain refusal can be a partly placed bracket, so it says as much as an unknown one.
          const uncertain =
            data.outcome === 'unknown' ||
            (data.outcome === 'refused' && data.error.outcome !== 'notSent' && data.error.outcome !== 'rejected');
          const elements = uncertain ? delegatedLegResults(data.error.elements) : undefined;
          if (elements) row.error.elements = elements;
          const causeCode = uncertain ? readUnknownWriteCause(data.error.causeCode) : undefined;
          if (causeCode) row.error.causeCode = causeCode;
          if (data.error.outcome === 'notSent') {
            const proven = markDelegatedNotSent(row, {
              kind: 'routerRefusal',
              receipt: 'outcome',
              outcome: 'refused',
              errorOutcome: 'notSent',
              venueOrderId: null,
            });
            if (proven) Object.assign(row.error, readCapacityRefusal(row.venue, data.error));
          }
        } else if (row.state === 'placed') {
          delete row.error;
        }
        if (typeof data.venueOrderId === 'string') row.venueOrderId = data.venueOrderId;
        if (row.state !== 'unknown') delete row.error?.elements;
      } else return;
      delete row.noHandoffEvidence;
      row.cancelPending = false;
      this.stopTimer(row.intentId);
      this.changed(row);
      this.arm(row);
      await this.persist(row);
      await this.compact();
    });
  }

  private actionReceipt(row: DelegatedIntent, kind: unknown, data: Record<string, unknown>): boolean {
    if (data.version !== 1 || !row.action) return false;
    if (kind === 'order.actionAck' && typeof data.received === 'boolean') {
      if (!['queued', 'sending', 'unknown', 'notSent', 'canceled'].includes(row.state)) return false;
      // A receipt ACK is not a business result and cannot revoke an existing
      // whole-intent refusal, including evidence revalidated after restore.
      if (data.received && row.state === 'notSent' && storedNotSentEvidence(row)) return false;
      if (row.retentionExpired && data.received) return false;
      if (data.received) {
        row.state = 'acknowledged';
        row.boxAcknowledged = true;
      } else {
        markDelegatedNotSent(row, { kind: 'routerRefusal', receipt: 'ack', received: false });
        // The router refused the whole intent, so the box holds nothing, whatever a default claimed.
        row.boxAcknowledged = false;
      }
      delete row.retentionExpired;
      return true;
    }
    if (
      kind !== 'order.actionOutcome' ||
      !Number.isSafeInteger(data.outcomeSeq) ||
      Number(data.outcomeSeq) <= (this.outcomeSequences.get(row.intentId) ?? 0)
    )
      return false;
    // Queue-cancel uncertainty cannot erase a terminal business result or
    // positive no-handoff proof. A refused outcome after ACK(false) can still
    // attach its authoritative refusal message.
    if (row.state === 'applied' && data.outcome !== 'applied') return false;
    if (row.state === 'unsupported' && data.outcome !== 'unsupported') return false;
    // A refusal without notSent evidence is uncertainty too, never a terminal result.
    const uncertain =
      data.outcome === 'unknown' ||
      (data.outcome === 'refused' && !(record(data.error) && data.error.outcome === 'notSent'));
    if (row.state === 'notSent' && storedNotSentEvidence(row) && uncertain) return false;
    if (data.outcome === 'applied') {
      if (data.error !== null || !isDelegatedActionResult(data.result, row.action.kind, row.action)) return false;
      row.result = clone(data.result);
      row.state = 'applied';
      delete row.error;
    } else {
      if (
        data.result !== null ||
        !record(data.error) ||
        typeof data.error.message !== 'string' ||
        [...data.error.message].length > 512
      )
        return false;
      if (data.outcome === 'refused' && data.error.outcome === 'notSent') {
        row.error = { message: data.error.message };
        // result:null plus this admitted router refusal proves the whole action
        // was not handed off. Normalize it to the shared intent evidence shape.
        const proven = markDelegatedNotSent(row, {
          kind: 'routerRefusal',
          receipt: 'outcome',
          outcome: 'refused',
          errorOutcome: 'notSent',
          venueOrderId: null,
        });
        if (proven) Object.assign(row.error, readCapacityRefusal(row.venue, data.error));
      } else if (data.outcome === 'unsupported' && data.error.outcome === 'unsupported') {
        // A closed-schema rejection is terminal, but is never a replay brand.
        row.state = 'unsupported';
        row.error = { message: data.error.message, outcome: 'unsupported' };
      } else if (
        // A plain refusal is uncertainty. One that claims `notSent` in a malformed receipt, or
        // contradicts itself with `unknown`, is no receipt at all.
        (data.outcome === 'refused' && data.error.outcome !== 'notSent' && data.error.outcome !== 'unknown') ||
        (data.outcome === 'unknown' && data.error.outcome === 'unknown')
      ) {
        row.state = 'unknown';
        const causeCode = readUnknownWriteCause(data.error.causeCode);
        row.error = { message: data.error.message, outcome: 'unknown', ...(causeCode ? { causeCode } : {}) };
      } else return false;
      delete row.result;
    }
    delete row.retentionExpired;
    this.outcomeSequences.set(row.intentId, Number(data.outcomeSeq));
    return true;
  }

  private actionCurrent(connection: Readonly<OutboxConnection>, action?: DelegatedAction): boolean {
    return (
      this.current(connection) &&
      connection.capabilities.delegatedOrderActionsV1 === true &&
      connection.capabilities.delegatedOrderActionLedgerV1 === true &&
      (!action ||
        !isDelegatedFullWriteAction(action) ||
        (connection.capabilities.delegatedFullWriteActionsV1 === true &&
          connection.capabilities.delegatedFullWriteLedgerV1 === true))
    );
  }

  /**
   * Removes an entry the host has settled (applied, not sent or venue-rejected)
   * instead of retaining it as completed history or 24 h unknown work. In-flight and
   * cancel-pending intents stay, and so do caller keys on version-1 storage, which has
   * no floor to refuse their replay. Resolves whether it was removed.
   */
  retire(intentId: string): Promise<boolean> {
    return this.serial(async () => {
      const row = this.intents.get(intentId);
      if (
        !this.active ||
        !row ||
        row.cancelPending ||
        (row.callerSuppliedIntentId && this.checkpointVersion === 1) ||
        ['queued', 'sending', 'acknowledged'].includes(row.state)
      )
        return false;
      // Inside the key window it stays (the box could still admit a replay); past it, the
      // raised floor refuses a reused caller key as intentRetired / Unknown.
      if (this.checkpointVersion === 2 && !this.pastKeyWindow(intentId)) return false;
      const floor =
        this.checkpointVersion === 2
          ? Math.max(this.retiredIntentBefore, delegatedIntentTime(intentId) + 1)
          : this.retiredIntentBefore;
      this.retiring.add(intentId);
      try {
        await this.options.storage.compact(this.scope, {
          ...(this.checkpointVersion === 2
            ? ({ version: 2, retiredIntentBefore: floor } as const)
            : ({ version: 1 } as const)),
          sequence: this.sequence,
          retiredIntentIds: [intentId],
        });
      } finally {
        this.retiring.delete(intentId);
      }
      this.retiredIntentBefore = floor;
      this.removeIntent(row);
      return true;
    });
  }

  cancel(intentId: string): Promise<void> {
    // Accepted mid-retirement, the cancel would be published and then deleted with the row.
    if (this.retiring.has(intentId)) return this.serial(async () => {}).then(() => this.cancel(intentId));
    const row = this.intents.get(intentId);
    const handedOff =
      row?.state === 'sending' || row?.state === 'acknowledged' || (row?.state === 'unknown' && !row.retentionExpired);
    if (!this.active || !row || (row.state !== 'queued' && !handedOff)) return Promise.resolve();
    row.cancelPending = handedOff;
    row.state = row.cancelPending ? 'unknown' : 'canceled';
    if (row.action && row.cancelPending)
      row.error = { message: 'We’re waiting for confirmation. Check your open orders before trying again.', outcome: 'unknown' };
    this.stopTimer(intentId);
    this.changed(row);
    this.arm(row);
    const connection = this.connection;
    return this.serial(async () => {
      if (!this.active) return;
      await this.persist(row);
      if (connection) await this.sendCancellation(row, connection);
      await this.compact();
    });
  }

  private current(connection: Readonly<OutboxConnection>): boolean {
    return (
      this.active &&
      this.connection === connection &&
      sameScope(connection, this.scope) &&
      connection.ready &&
      connection.capabilities.delegatedOrderFramesV1 === true &&
      connection.capabilities.delegatedOrderLedgerV1 === true
    );
  }

  private pastKeyWindow(intentId: string): boolean {
    return delegatedIntentTime(intentId) < this.options.clock.unix() - RETIREMENT_MARGIN_MS;
  }

  private expired(row: DelegatedIntent): boolean {
    if (row.clockEpoch !== this.options.clock.epoch) return true;
    const age = this.options.clock.now() - row.createdAt;
    return !Number.isFinite(age) || age < 0 || age >= this.maxAge(row);
  }

  private maxAge(row: DelegatedIntent): number {
    if (row.state === 'acknowledged') return DELEGATED_ACKNOWLEDGED_MAX_AGE_MS;
    return row.state === 'sending' ? DELEGATED_RECEIPT_MAX_AGE_MS : MAX_AGE_MS;
  }

  private async sendIntent(row: DelegatedReplayableIntent, connection: Readonly<OutboxConnection>): Promise<void> {
    if (
      !sameScope(row, connection) ||
      !(row.action ? this.actionCurrent(connection, row.action) : this.current(connection)) ||
      !this.replayable(row) ||
      this.sent.get(row.intentId) === connection
    )
      return;
    if (this.expired(row)) {
      this.expire(row);
      return;
    }
    // Write ahead of the physical handoff. On reload an ambiguous handoff is
    // unknown, even if saving a later acknowledgement or outcome failed.
    try {
      const sending = clone({
        ...row,
        state: 'sending' as const,
        notSentEvidence: undefined,
        noHandoffEvidence: undefined,
      });
      await this.options.storage.put(this.scope, sending);
      this.persistedIntents.set(row.intentId, sending);
    } catch {
      // The queued intent is already durable. Preserve successful enqueue and
      // its identity while waiting for storage to prepare the handoff.
      return;
    }
    if (
      !sameScope(row, connection) ||
      !(row.action ? this.actionCurrent(connection, row.action) : this.current(connection)) ||
      !this.replayable(row)
    )
      return;
    if (this.expired(row)) {
      this.expire(row);
      return;
    }
    const frame = this.frame(connection, row.action ? 'order.action' : 'order.submit', {
      ...(row.action ? { version: 1, action: row.action } : { params: row.params }),
      intentId: row.intentId,
      fingerprint: row.fingerprint,
      seq: row.seq,
      ageMs: this.options.clock.now() - row.createdAt,
    });
    if (utf8ToBytes(frame).length > DELEGATED_SUBMIT_MAX) {
      const proof = storedNoHandoffEvidence(row);
      if (proof) markDelegatedNotSent(row, proof);
      else unprovenNotSent(row);
      this.stopTimer(row.intentId);
      this.changed(row);
      this.arm(row);
      await this.persist(row);
      return;
    }
    if (this.expired(row)) {
      this.expire(row);
      return;
    }
    // Set in-flight before invoking the synchronous adapter: a reentrant
    // deadline/disconnect must already treat this handoff as ambiguous.
    let noHandoff = storedNoHandoffEvidence(row);
    delete row.notSentEvidence;
    delete row.noHandoffEvidence;
    row.state = 'sending';
    this.sent.set(row.intentId, connection);
    let handedOff = false;
    try {
      handedOff = connection.send(frame);
    } catch {
      // Failure after entering the adapter cannot prove that no bytes left.
      noHandoff = undefined;
    }
    if (handedOff !== true) {
      if (handedOff === false && noHandoff) {
        row.state = row.cancelPending ? 'canceled' : 'queued';
        row.cancelPending = false;
        if (row.state === 'queued')
          markDelegatedReplayable(row, { kind: 'noHandoff', source: 'adapter', handedOff: false });
      } else row.state = 'unknown';
      this.stopTimer(row.intentId);
    }
    this.changed(row);
    this.arm(row);
    if (handedOff !== true && this.expired(row)) this.expire(row);
    // Keep the write-ahead sending record on storage failure after handoff.
    await this.persist(row).catch(() => undefined);
  }

  private async sendCancellation(row: DelegatedIntent, connection: Readonly<OutboxConnection>): Promise<void> {
    if (
      !sameScope(row, connection) ||
      !(row.action ? this.actionCurrent(connection, row.action) : this.current(connection)) ||
      !row.cancelPending ||
      this.canceled.get(row.intentId) === connection
    )
      return;
    await this.persist(row);
    if (
      !sameScope(row, connection) ||
      !(row.action ? this.actionCurrent(connection, row.action) : this.current(connection)) ||
      !row.cancelPending
    )
      return;
    if (
      connection.send(
        this.frame(connection, row.action ? 'order.actionCancelQueued' : 'order.cancelQueued', {
          ...(row.action ? { version: 1 } : {}),
          intentId: row.intentId,
          seq: row.seq,
          fingerprint: row.fingerprint,
        }),
      )
    )
      this.canceled.set(row.intentId, connection);
  }

  private frame(connection: Readonly<OutboxConnection>, op: string, data: Record<string, unknown>): string {
    return JSON.stringify({
      t: op,
      d: { accountName: this.scope.accountName, instanceId: connection.instanceId, ...data },
    });
  }

  private arm(row: DelegatedIntent): void {
    if (!this.active) return;
    this.timers.get(row.intentId)?.();
    this.timers.delete(row.intentId);
    if (row.state === 'unknown') {
      if (row.retentionExpired) return;
      const delay = delegatedIntentTime(row.intentId) + UNKNOWN_RETENTION_MS - this.options.clock.unix();
      if (!Number.isFinite(delay)) return;
      if (delay <= 0) {
        this.expireUnknown(row);
        return;
      }
      this.timers.set(
        row.intentId,
        this.options.schedule(
          () => {
            if (!this.active || row.state !== 'unknown' || row.retentionExpired) return;
            this.timers.delete(row.intentId);
            this.arm(row);
          },
          Math.min(delay, UNKNOWN_RETENTION_MS),
        ),
      );
      return;
    }
    if (!['queued', 'sending', 'acknowledged'].includes(row.state)) return;
    this.timers.set(
      row.intentId,
      this.options.schedule(
        () => {
          if (!this.active || !['queued', 'sending', 'acknowledged'].includes(row.state)) return;
          this.timers.delete(row.intentId);
          if (this.expired(row)) this.expire(row);
          else this.arm(row);
        },
        Math.max(0, this.maxAge(row) - (this.options.clock.now() - row.createdAt)),
      ),
    );
  }

  private expireUnknown(row: DelegatedIntent): void {
    if (!this.active || row.state !== 'unknown' || row.retentionExpired) return;
    row.retentionExpired = true;
    row.cancelPending = false;
    this.stopTimer(row.intentId);
    this.changed(row);
    this.saveExpired(row);
  }

  private expire(row: DelegatedIntent): void {
    if (!this.active || !['queued', 'sending', 'acknowledged'].includes(row.state)) return;
    const proof = this.replayable(row) ? storedNoHandoffEvidence(row) : undefined;
    if (proof) markDelegatedNotSent(row, proof);
    else unprovenNotSent(row);
    row.cancelPending = false;
    this.stopTimer(row.intentId);
    this.changed(row);
    this.arm(row);
    this.saveExpired(row);
  }

  private saveExpired(row: DelegatedIntent): void {
    // Capture row/scope now; deferred persistence can never change its owner.
    void this.serial(async () => {
      if (!this.active) return;
      await this.persist(row);
      if (this.active) await this.compact();
    }).catch(() => {
      /* The in-memory state and write-ahead record still prevent a replay. */
    });
  }

  private stopTimer(id: string): void {
    this.timers.get(id)?.();
    this.timers.delete(id);
    this.sent.delete(id);
    this.canceled.delete(id);
  }
  private normalizeNotSent(row: DelegatedIntent): void {
    if (row.state === 'queued') {
      if (!this.replayable(row)) unprovenNotSent(row);
    } else if (row.state === 'refused') {
      unprovenNotSent(row);
    } else if (row.state === 'notSent') {
      const marked = row as DelegatedIntent & { readonly [delegatedNotSentBrand]?: true };
      if (marked[delegatedNotSentBrand] === true && storedNotSentEvidence(row)) delete row.noHandoffEvidence;
      else unprovenNotSent(row);
    } else {
      delete row.notSentEvidence;
      delete row.noHandoffEvidence;
      if (record(row.error) && row.error.outcome === 'notSent') row.error.outcome = 'unknown';
    }
    this.refreshCompleted(row);
  }
  private refreshCompleted(row: DelegatedIntent): void {
    if (this.intents.get(row.intentId) !== row) return;
    if (this.durable.has(row.intentId) && this.completed(row)) this.completedIntents.set(row.intentId, row);
    else this.completedIntents.delete(row.intentId);
  }
  private replayable(row: DelegatedIntent): row is DelegatedReplayableIntent {
    const marked = row as DelegatedIntent & { readonly [delegatedReplayBrand]?: true };
    return row.state === 'queued' && marked[delegatedReplayBrand] === true && !!storedNoHandoffEvidence(row);
  }
  private changed(row: DelegatedIntent): void {
    this.normalizeNotSent(row);
    this.durable.delete(row.intentId);
    this.completedIntents.delete(row.intentId);
    if (this.active) this.options.changed?.(clone(row));
  }
  private async persist(row: DelegatedIntent): Promise<void> {
    if (this.intents.get(row.intentId) !== row) return;
    this.normalizeNotSent(row);
    const saved = clone(row);
    await this.options.storage.put(this.scope, saved);
    this.persistedIntents.set(row.intentId, saved);
    // A synchronous deadline/cancellation can change memory during this await.
    if (JSON.stringify(saved) === JSON.stringify(row)) this.durable.add(row.intentId);
    else this.durable.delete(row.intentId);
    this.refreshCompleted(row);
  }
  private completed(row: DelegatedIntent): boolean {
    return (
      !row.cancelPending &&
      (row.retentionExpired === true ||
        row.state === 'applied' ||
        row.state === 'placed' ||
        row.state === 'refused' ||
        row.state === 'unsupported' ||
        row.state === 'notSent' ||
        row.state === 'canceled')
    );
  }
  private pendingCount(): number {
    this.pruneCompletedIntents();
    return this.intents.size - this.completedIntents.size;
  }
  private pruneCompletedIntents(): void {
    for (const [id, row] of this.completedIntents) {
      if (row.intentId !== id || this.intents.get(id) !== row || !this.durable.has(id) || !this.completed(row))
        this.completedIntents.delete(id);
    }
  }
  private removeIntent(row: DelegatedIntent): void {
    if (this.intents.get(row.intentId) !== row) return;
    this.stopTimer(row.intentId);
    // Drop the index first so it never outlives the live entry it credits.
    this.completedIntents.delete(row.intentId);
    this.intents.delete(row.intentId);
    this.durable.delete(row.intentId);
    this.persistedIntents.delete(row.intentId);
    this.outcomeSequences.delete(row.intentId);
  }
  private async compact(): Promise<void> {
    this.pruneCompletedIntents();
    if (this.completedIntents.size <= COMPLETED_HISTORY) return;
    // Legacy adapters cannot persist a replay fence, so their caller keys stay reserved.
    const completed = [...this.completedIntents.values()].filter((row) =>
      this.checkpointVersion === 2 ? this.pastKeyWindow(row.intentId) : !row.callerSuppliedIntentId,
    );
    const keep =
      this.checkpointVersion === 2
        ? Math.max(0, COMPLETED_HISTORY - (this.completedIntents.size - completed.length))
        : COMPLETED_HISTORY;
    if (completed.length <= keep) return;
    let insertionOrder: Map<string, number> | undefined;
    completed.sort((a, b) => {
      if (a.seq !== b.seq) return a.seq - b.seq;
      // Legacy rows may share a sequence: retain the original stable tie order.
      insertionOrder ??= new Map([...this.intents.keys()].map((id, index) => [id, index] as const));
      return insertionOrder.get(a.intentId)! - insertionOrder.get(b.intentId)!;
    });
    const retired = completed.slice(0, completed.length - keep);
    const floor =
      this.checkpointVersion === 2
        ? Math.max(this.retiredIntentBefore, ...retired.map((row) => delegatedIntentTime(row.intentId) + 1))
        : this.retiredIntentBefore;
    await this.options.storage.compact(this.scope, {
      ...(this.checkpointVersion === 2
        ? ({ version: 2, retiredIntentBefore: floor } as const)
        : ({ version: 1 } as const)),
      sequence: this.sequence,
      retiredIntentIds: retired.map((row) => row.intentId),
    });
    this.retiredIntentBefore = floor;
    for (const row of retired) this.removeIntent(row);
  }
  private serial<T>(operation: () => Promise<T>): Promise<T> {
    const next = this.work.then(operation);
    this.work = next.catch(() => undefined);
    return next;
  }
}

function record(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === 'object' && !Array.isArray(value);
}
