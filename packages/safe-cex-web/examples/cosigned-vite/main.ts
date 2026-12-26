import type { BaseExchange } from '@tealstreet/safe-cex/src/exchanges/base';

import { createCosignedClient, type CosignedClient } from '@tealstreet/safe-cex-web/src/cosigned/cosignedClient';
import { OrderSide, OrderType } from '@tealstreet/safe-cex/src/types';

const element = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const connectForm = element<HTMLFormElement>('connect');
const orderForm = element<HTMLFormElement>('order');
const account = element('account');
const show = (text: string) => {
  element('status').textContent = text;
};
const messageOf = (error: unknown) => (error instanceof Error ? error.message : String(error));

let client: CosignedClient | undefined;
let exchange: BaseExchange | undefined;

function allowOrders(allowed: boolean) {
  for (const button of orderForm.querySelectorAll('button')) button.disabled = !allowed;
}

connectForm.addEventListener('submit', async (event) => {
  event.preventDefault();
  const field = Object.fromEntries(new FormData(connectForm)) as Record<string, string>;
  client?.close();
  exchange = undefined;
  allowOrders(false);
  show('Connecting…');
  try {
    client = createCosignedClient({
      url: field.url,
      getToken: () => field.token,
      onConnection: (connected) => show(connected ? 'Connected' : 'Reconnecting…'),
      onSignIssue: ({ reason }) => show(`A signing request had a problem: ${reason}`),
    });
    const added = await client.addAccount({
      accountName: 'Example',
      exchangeName: 'bybit',
      options: { key: field.key, secret: field.secret },
    });
    added.exchange.on('error', (message: string) => show(message));
    const { store } = added.exchange;
    store.subscribe(() => {
      const { balance, positions, orders } = store;
      account.textContent = JSON.stringify({ balance, positions, orders }, null, 2);
    });
    await added.ready;
    exchange = added.exchange;
    allowOrders(true);
    show('Ready: the server streams this account and this page signs for it');
  } catch (error) {
    show(messageOf(error));
  }
});

orderForm.addEventListener('submit', async (event) => {
  event.preventDefault();
  if (!exchange) return;
  const field = new FormData(orderForm, event.submitter);
  try {
    const ids = await exchange.placeOrder({
      symbol: String(field.get('symbol')),
      side: field.get('side') === 'buy' ? OrderSide.Buy : OrderSide.Sell,
      type: OrderType.Limit,
      amount: Number(field.get('amount')),
      price: Number(field.get('price')),
      reduceOnly: false,
    });
    show(`Order placed: ${ids.join(', ')}`);
  } catch (error) {
    show(messageOf(error));
  }
});
