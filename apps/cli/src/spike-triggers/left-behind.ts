import type { SpikeUnfinished } from '@tealstreet/script-api-core/src/order/spikeTriggers/engine';
import type { IsFlat } from '@tealstreet/script-api-core/src/order/spikeTriggers/leftBehind';
import type { SpikeFirings } from '@tealstreet/script-api-core/src/order/spikeTriggers/types';

import { mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { spikeLeftovers } from '@tealstreet/script-api-core/src/order/spikeTriggers/leftBehind';
import { logger } from '../logger';
import { getStoragePath } from '../storage-context';

const running = (pid: number): boolean => {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === 'EPERM';
  }
};

const readRows = (file: string): readonly SpikeUnfinished[] => {
  try {
    const rows = JSON.parse(readFileSync(file, 'utf-8')) as unknown;
    return Array.isArray(rows) ? (rows as SpikeUnfinished[]) : [];
  } catch {
    return [];
  }
};

/**
 * What a CLI ending partway leaves behind, one file per host, reported once by the next to run the account. The file
 * names its process, so another CLI still running the account is not taken for one that ended.
 */
export const createSpikeLeftBehind = (accountKey: string, hostId: string, isRunning = running) => {
  // resolved now: a host stopped by a login change still writes for the login it ran under
  const dir = getStoragePath('spike-unfinished');
  const prefix = `${accountKey.replace(/\W/g, '-')}.`;
  const own = `${prefix}${process.pid}.${hostId}.json`;
  return {
    save: (rows: readonly SpikeUnfinished[]): void => {
      try {
        if (rows.length === 0) return rmSync(join(dir, own), { force: true });
        mkdirSync(dir, { recursive: true, mode: 0o700 });
        writeFileSync(join(dir, own), JSON.stringify(rows), { mode: 0o600 });
      } catch (error) {
        // it loses this notice only; no order waits on it
        logger.warn(`spike rules: could not keep what is unfinished: ${String(error)}`);
      }
    },
    take: (firings: SpikeFirings, isOpen: (orderId: string) => boolean, isFlat?: IsFlat) => {
      let names: string[] = [];
      try {
        names = readdirSync(dir);
      } catch {
        // none was ever written
      }
      const files = names.filter((name) => {
        const pid = Number(name.slice(prefix.length).split('.')[0]);
        return name.startsWith(prefix) && name !== own && (pid === process.pid || !isRunning(pid));
      });
      const rows = files.flatMap((name) => readRows(join(dir, name)));
      for (const name of files) rmSync(join(dir, name), { force: true });
      return spikeLeftovers(rows, firings, isOpen, isFlat);
    },
  };
};
