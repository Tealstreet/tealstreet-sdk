import type { BitrueExchange } from './bitrue.exchange';

import { nanoid } from 'nanoid';

import { jsonParse } from '@tealstreet/json-parse/src/jsonParse';
import { BaseWebSocket } from '../../../exchanges/base.ws';
import { readBlob } from '../../../utils/readBlob';
import { BASE_WS_URL } from './bitrue.types';

/** How long Bitrue has to answer a request, from when it was sent. */
const ANSWER_TIMEOUT_MS = 5_000;
/** How long a read may wait to be sent: for the connection, or behind others on its channel. */
const WAIT_LIMIT_MS = 30_000;
const CONNECT_TIMEOUT_MS = 5_000;
const IDLE_CLOSE_MS = 30_000;
const MAX_READS = 32;
const REDIAL_MS = 1_000;
const REDIAL_CAP_MS = 10_000;
/** A connection up this long starts the redial delay over. */
const STABLE_MS = 30_000;

/** `endIdx` is in seconds and must be a number: Bitrue drops the connection on a string. */
type HistoryParams = { endIdx?: number; pageSize?: number };
type Timer = ReturnType<typeof setTimeout>;
type Read = {
  params: HistoryParams;
  resolve: (reply: Record<string, any>) => void;
  reject: (error: Error) => void;
  timer: Timer;
};
/** A timer that never keeps the process alive. */
const after = (ms: number, run: () => void): Timer => {
  const timer = setTimeout(run, ms);
  (timer as { unref?: () => void }).unref?.();
  return timer;
};

/**
 * Candle history, as `sdk-rs/venues/bitrue/src/reads.rs` reads it: one connection of its own for every
 * request, opened by the first and closed once idle. Replies name only their channel, so each channel
 * has one request out at a time.
 */
export class BitrueHistoryWebsocket extends BaseWebSocket<BitrueExchange> {
  private waiting = new Map<string, Read[]>();
  /** The one request each channel has out. */
  private asked = new Map<string, Read>();
  /** Channels whose last request got no answer: a late one would pass for the next on its channel. */
  private silent = new Set<string>();
  private connectTimer: Timer | undefined;
  private idleTimer: Timer | undefined;
  private redialTimer: Timer | undefined;
  private openedAt: number | undefined;
  private failures = 0;
  private dialNotBefore = 0;

  request = (channel: string, params: HistoryParams) =>
    new Promise<Record<string, any>>((resolve, reject) => {
      const reads = [...this.waiting.values()].reduce((sum, queue) => sum + queue.length, this.asked.size);
      if (this.isDisposed) {
        reject(new Error('Bitrue was disposed'));
        return;
      }
      if (reads >= MAX_READS) {
        reject(new Error('Too many Bitrue history requests are waiting'));
        return;
      }
      clearTimeout(this.idleTimer);
      this.idleTimer = undefined;
      const read: Read = { params, resolve, reject, timer: after(WAIT_LIMIT_MS, () => this.expire(channel, read)) };
      this.waiting.set(channel, [...(this.waiting.get(channel) ?? []), read]);
      this.dial();
      this.advance();
    });

  dispose() {
    clearTimeout(this.redialTimer);
    this.close('Bitrue was disposed', 'Bitrue was disposed');
  }

  /** Opens the connection when a read waits for one, no sooner than the redial delay allows. */
  private dial() {
    if (this.ws || !this.waiting.size) return;
    clearTimeout(this.redialTimer);
    const delay = this.dialNotBefore - Date.now();
    if (delay > 0) {
      this.redialTimer = after(delay, () => this.dial());
      return;
    }
    const ws = this.createWebsocket(BASE_WS_URL.public + '?requestId=' + nanoid());
    this.ws = ws;
    this.connectTimer = after(CONNECT_TIMEOUT_MS, () => this.close());
    ws.addEventListener('open', () => {
      if (this.ws !== ws) return;
      clearTimeout(this.connectTimer);
      this.openedAt = Date.now();
      this.advance();
    });
    ws.addEventListener('close', () => {
      if (this.ws === ws) this.close();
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

  /**
   * Sends what can be sent. With nothing out, it then replaces a connection a waiting read cannot
   * use, or starts the idle time of one with nothing left to do.
   */
  private advance() {
    if (this.openedAt === undefined) return;
    const blocked = [...this.silent].some((channel) => this.waiting.has(channel));
    if (!blocked) for (const channel of [...this.waiting.keys()]) this.sendNext(channel);
    if (this.asked.size) return;
    if (blocked) this.close();
    else if (!this.idleTimer) this.idleTimer = after(IDLE_CLOSE_MS, () => this.close());
  }

  private sendNext(channel: string) {
    const [read, ...rest] = this.waiting.get(channel) ?? [];
    if (!read || this.asked.has(channel)) return;
    this.keepWaiting(channel, rest);
    clearTimeout(read.timer);
    read.timer = after(ANSWER_TIMEOUT_MS, () => {
      this.asked.delete(channel);
      this.silent.add(channel);
      read.reject(new Error('Bitrue did not answer the history request within 5 seconds'));
      this.advance();
    });
    this.asked.set(channel, read);
    this.ws?.send(JSON.stringify({ event: 'req', params: { channel, cb_id: nanoid(), ...read.params } }));
  }

  private keepWaiting(channel: string, reads: Read[]) {
    if (reads.length) this.waiting.set(channel, reads);
    else this.waiting.delete(channel);
  }

  private expire(channel: string, expired: Read) {
    this.keepWaiting(
      channel,
      (this.waiting.get(channel) ?? []).filter((read) => read !== expired),
    );
    expired.reject(new Error('The Bitrue history request waited 30 seconds without being sent'));
    this.advance();
  }

  private reply(json: Record<string, any>) {
    const read = this.asked.get(json.channel);
    if (read) {
      clearTimeout(read.timer);
      this.asked.delete(json.channel);
      read.resolve(json);
    } else if (!this.silent.delete(json.channel)) {
      return;
    }
    this.advance();
  }

  /** Reads not sent yet go out on the next connection, unless this one never opened. */
  private close(reason = 'Bitrue closed the history connection before answering', unsent?: string) {
    const { ws, openedAt } = this;
    clearTimeout(this.connectTimer);
    clearTimeout(this.idleTimer);
    this.idleTimer = undefined;
    this.ws = undefined;
    this.openedAt = undefined;
    this.silent.clear();
    if (ws) {
      if (openedAt !== undefined && Date.now() - openedAt >= STABLE_MS) this.failures = 0;
      this.dialNotBefore = Date.now() + Math.min(REDIAL_MS * 2 ** this.failures, REDIAL_CAP_MS);
      this.failures += 1;
      ws.close();
    }
    this.failAll([...this.asked.values()], reason);
    this.asked.clear();
    if (unsent || openedAt === undefined) {
      this.failAll([...this.waiting.values()].flat(), unsent ?? 'The Bitrue history connection did not open');
      this.waiting.clear();
    }
    this.dial();
  }

  private failAll(reads: Read[], reason: string) {
    for (const { timer, reject } of reads) {
      clearTimeout(timer);
      reject(new Error(reason));
    }
  }
}
