import { readFileSync } from 'node:fs';
import path from 'node:path';
import { afterEach, expect, it, vi } from 'vitest';

import { RustEngineExchange } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';

const accounts: RustEngineExchange[] = [];
afterEach(() => accounts.splice(0).forEach((exchange) => exchange.dispose()));

const receive = (listen: boolean, fields: object = {}, code = 'order.partially_filled') => {
  const exchange = new RustEngineExchange('hyperliquid', { key: '', secret: '', publicDataOnly: true }, new FrameStore());
  accounts.push(exchange);
  const warning = vi.fn();
  if (listen) exchange.on('warning', warning);
  const log = vi.spyOn(exchange, 'log').mockImplementation(() => {});
  (exchange as any).receiveEvent({
    code,
    level: 'warn',
    message: 'Only 1 of 2 was filled.',
    fields,
  });
  return { warning, log };
};

// TEAL-1057: hosts show 'warning' to the user, while a warning log reaches only the console.
it('shows a partial market fill as a user warning', () => {
  const { warning, log } = receive(true);
  expect(warning).toHaveBeenCalledExactlyOnceWith('Only 1 of 2 was filled.');
  expect(log).not.toHaveBeenCalled();
});

const partialFill = { orderId: '1', symbol: 'BTC-PERP', side: 'sell', amount: 2, filled: 1 };

it('gives the numbers of a partial fill beside the unchanged text', () => {
  const { warning } = receive(true, partialFill);
  expect(warning).toHaveBeenCalledExactlyOnceWith('Only 1 of 2 was filled.', partialFill);
});

it.each(Object.keys(partialFill))('sends the text alone when the engine gives no %s', (missing) => {
  const { warning } = receive(true, { ...partialFill, [missing]: undefined });
  expect(warning).toHaveBeenCalledExactlyOnceWith('Only 1 of 2 was filled.');
});

it('shows a filled part that nothing covers yet, as text alone', () => {
  const { warning, log } = receive(true, { orderId: '1', symbol: 'APEXUSDT' }, 'order.part_unprotected');
  expect(warning).toHaveBeenCalledExactlyOnceWith('Only 1 of 2 was filled.');
  expect(log).not.toHaveBeenCalled();
});

it('logs it when the host has no warning listener', () => {
  expect(receive(false).log).toHaveBeenCalledOnce();
});

it('shows a resting stop that is too small as a user warning, text alone', () => {
  const small = [{ orderId: '1', symbol: 'BTC-PERP', worth: 3.2 }, 'order.stop_too_small'] as const;
  const { warning, log } = receive(true, ...small);
  expect(warning).toHaveBeenCalledExactlyOnceWith('Only 1 of 2 was filled.');
  expect(log).not.toHaveBeenCalled();
  expect(receive(false, ...small).log).toHaveBeenCalledOnce();
});

it.each([
  'order.without_stop',
  'order.stop_cancelled_on_firing',
  'order.stop_without_position',
  'order.entry_stop',
  'account.updates_missing',
])('shows %s as a user warning, text alone', (code) => {
  const { warning, log } = receive(true, { since: 1 }, code);
  expect(warning).toHaveBeenCalledExactlyOnceWith('Only 1 of 2 was filled.');
  expect(log).not.toHaveBeenCalled();
});

it('shows exactly the warnings the engine lists', () => {
  const codes = readFileSync(path.resolve(__dirname, '../../../../../sdk-rs/engine/src/log.rs'), 'utf8');
  const list = /SHOWN: \[&str; \d+\] = \[([^\]]*)\]/.exec(codes)![1]!;
  const shown = [...list.matchAll(/\w+/g)].map(([name]) => new RegExp(`${name}: &str = "([^"]+)"`).exec(codes)![1]!);
  expect(shown).toHaveLength(7);
  for (const code of shown) expect(receive(true, {}, code).warning, code).toHaveBeenCalledOnce();
});
