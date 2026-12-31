import type { ExecuteResult } from '../../../packages/cli-core/src/commands/CommandExecutor';
import { provenNotSent } from '../../../packages/cli-core/src/order/orderOutcome';
import { captureStorageSession } from './storage-context';

import {
  deserializeCommandError,
  serializeCommandError,
} from '../../../packages/safe-cex/src/commandOutcome';

export const commandResultError = (result: Pick<ExecuteResult, 'error' | 'errorDetails' | 'errorReported'>) => {
  const error = deserializeCommandError(result.errorDetails ?? result.error ?? 'Command failed') as Error & {
    alreadyReported?: boolean;
  };
  if (result.error !== undefined) error.message = result.error;
  if (result.errorReported) error.alreadyReported = true;
  return error;
};

/** Repeats only a command proven not sent: never a rejection, an unknown outcome or a missing one. */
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
      if (!provenNotSent(details)) throw failure;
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
