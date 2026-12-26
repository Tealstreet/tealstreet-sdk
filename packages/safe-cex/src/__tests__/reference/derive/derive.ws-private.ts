import type { DeriveWireOrder, DeriveWireTrade } from './derive.account';
import type { DeriveExchange } from './derive.exchange';

import { BaseWebSocket } from '../../../exchanges/base.ws';
import { signLogin } from './derive.account';
import { ownerWallet } from './derive.api';
import { DERIVE_MAINNET_WS_URL, DERIVE_TESTNET_WS_URL } from './derive.types';

const HEARTBEAT_MS = 30_000;

// The private socket logs in with a signed `public/login` (id "login"), then
// subscribes the subaccount's channels in one frame, sorted as the Rust feed.
export class DerivePrivateWebSocket extends BaseWebSocket<DeriveExchange> {
  private heartbeat?: ReturnType<typeof setTimeout>;
  private nextId = 1;

  connectAndSubscribe = () => {
    if (this.isDisposed) return;
    const socket = this.createWebsocket(this.parent.options.testnet ? DERIVE_TESTNET_WS_URL : DERIVE_MAINNET_WS_URL);
    this.ws = socket;
    socket.addEventListener('open', () => {
      if (this.ws === socket) void this.opened(socket);
    });
    socket.addEventListener('message', (event: MessageEvent) => {
      if (this.ws === socket) this.onMessage(event);
    });
    socket.addEventListener('close', (event: unknown) => {
      if (this.ws !== socket) return;
      this.stopHeartbeat();
      this.onClose(event);
    });
  };

  private opened = async (socket: NonNullable<BaseWebSocket<DeriveExchange>['ws']>) => {
    if (this.isDisposed) return;
    this.nextId = 1;
    this.trackLastReceived();
    const { timestamp, signature } = await signLogin(this.parent.options.secret ?? '');
    if (this.ws !== socket || !this.isConnected) return;
    socket.send(
      JSON.stringify({
        id: 'login',
        method: 'public/login',
        params: { wallet: ownerWallet(this.parent.options.applicationId), timestamp, signature },
      }),
    );
    this.startHeartbeat();
  };

  private stopHeartbeat() {
    if (this.heartbeat) clearTimeout(this.heartbeat);
    this.heartbeat = undefined;
  }
  private startHeartbeat() {
    this.stopHeartbeat();
    this.heartbeat = setTimeout(() => {
      if (this.isDisposed || !this.isConnected) return;
      this.ping();
      this.startHeartbeat();
    }, HEARTBEAT_MS);
  }
  ping = () => {
    if (this.isConnected) this.ws?.send('ping');
  };

  onMessage = (event: MessageEvent) => {
    if (this.isDisposed) return;
    this.trackLastReceived();
    const text = String(event.data);
    if (text === 'pong') return;
    try {
      const frame = JSON.parse(text);
      if (frame.id === 'login') {
        if (frame.error) {
          this.parent.emitAndLogError(`Derive login refused: ${frame.error.message}`);
          return;
        }
        const id = this.parent.account.subaccountId;
        const channels = ['balances', 'orders', 'trades'].map((channel) => `${id}.${channel}`);
        this.ws?.send(JSON.stringify({ id: this.nextId++, method: 'subscribe', params: { channels } }));
        void this.parent.account.snapshot();
        return;
      }
      if (frame.error) {
        this.parent.emitAndLogError(`Derive private subscription rejected: ${frame.error.message}`);
        return;
      }
      if (frame.method !== 'subscription') return;
      const { channel, data } = frame.params as { channel: string; data: unknown };
      const prefix = `${this.parent.account.subaccountId}.`;
      if (!channel.startsWith(prefix)) return;
      const name = channel.slice(prefix.length);
      if (name === 'orders') this.parent.account.onOrders(data as DeriveWireOrder[]);
      else if (name === 'trades') this.parent.account.onTrades(data as DeriveWireTrade[]);
      else if (name === 'balances') this.parent.account.onPositionsChanged();
    } catch (error) {
      this.parent.emitAndLogError(String(error));
    }
  };

  dispose() {
    this.stopHeartbeat();
    super.dispose();
  }
}
