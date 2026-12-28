import type { SpikeEventKind, SpikeMessage, SpikeMessageParam } from './engine';
import type { SpikeText } from './text';

const paramText = (param: SpikeMessageParam, text: SpikeText | undefined): string => {
  if (typeof param !== 'object') return String(param);
  if ('parenthesized' in param) {
    const inner = paramText(param.parenthesized, text);
    return inner ? ` (${inner})` : '';
  }
  return spikeMessageText(param, text);
};

/** Not a translation key: its parts are translated one by one. */
const JOINED = 'spike-messages-joined';

/** Several messages as one, for a place that holds one: each keeps its own translation. */
export const joinSpikeMessages = (messages: readonly SpikeMessage[]): SpikeMessage =>
  messages.length === 1
    ? messages[0]
    : {
        key: JOINED,
        params: Object.fromEntries(messages.map((message, index) => [`part${index}`, message])),
        text: messages.map((message) => message.text).join(' '),
      };

/** The engine's message in the trader's language, its nested parts first; without a translator, the engine's English. */
export const spikeMessageText = (message: SpikeMessage, text?: SpikeText): string => {
  if (!text) return message.text;
  if (message.key === JOINED)
    return Object.values(message.params)
      .map((part) => paramText(part, text))
      .join(' ');
  const values = Object.fromEntries(
    Object.entries(message.params).map(([name, param]) => [name, paramText(param, text)]),
  );
  // the engine's English is already filled in, so it is no template: a venue's reason may itself hold braces
  return text(message.key, '', values) || message.text;
};

export const spikeLeftOpenText = (order: string, brand: string, text: SpikeText): string =>
  text(
    'trade.spike-trigger-limit-left-open',
    `${brand} closed while a spike rule’s limit was open, and it is still open: {{order}}. Cancel it if you no longer want it.`,
    { order },
  );

export type SpikeEventWeight = {
  readonly severity: 'info' | 'success' | 'warning';
  /** An order may be working or a step missing with nobody watching: it stays until dismissed. */
  readonly persistent?: true;
};

export const SPIKE_EVENT_WEIGHT: Readonly<Record<SpikeEventKind, SpikeEventWeight>> = {
  fired: { severity: 'info' },
  placed: { severity: 'info' },
  sizedDown: { severity: 'info' },
  resting: { severity: 'info' },
  chasing: { severity: 'info' },
  chaseEnded: { severity: 'info' },
  done: { severity: 'info' },
  filled: { severity: 'success' },
  refused: { severity: 'warning' },
  partial: { severity: 'warning' },
  expired: { severity: 'warning' },
  skipped: { severity: 'warning' },
  stopped: { severity: 'warning' },
  notFired: { severity: 'warning' },
  recordFailed: { severity: 'warning' },
  ruleRefused: { severity: 'warning' },
  pricesStalled: { severity: 'warning' },
  unknown: { severity: 'warning', persistent: true },
  partlySent: { severity: 'warning', persistent: true },
  kept: { severity: 'warning', persistent: true },
  unprotected: { severity: 'warning', persistent: true },
  stopsLeft: { severity: 'warning', persistent: true },
};
