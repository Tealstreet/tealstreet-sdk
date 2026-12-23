import type { ExecuteResult } from '../../../packages/cli-core/src/commands/CommandExecutor';
import { hasEffects } from '../../../packages/cli-core/src/order/orderOutcome';
import { captureStorageSession } from './storage-context';

import {
  deserializeCommandError,
  serializeCommandError,
  type SerializedCommandError,
} from '../../../packages/safe-cex/src/commandOutcome';

export const commandResultError = (result: Pick<ExecuteResult, 'error' | 'errorDetails' | 'errorReported'>) => {
  const error = deserializeCommandError(result.errorDetails ?? result.error ?? 'Command failed') as Error & {
    alreadyReported?: boolean;
  };
  if (result.error !== undefined) error.message = result.error;
  if (result.errorReported) error.alreadyReported = true;
  return error;
};

/** `command` names a write the engine ran; without an outcome it is unclassified, not safe to resend. */
const mayBeLive = (error: SerializedCommandError) =>
  hasEffects(error) || error.outcome === 'unknown' || (error.outcome === undefined && error.command !== undefined);

/** Never repeat a write which may already exist or has known accepted members. */
export const runCommandWithRetries = async (run: () => Promise<void>, retries: number): Promise<void> => {
  const ownerSession = captureStorageSession();
  if (!Number.isInteger(retries) || retries < 0 || retries > 10)
    throw new RangeError('Retry count must be from 0 to 10');
  for (let attempt = 0; ; attempt++) {
    ownerSession.assertCurrent();
    try {
      await run();
      ownerSession.assertCurrent();
      return;
    } catch (failure) {
      ownerSession.assertCurrent();
      const details = serializeCommandError(failure);
      if (mayBeLive(details)) throw failure;
      if (attempt >= retries) {
        const error = deserializeCommandError(details) as Error & { alreadyReported?: boolean };
        error.message = `(after ${retries} retries) ${error.message}`;
        if (failure instanceof Error && 'alreadyReported' in failure && failure.alreadyReported === true)
          error.alreadyReported = true;
        throw error;
      }
    }
  }
};
