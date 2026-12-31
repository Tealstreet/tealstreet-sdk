// @vitest-environment node
import { describe, expect, it, vi } from 'vitest';

import { parseHostedFrame } from './hostedFrameParse';

describe('parseHostedFrame', () => {
  it('parses each envelope once and returns the same object to every reader', () => {
    const parse = vi.spyOn(JSON, 'parse');
    const envelope = { frame: JSON.stringify({ t: 'msg', d: { op: 'frame', accountName: 'a' } }) };
    const first = parseHostedFrame(envelope);
    expect(parseHostedFrame(envelope)).toBe(first);
    expect(first).toEqual({ t: 'msg', d: { op: 'frame', accountName: 'a' } });
    expect(parse).toHaveBeenCalledTimes(1);
    // A different envelope carrying an equal string is its own delivery.
    expect(parseHostedFrame({ frame: envelope.frame })).not.toBe(first);
    parse.mockRestore();
  });

  it('rethrows the original parse error on every call', () => {
    const envelope = { frame: '{not json' };
    let original: unknown;
    try {
      parseHostedFrame(envelope);
    } catch (error) {
      original = error;
    }
    expect(original).toBeInstanceOf(SyntaxError);
    expect(() => parseHostedFrame(envelope)).toThrow(original as Error);
  });
});
