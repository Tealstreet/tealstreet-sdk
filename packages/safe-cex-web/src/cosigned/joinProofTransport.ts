import type { JoinProofResponse } from '@tealstreet/safe-cex/src/types';

export type JoinProofTarget = Readonly<{ accountName: string; exchangeName: string; instanceId: string }>;
export type PageJoinProofRequest = {
  op: 'join_proof_request';
  instanceId: string;
  data: string;
  joinProofToken: number;
  isCurrentJoinProof: () => boolean;
  sendJoinProofResponse: (response: JoinProofResponse) => void;
};
type JoinProofSigner = { signJoinProof(raw: string): Promise<JoinProofResponse> };

const record = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null;
const supportsJoinProof = (value: object): value is JoinProofSigner =>
  'signJoinProof' in value && typeof value.signJoinProof === 'function';

/** The engine's own refusals written for the user. Any other failure's text may hold account details. */
const SHOWN_CAUSES: readonly unknown[] = ['DEVICE_CLOCK', 'SIGNING_KEY_UNREADABLE'];
const shownReason = (error: unknown): string | undefined =>
  error instanceof Error && 'causeCode' in error && SHOWN_CAUSES.includes(error.causeCode) ? error.message : undefined;

export const joinProofResponse = (id: string, result: unknown): JoinProofResponse => {
  if (
    record(result) &&
    result.id === id &&
    record(result.joinProof) &&
    result.joinProof.version === 1 &&
    typeof result.joinProof.signature === 'string' &&
    result.joinProof.signature.length <= 256
  ) {
    return { id, joinProof: { version: 1, signature: result.joinProof.signature } };
  }
  return {
    id,
    error:
      record(result) && result.error === 'Join proof unavailable' ? 'Join proof unavailable' : 'Join proof refused',
  };
};

// Out::envelope fixes this outer shape. Preserve the inner bytes so the SDK's
// strict raw codec still sees duplicate, mixed and unknown fields.
export const joinProofRequestJson = (frame: string): string | undefined => {
  const prefix = '{"t":"sign-req","d":';
  return frame.startsWith(prefix) && frame.endsWith('}') ? frame.slice(prefix.length, -1) : undefined;
};

export const readJoinProofId = (raw: string, target: JoinProofTarget): string | undefined => {
  try {
    const request: unknown = JSON.parse(raw);
    if (
      !record(request) ||
      request.type !== 'join-proof' ||
      request.accountName !== target.accountName ||
      request.exchangeName !== target.exchangeName ||
      request.instanceId !== target.instanceId ||
      typeof request.id !== 'string' ||
      !request.id ||
      request.id.length > 128
    )
      return undefined;
    return request.id;
  } catch {
    return undefined;
  }
};

/**
 * All authority is captured by the caller; neither engine nor socket is looked up after a deferral.
 * `onRefused` hears a reason to show in place of the server's `unverified` text, which cannot know it.
 */
export async function respondToJoinProof(
  raw: string,
  target: JoinProofTarget,
  signer: object | Promise<object>,
  isCurrent: () => boolean,
  send: (response: JoinProofResponse) => void,
  onRefused?: (message: string) => void,
): Promise<void> {
  if (!isCurrent()) return;
  const id = readJoinProofId(raw, target);
  if (!id) return;
  try {
    const engine = await signer;
    if (!isCurrent()) return;
    if (!supportsJoinProof(engine)) {
      send({ id, error: 'Join proof unavailable' });
      return;
    }
    const result = await engine.signJoinProof(raw);
    if (!isCurrent()) return;
    send(joinProofResponse(id, result));
  } catch (error) {
    if (!isCurrent()) return;
    const reason = shownReason(error);
    if (reason) onRefused?.(reason);
    send({ id, error: 'Join proof refused' });
  }
}
