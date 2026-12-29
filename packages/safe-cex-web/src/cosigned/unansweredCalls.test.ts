import { expect, it, vi } from 'vitest';

import { createUnansweredCalls } from './unansweredCalls';

it('fails each call once, even when the first failure makes the caller look again', () => {
  const calls = createUnansweredCalls<string>();
  const reply = vi.fn(() => calls.connectionReplaced());
  for (const requestId of ['q1', 'q2'])
    calls.sent('callMethod', { requestId, method: 'fetchHistoricalOrders' }, 'old', reply);
  calls.connectionReplaced();
  expect(reply.mock.calls.map(([, data]: any[]) => data.requestId).sort()).toEqual(['q1', 'q2']);
});
