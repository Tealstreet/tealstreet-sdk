/** The `trade.spikeTriggers` setting as `sdk-rs/algos/enforced-risk/src/spike/rules.rs` reads it: unknown fields refuse. */
export type SpikeExecution = { style: 'market' } | { style: 'chase' } | { style: 'limit'; restMs?: number };

export type SpikeActionSpec =
  | { kind: 'close'; percent: number; side: 'long' | 'short' | 'any'; execution: SpikeExecution }
  /** `size` is in base units on every market. */
  | { kind: 'reduceOnly'; side: 'buy' | 'sell'; size: number; execution: SpikeExecution }
  | { kind: 'open'; side: 'buy' | 'sell'; size: number; execution: SpikeExecution };

export type SpikeTrigger = {
  windowMs: number;
  /** `absolute` in quote units; `percent` 1.5 means 1.5%. */
  threshold: { kind: 'absolute'; value: number } | { kind: 'percent'; value: number };
  direction: 'up' | 'down' | 'either';
};

export type SpikeRepeat = { mode: 'once' } | { mode: 'repeat'; cooldownMs: number };

export type SpikeRule = {
  id: string;
  name?: string;
  account: string;
  accountKey: string;
  symbol: string;
  armed: boolean;
  armedAt?: number;
  trigger: SpikeTrigger;
  repeat: SpikeRepeat;
  actions: SpikeActionSpec[];
  updatedAt: number;
};

/** What the form edits; saving stamps the rest. */
export type SpikeRuleDraft = Pick<SpikeRule, 'name' | 'account' | 'symbol' | 'trigger' | 'repeat' | 'actions'>;

/** `rules` may hold a rule a newer client wrote, so a write keeps what this one cannot read. */
export type SpikeTriggersSetting = { readonly rules: readonly unknown[] };

export type SpikeFiring = { id: string; armedAt: number; firedAt: number; host: string };
export type SpikeFirings = Readonly<Record<string, readonly SpikeFiring[]>>;
