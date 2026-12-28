import type {
  SpikeActionSpec,
  SpikeExecution,
  SpikeRepeat,
  SpikeTrigger,
} from '@tealstreet/script-api-core/src/order/spikeTriggers/types';

import { commaNumberHint, parseOrderNumber } from '@tealstreet/cli-core/src/order/orderNumber';
import { DEFAULT_COOLDOWN_MS } from '@tealstreet/script-api-core/src/order/spikeTriggers/rules';

/** The clauses a trader typed; an edit keeps what is missing. */
export interface SpikeClauses {
  symbol?: string;
  account?: string;
  name?: string;
  threshold?: SpikeTrigger['threshold'];
  windowMs?: number;
  direction?: SpikeTrigger['direction'];
  repeat?: SpikeRepeat;
  actions?: SpikeActionSpec[];
}

const UNIT_MS: Record<string, number> = { s: 1_000, m: 60_000, h: 3_600_000 };

const number = (typed: string | undefined, what: string): number => {
  const value = parseOrderNumber(typed);
  if (Number.isNaN(value)) {
    const hint = commaNumberHint(typed ?? '');
    throw new Error(typed === undefined ? `Type ${what}.` : (hint ?? `"${typed}" is not ${what}.`));
  }
  return value;
};

const duration = (typed: string | undefined): number => {
  const unit = typed?.slice(-1).toLowerCase() ?? '';
  if (!typed || !UNIT_MS[unit])
    throw new Error(`${typed ? `"${typed}" is not a time` : 'Type a time'}: use 30s or 5m.`);
  return Math.round(number(typed.slice(0, -1), 'a time like 30s or 5m') * UNIT_MS[unit]);
};

const percent = (typed: string | undefined): number => {
  if (!typed?.endsWith('%')) throw new Error('Type how much to close as a percentage, like: close 50%');
  return number(typed.slice(0, -1), 'a percentage like 50%');
};

const size = (typed: string | undefined): number => {
  if (typed?.startsWith('$'))
    throw new Error('Type the size in coins, not in dollars: the price moves before the rule fires.');
  return number(typed, 'a size in coins, like 0.01');
};

const execution = (words: string[]): SpikeExecution => {
  const style = words.shift()?.toLowerCase() ?? 'market';
  if (style === 'market' || style === 'chase') return { style };
  if (style !== 'limit') throw new Error(`"${style}" is not an order style: use market, limit or chase.`);
  return words.length > 0 ? { style, restMs: duration(words.shift()) } : { style };
};

const orderSide = (typed: string | undefined): 'buy' | 'sell' => {
  const side = typed?.toLowerCase();
  if (side !== 'buy' && side !== 'sell') throw new Error('Type buy or sell, like: open buy 0.01');
  return side;
};

const action = (typed: string[]): SpikeActionSpec => {
  const words = [...typed];
  const kind = words.shift()?.toLowerCase();
  let spec: SpikeActionSpec;
  if (kind === 'close') {
    const share = percent(words.shift());
    const side = words[0]?.toLowerCase();
    const named = side === 'long' || side === 'short';
    if (named) words.shift();
    spec = { kind, percent: share, side: named ? side : 'any', execution: execution(words) };
  } else if (kind === 'open' || kind === 'reduce') {
    const side = orderSide(words.shift());
    spec = {
      kind: kind === 'open' ? 'open' : 'reduceOnly',
      side,
      size: size(words.shift()),
      execution: execution(words),
    };
  } else {
    throw new Error(
      kind ? `"${kind}" is not an action: use close, reduce or open.` : 'Type an action after "do" and "then".',
    );
  }
  if (words.length > 0) throw new Error(`"${words.join(' ')}" was not understood. Separate actions with "then".`);
  return spec;
};

const actionsOf = (words: string[]): SpikeActionSpec[] => {
  const steps: string[][] = [[]];
  for (const word of words) {
    if (word.toLowerCase() === 'then') steps.push([]);
    else steps[steps.length - 1].push(word);
  }
  return steps.map(action);
};

/** Reads every word or refuses: a rule fires alone later, so nothing typed is ever ignored. */
export const parseSpikeClauses = (typed: readonly string[]): SpikeClauses => {
  const words = [...typed];
  const clauses: SpikeClauses = {};
  const set = <K extends keyof SpikeClauses>(key: K, value: SpikeClauses[K], clause: string) => {
    if (clauses[key] !== undefined) throw new Error(`"${clause}" was typed twice.`);
    clauses[key] = value;
  };
  const text = (clause: string) => {
    const value = words.shift();
    if (!value) throw new Error(`Type a value after "${clause}".`);
    return value;
  };
  while (words.length > 0) {
    const clause = (words.shift() as string).toLowerCase();
    switch (clause) {
      case 'move': {
        const move = words.shift();
        const isPercent = move?.endsWith('%') === true;
        const value = number(isPercent ? move?.slice(0, -1) : move, 'a price move, like 300 or 1.5%');
        set('threshold', { kind: isPercent ? 'percent' : 'absolute', value }, clause);
        break;
      }
      case 'in':
        set('windowMs', duration(words.shift()), clause);
        break;
      case 'up':
      case 'down':
      case 'either':
        set('direction', clause, clause);
        break;
      case 'once':
        set('repeat', { mode: 'once' }, clause);
        break;
      case 'repeat':
        set('repeat', { mode: 'repeat', cooldownMs: DEFAULT_COOLDOWN_MS }, clause);
        break;
      case 'every':
        set('repeat', { mode: 'repeat', cooldownMs: duration(words.shift()) }, clause);
        break;
      case 'name':
      case 'account':
      case 'symbol':
        set(clause, text(clause), clause);
        break;
      case 'do':
        set('actions', actionsOf(words.splice(0)), clause);
        break;
      default:
        throw new Error(`"${clause}" was not understood.`);
    }
  }
  return clauses;
};
