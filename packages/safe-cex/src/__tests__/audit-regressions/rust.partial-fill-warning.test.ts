import { afterEach, expect, it, vi } from 'vitest';

import { RustEngineExchange } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';

const accounts: RustEngineExchange[] = [];
afterEach(() => accounts.splice(0).forEach((exchange) => exchange.dispose()));

const receive = (listen: boolean) => {
  const exchange = new RustEngineExchange('hyperliquid', { key: '', secret: '', publicDataOnly: true }, new FrameStore());
  accounts.push(exchange);
  const warning = vi.fn();
  if (listen) exchange.on('warning', warning);
  const log = vi.spyOn(exchange, 'log').mockImplementation(() => {});
  (exchange as any).receiveEvent({
    code: 'order.partially_filled',
    level: 'warn',
    message: 'Only 1 of 2 was filled.',
    fields: {},
  });
  return { warning, log };
};

// TEAL-1057: hosts show 'warning' to the user, while a warning log reaches only the console.
it('shows a partial market fill as a user warning', () => {
  const { warning, log } = receive(true);
  expect(warning).toHaveBeenCalledExactlyOnceWith('Only 1 of 2 was filled.');
  expect(log).not.toHaveBeenCalled();
});

it('logs it when the host has no warning listener', () => {
  expect(receive(false).log).toHaveBeenCalledOnce();
});
