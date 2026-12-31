/**
 * Calls the server has been sent and not yet answered. An answer comes back only on the connection that
 * carried the call: the server drops the ones it still owes when that socket ends (`Session::close` in
 * `sdk-rs/hosts/server`), also when another takes the session over. The caller is then told at once.
 * Except a nuke (`FOLLOW_ACCOUNT`), which the server answers on whichever connection holds the account. A
 * refusal while the account still loads, or an answer while no connection holds it, never reaches the next
 * connection: that call ends as unknown at the engine's own limit.
 */
import { WORKER_WRITE_METHODS } from '@tealstreet/safe-cex/src/exchanges/base';

/** Calls whose answer comes back on the connection they were sent on. */
const ANSWERED_OPS: ReadonlySet<string> = new Set(['callMethod', 'updatePositions']);
/** `Plan::Nuke` in the server's `methods.rs`: `Account::notify` sends the answer to the current holder. */
const FOLLOW_ACCOUNT: ReadonlySet<string> = new Set(['nuke', 'nukePositions', 'nukeOrders', 'stopAccountAlgos']);
const LOOKUP = 'findOrderByClientOrderId';
/** A bot waits for this one with an order whose fate it does not know. */
const LOOKUP_ANSWER_MS = 30_000;

interface Call<Connection> {
  op: string;
  method: string;
  sentAt: number;
  connection: Connection;
  reply(op: string, data: object): void;
}

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null;

export function createUnansweredCalls<Connection>() {
  const calls = new Map<unknown, Call<Connection>>();

  function fail(requestId: unknown, call: Call<Connection>, cause: string, code: string): void {
    // A listener told of an earlier failure may have settled this one meanwhile.
    if (calls.get(requestId) !== call) return;
    calls.delete(requestId);
    const { op, method, reply } = call;
    const isWrite = op === 'callMethod' && WORKER_WRITE_METHODS.has(method);
    let advice = 'Ask again.';
    if (isWrite) advice = 'It may have been carried out: check before you try again.';
    else if (method === LOOKUP) advice = 'This does not mean that the order was not found. Ask again.';
    const message = `${method} got no answer: ${cause}. ${advice}`;
    const kind = code === 'COMMAND_TIMEOUT' ? 'timeout' : 'network';
    const result = { message, code, kind, command: method, ...(isWrite ? { outcome: 'unknown' } : {}) };
    reply(`${op}:done`, { requestId, success: false, ...(op === 'callMethod' ? { result } : { reason: message }) });
  }

  return {
    /** Call once `op` was sent. `reply` hands an event to the exchange that waits for it. */
    sent(op: string, data: unknown, connection: Connection, reply: Call<Connection>['reply']): void {
      if (!ANSWERED_OPS.has(op) || !isRecord(data)) return;
      const method = op === 'callMethod' ? String(data.method) : op;
      calls.set(data.requestId, { op, method, sentAt: performance.now(), connection, reply });
    },
    answered(data: unknown): void {
      if (isRecord(data)) calls.delete(data.requestId);
    },
    /** Whether one sent in the last `ms` still waits. */
    hasSince(ms: number): boolean {
      const now = performance.now();
      return [...calls.values()].some(({ sentAt }) => now - sentAt < ms);
    },
    /** Every connection but `current` is gone, and with it the answers it owed. `current` holds its accounts. */
    connectionReplaced(current?: Connection): void {
      for (const [id, call] of [...calls]) {
        if (call.connection === current) continue;
        if (current !== undefined && call.op === 'callMethod' && FOLLOW_ACCOUNT.has(call.method))
          call.connection = current;
        else fail(id, call, 'the connection to the exchange server was replaced', 'CONNECTION_LOST');
      }
    },
    /** Call often: a lookup has a time limit of its own, on a connection that works. */
    checkLimits(): void {
      const now = performance.now();
      for (const [id, call] of [...calls])
        if (call.method === LOOKUP && now - call.sentAt >= LOOKUP_ANSWER_MS)
          fail(id, call, `the exchange server took over ${LOOKUP_ANSWER_MS / 1000} seconds`, 'COMMAND_TIMEOUT');
    },
  };
}
