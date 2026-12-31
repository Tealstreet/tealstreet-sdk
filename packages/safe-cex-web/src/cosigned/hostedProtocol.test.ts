import { describe, expect, it, vi } from 'vitest';

import { answerEcho, appendQueryParam, notSentReply, readSessionFrame, withResumeParams } from './hostedProtocol';

describe('the resume handshake', () => {
  it('always asks to be parked, and names the old session only when there is one', () => {
    const url = appendQueryParam('wss://host/account?a=1', 'proxyToken', 'a b');
    expect(new URL(withResumeParams(url, null)).search).toBe('?a=1&proxyToken=a+b&resumable=1');
    expect(new URL(withResumeParams(url, 'r1')).searchParams.get('resume')).toBe('r1');
  });

  it('reads a session frame field by field and survives one it cannot parse', () => {
    expect(readSessionFrame('{"t":"session","d":{"resumeId":"r","resumeProof":"p","delegatedResume":["A"]}}')).toEqual({
      resumeId: 'r',
      resumeProof: 'p',
      delegatedResume: ['A'],
    });
    expect(readSessionFrame('{"t":"session","d":{"resumeId":7}}')).toEqual({ resumeProof: null, delegatedResume: [] });
    expect(readSessionFrame('{"t":"session",')).toBeUndefined();
  });
});

it('answers an echo with its own id and nothing else', () => {
  const send = vi.fn();
  expect(answerEcho('{"t":"echo","d":{"id":4}}', send)).toBe(true);
  expect(send).toHaveBeenCalledExactlyOnceWith({ t: 'echo-res', d: { id: 4 } });
  expect(answerEcho('{"t":"echo"', send)).toBe(true);
  expect(answerEcho('{"t":"echo-res","d":{"id":4}}', send)).toBe(false);
  expect(send).toHaveBeenCalledOnce();
});

it('settles every command that has a waiting caller as not sent', () => {
  expect(notSentReply('callMethod', { requestId: 'q' }, 'i', 'why')).toEqual({
    op: 'callMethod:done',
    instanceId: 'i',
    data: {
      requestId: 'q',
      success: false,
      result: { name: 'EngineUnavailableError', message: 'why', outcome: 'notSent' },
    },
  });
  expect(notSentReply('updatePositions', { requestId: 'q' }, 'i', 'why')?.data).toEqual({
    requestId: 'q',
    success: false,
    reason: 'why',
  });
  expect(notSentReply('exec', { reqId: 'e' }, 'i', 'why')?.data).toMatchObject({ reqId: 'e', outcome: 'notSent' });
  expect(notSentReply('twap:stop', {}, 'i', 'why')).toBeUndefined();
});
