import { afterEach, describe, expect, it, vi } from 'vitest';

import { WatchMessages } from './watch-messages';

afterEach(() => vi.useRealTimers());

describe('watch messages', () => {
  it('keeps earlier messages after more than five arrivals and ten seconds', () => {
    vi.useFakeTimers();
    const messages = new WatchMessages();
    for (let i = 1; i <= 12; i++) messages.add('info', `event ${i}`);
    vi.advanceTimersByTime(20000);
    const frame = messages.format();
    expect(frame).toContain('event 1\n');
    expect(frame).toContain('event 12\n');
    expect(messages.format()).toBe(frame);
  });

  it('returns the whole transcript once when leaving a watch', () => {
    const messages = new WatchMessages();
    messages.add('fill', 'Bought BTC');
    messages.add('error', 'order refused');
    expect(messages.drain()).toContain('Bought BTC');
    expect(messages.drain()).toBe('');
    expect(messages.format()).toBe('');
  });

  it('discards the previous login transcript', () => {
    const messages = new WatchMessages();
    messages.add('warning', 'old owner');
    messages.clear();
    expect(messages.drain()).toBe('');
  });

});
