import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';

/** Whether an engine that takes its account state as frames has started its own signer and writer. */
export const frameFedReady = async (exchange: Exchange): Promise<boolean> => {
  try {
    return 'frameFedReady' in exchange && (await exchange.frameFedReady) === true;
  } catch {
    return false;
  }
};

export const isFrameFed = (exchange: Exchange): boolean => 'isFrameFed' in exchange && exchange.isFrameFed === true;

export const ingestSourceFrame = (exchange: Exchange, buffer: ArrayBuffer, snapshot: boolean): boolean => {
  if (!isFrameFed(exchange) || !('ingestSourceFrame' in exchange) || typeof exchange.ingestSourceFrame !== 'function')
    return false;
  return exchange.ingestSourceFrame(buffer, snapshot) !== false;
};

/** Sends a write that completes one already begun, even while the account data is old. See `RustEngineExchange`. */
export const finishWrite = <T>(exchange: object, part: () => T): T =>
  'finishWrite' in exchange && typeof exchange.finishWrite === 'function' ? exchange.finishWrite(part) : part();

/** The exchange asks `source` before it prices or sizes an order: undefined means its data is too old. */
export const setAccountDataSource = (exchange: Exchange, source: () => number | undefined): void => {
  if ('setAccountDataSource' in exchange && typeof exchange.setAccountDataSource === 'function')
    exchange.setAccountDataSource(source);
};
