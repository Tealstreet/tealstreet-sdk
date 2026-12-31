import type { BitrueExchange } from './bitrue.exchange';

import { nanoid } from 'nanoid';

import { jsonParse } from '@tealstreet/json-parse/src/jsonParse';
import { BaseWebSocket } from '../../../exchanges/base.ws';
import { readBlob } from '../../../utils/readBlob';
import { BASE_WS_URL } from './bitrue.types';

const READ_TIMEOUT_MS = 5_000;
const IDLE_CLOSE_MS = 30_000;
const MAX_WAITING = 32;

/** `endIdx` is in seconds and must be a number: Bitrue drops the connection on a string. */
type HistoryParams = { endIdx?: number; pageSize?: number };
type Read = {
  params: HistoryParams;
  resolve: (reply: Record<string, any>) => void;
  reject: (error: Error) => void;
  timer: ReturnType<typeof setTimeout>;
};

/**
 * Candle history, as `sdk-rs/venues/bitrue/src/reads.rs` reads it: one connection of its own for every
 * request, opened by the first and closed once idle. Replies name only their channel, so each channel
 * has one request out at a time.
 */
export class BitrueHistoryWebsocket extends BaseWebSocket<BitrueExchange> {
  private queues = new Map<string, Read[]>();
  private idleTimer: ReturnType<typeof setTimeout> | undefined;
  private isOpen = false;

  request = (channel: string, params: HistoryParams) =>
    new Promise<Record<string, any>>((resolve, reject) => {
      const waiting = [...this.queues.values()].reduce((sum, queue) => sum + queue.length, 0);
      if (this.isDisposed || waiting >= MAX_WAITING) {
        reject(new Error('Too many Bitrue history requests are waiting'));
        return;
      }
      clearTimeout(this.idleTimer);
      const timer = setTimeout(
        () =>
          this.fail(
            this.isOpen
              ? 'Bitrue did not answer the history request within 5 seconds'
              : 'The Bitrue history connection did not open within 5 seconds',
          ),
        READ_TIMEOUT_MS,
      );
      const queue = [...(this.queues.get(channel) ?? []), { params, resolve, reject, timer }];
      this.queues.set(channel, queue);
      if (!this.ws) this.open();
      else if (this.isOpen && queue.length === 1) this.sendFirst(channel);
    });

  dispose() {
    this.fail('Bitrue was disposed');
  }

  private open() {
    const ws = this.createWebsocket(BASE_WS_URL.public + '?requestId=' + nanoid());
    this.ws = ws;
    ws.addEventListener('open', () => {
      if (this.ws !== ws) return;
      this.isOpen = true;
      for (const channel of this.queues.keys()) this.sendFirst(channel);
    });
    ws.addEventListener('close', () => {
      if (this.ws === ws) this.fail('Bitrue closed the history connection before answering');
    });
    ws.addEventListener('message', async ({ data }: MessageEvent) => {
      const json = jsonParse(data instanceof Blob ? await readBlob(data) : data);
      if (this.ws !== ws || !json) return;
      if (json.ping !== undefined || json.event === 'ping') {
        ws.send('pong');
        if (json.ping !== undefined) ws.send(JSON.stringify({ pong: json.ping }));
      } else if (json.event_rep === 'rep') {
        this.reply(json);
      }
    });
  }

  private sendFirst(channel: string) {
    const params = this.queues.get(channel)?.[0]?.params;
    if (params) this.ws?.send(JSON.stringify({ event: 'req', params: { channel, cb_id: nanoid(), ...params } }));
  }

  private reply(json: Record<string, any>) {
    const [read, ...rest] = this.queues.get(json.channel) ?? [];
    if (!read) return;
    clearTimeout(read.timer);
    if (rest.length) this.queues.set(json.channel, rest);
    else this.queues.delete(json.channel);
    read.resolve(json);
    if (this.queues.size) this.sendFirst(json.channel);
    else this.idleTimer = setTimeout(() => this.fail('Bitrue history is idle'), IDLE_CLOSE_MS);
  }

  /** Closes the connection and fails what still waits: a late reply would pass for its channel's next one. */
  private fail(reason: string) {
    clearTimeout(this.idleTimer);
    const reads = [...this.queues.values()].flat();
    this.queues.clear();
    const ws = this.ws;
    this.ws = undefined;
    this.isOpen = false;
    ws?.close();
    for (const { timer, reject } of reads) {
      clearTimeout(timer);
      reject(new Error(reason));
    }
  }
}
