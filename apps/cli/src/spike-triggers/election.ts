import type { SpikeElection } from '@tealstreet/script-api-core/src/order/spikeTriggers/election';
import type { AutoStopLeases } from '../auto-stop/lease';

/**
 * Who runs an account's spike rules: the holder of a gateway lease of their own, so Auto SL never waits on it or gives
 * way to it. A browser showing the account takes it from this CLI at once. No answer means nothing fires here.
 */
export const createSpikeElection = ({
  account,
  accountKey,
  leases,
  simulating,
  settingsCurrent,
}: {
  readonly account: string;
  readonly accountKey: string;
  readonly leases: Pick<AutoStopLeases, 'contend' | 'leave' | 'standing' | 'noteFrame'>;
  readonly simulating: () => boolean;
  readonly settingsCurrent: () => boolean;
}): SpikeElection => {
  /** Another device held it since this one last did: the grant after that is a takeover. */
  let followed = false;
  const read: SpikeElection['read'] = () => {
    if (simulating()) {
      leases.leave(account, true);
      return { standing: 'off', takeover: false };
    }
    leases.contend(account, `spike:${accountKey}`, { onGranted: () => undefined, onLost: () => undefined });
    const standing = leases.standing(account);
    if (standing === 'standby') followed = true;
    if (standing !== 'holder') return { standing, takeover: false };
    const takeover = followed;
    followed = false;
    return { standing, takeover };
  };
  return {
    read,
    leadsBrowser: () => leases.standing(account) === 'holder',
    // a CLI that cannot read the settings lets the lease lapse to a device that can
    noteFrame: (health) => {
      if (settingsCurrent()) leases.noteFrame(account, health);
    },
    release: () => leases.leave(account, true),
  };
};
