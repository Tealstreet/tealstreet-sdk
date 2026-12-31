import { describe, expect, it } from 'vitest';
import { CommandTimeoutError, type CommandTimeoutEvidence } from '@tealstreet/safe-cex-wasm/host';
import { classifiedError, deserializeCommandError, exchangeErrorTags, serializeCommandError } from './commandOutcome';

// TEALSTREET-NEXT-ES4: a timed-out write must say what it reached, without changing its outcome.
const evidence = (): CommandTimeoutEvidence => ({ stage: 'accepted', ownedSent: false, unattributedSend: true, socketSend: false });
const identity = { op: 'cancelOrders', receiptKey: 'session:2', commandId: 2, orderIdentities: [] };

describe('host command timeout evidence', () => {
  it('survives the real host error, the SDK worker clone and classification into Sentry tags', () => {
    const original = new CommandTimeoutError(120_000, identity, evidence());
    const restored = deserializeCommandError(structuredClone(serializeCommandError(original)));
    expect(restored.timeoutEvidence).toEqual(evidence());
    expect(restored.outcome).toBe('unknown');
    expect(classifiedError(restored)).toMatchObject({ outcome: 'unknown', command: 'cancelOrders', timeoutEvidence: evidence() });
    expect(exchangeErrorTags(classifiedError(original))).toEqual({
      error_command: 'cancelOrders',
      error_outcome: 'unknown',
      timeout_stage: 'accepted',
      timeout_owned_sent: 'false',
      timeout_unattributed_send: 'true',
      timeout_socket_send: 'false',
    });
  });

  it('tags the worker path, which reads the error itself', () => {
    const tags = exchangeErrorTags(new CommandTimeoutError(120_000, identity, { ...evidence(), stage: 'sent', ownedSent: true }));
    expect(tags).toMatchObject({ timeout_stage: 'sent', timeout_owned_sent: 'true' });
  });

  it('copies no URL, body, identifier or extra property, and survives a hostile getter', () => {
    const error = Object.assign(new Error('fixture'), {
      code: 'COMMAND_TIMEOUT',
      timeoutEvidence: { ...evidence(), url: 'https://venue.test/orders?key=PRIVATE', body: '{"secret":"PRIVATE"}' },
    });
    expect(serializeCommandError(error).timeoutEvidence).toBeUndefined();
    const clean = Object.assign(new Error('fixture'), { code: 'COMMAND_TIMEOUT', timeoutEvidence: evidence(), request: { key: 'PRIVATE' } });
    expect(JSON.stringify(serializeCommandError(clean))).not.toMatch(/PRIVATE/);
    Object.defineProperty(clean, 'timeoutEvidence', { get() { throw new Error('unreadable'); } });
    expect(serializeCommandError(clean).timeoutEvidence).toBeUndefined();
    expect(exchangeErrorTags(clean)).toEqual({});
  });

  it('is carried only by a host command timeout', () => {
    expect(serializeCommandError({ message: 'closed', code: 'ENGINE_DISPOSED', timeoutEvidence: evidence() }).timeoutEvidence).toBeUndefined();
    expect(classifiedError({ outcome: 'unknown', code: 'ENGINE_DISPOSED', timeoutEvidence: evidence() })?.timeoutEvidence).toBeUndefined();
    expect(exchangeErrorTags({ outcome: 'unknown', timeoutEvidence: { ...evidence(), stage: 'reply' } })).toEqual({ error_outcome: 'unknown' });
    expect(new CommandTimeoutError(120_000, identity).timeoutEvidence).toBeUndefined();
  });
});
