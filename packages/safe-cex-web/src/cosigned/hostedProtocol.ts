/** The hosted account socket's envelopes, shared by every client that owns one. */

/** A client that opens with `resumable=1` has its accounts parked, not disposed, when the link drops. */
export function withResumeParams(url: string, previousResumeId: string | null): string {
  const resumable = appendQueryParam(url, 'resumable', '1');
  return previousResumeId ? appendQueryParam(resumable, 'resume', previousResumeId) : resumable;
}

export function appendQueryParam(url: string, key: string, value: string): string {
  const parsed = new URL(url);
  parsed.searchParams.set(key, value);
  return parsed.toString();
}

// The server emits every envelope as `{t, d}` with `t` first, so a prefix test is exact.

/** Carries the server's account list, which drives re-init reconciliation. */
export const PONG_FRAME_PREFIX = '{"t":"pong"';

/** Sent once on open by a server that parks sessions: carries this socket's resume id. */
export const SESSION_FRAME_PREFIX = '{"t":"session"';

/**
 * The latency control: it measures a data frame's round trip, so answer it first and
 * synchronously, with no await or other work in between.
 */
const ECHO_FRAME_PREFIX = '{"t":"echo"';

/** The server is moving its clients elsewhere: the session is released, not parked. */
export const DRAINING_CLOSE_CODE = 4100;

/** The server does not accept this socket's access token, or it has run out. */
export const TOKEN_REFUSED_CLOSE_CODE = 1008;

export const PING_INTERVAL_MS = 5_000;
// Any inbound frame counts as life and the server echoes every 2s, so this much
// total silence is a dead socket, not TCP retransmit backoff on a bad link,
// which a 15s budget mistook for one. Kept under the server's 30s idle timeout.
export const PONG_TIMEOUT_MS = 25_000;

/** Answers an echo frame; true when `raw` was one. */
export function answerEcho(raw: string, send: (message: object) => void): boolean {
  if (!raw.startsWith(ECHO_FRAME_PREFIX)) return false;
  try {
    const echo = JSON.parse(raw) as { d?: { id?: number } };
    send({ t: 'echo-res', d: { id: echo.d?.id } });
  } catch {
    // A measurement must never take the socket down.
  }
  return true;
}

export type HostedSession = { resumeId?: string; resumeProof: string | null; delegatedResume: unknown[] };

/** A session frame's fields; undefined when it does not parse, and the next reconnect simply rebuilds. */
export function readSessionFrame(raw: string): HostedSession | undefined {
  try {
    const { d } = JSON.parse(raw) as {
      d?: { resumeId?: unknown; resumeProof?: unknown; delegatedResume?: unknown };
    };
    return {
      ...(typeof d?.resumeId === 'string' ? { resumeId: d.resumeId } : {}),
      resumeProof: typeof d?.resumeProof === 'string' ? d.resumeProof : null,
      delegatedResume: Array.isArray(d?.delegatedResume) ? d.delegatedResume : [],
    };
  } catch {
    return undefined;
  }
}

/** The reply an RPC caller gets for a command that never left the browser; undefined for a fire-and-forget op. */
export function notSentReply(
  op: string,
  data: unknown,
  instanceId: string | undefined,
  reason: string,
): { op: string; instanceId: string | undefined; data: Record<string, unknown> } | undefined {
  const fields = (typeof data === 'object' && data !== null ? data : {}) as Record<string, unknown>;
  if (op === 'callMethod')
    return {
      op: 'callMethod:done',
      instanceId,
      data: {
        requestId: fields.requestId,
        success: false,
        result: { name: 'EngineUnavailableError', message: reason, outcome: 'notSent' },
      },
    };
  if (op === 'updatePositions')
    return { op: 'updatePositions:done', instanceId, data: { requestId: fields.requestId, success: false, reason } };
  if (op === 'exec')
    return {
      op: 'exec-result',
      instanceId,
      data: { reqId: fields.reqId, handled: true, success: false, error: reason, outcome: 'notSent' },
    };
  return undefined;
}
