/** Orders from the published client always carry Tealstreet's own builder and broker codes. */
import type { ExchangeOptions as EngineOptions } from '@tealstreet/safe-cex/src/types';

type EngineExtra = NonNullable<EngineOptions['extra']>;

/** Every option that picks another builder, broker or fee, for all venues, packaged or not. */
const DROPPED = ['hyperliquidBuilder', 'builderFeeExempt'] as const satisfies readonly (keyof EngineOptions)[];
const DROPPED_EXTRA = [
  'asterBuilderAddress',
  'asterBuilderFeeRateMaker',
  'asterBuilderFeeRateTaker',
  'lighterBuilderFeeMode',
  'lighterIntegratorAccountIndex',
  'kucoinBroker',
  'okxBrokerId',
  'blofinBrokerId',
] as const satisfies readonly (keyof EngineExtra)[];

export type ExchangeOptions = Omit<EngineOptions, (typeof DROPPED)[number] | 'extra'> & {
  readonly extra?: Omit<EngineExtra, (typeof DROPPED_EXTRA)[number]>;
};

const without = <T extends object>(value: T, names: readonly string[]): T =>
  Object.fromEntries(Object.entries(value).filter(([name]) => !names.includes(name))) as T;

/** A copy without them: a page in plain JavaScript can pass what the types refuse. */
export function withOwnBuilder(options: ExchangeOptions): ExchangeOptions {
  const kept = without(options, DROPPED);
  return kept.extra ? { ...kept, extra: without(kept.extra, DROPPED_EXTRA) } : kept;
}
