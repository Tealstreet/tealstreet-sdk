import type { SpikeStanding } from './engine';

export type SpikePrivateHealth = {
  readonly privateHealthy?: boolean;
  readonly privateInitialized?: boolean;
  readonly privateCloseStreak?: number;
};

/** Who runs an account's spike rules. Each host brings its own; every firing is claimed on the server whoever leads. */
export interface SpikeElection {
  /** `takeover` is true once per grant that followed another device. */
  readonly read: () => { readonly standing: SpikeStanding; readonly takeover: boolean };
  /** Nothing else on this machine runs the account's rules. */
  readonly leadsBrowser: () => boolean;
  readonly noteFrame: (health: SpikePrivateHealth | undefined) => void;
  readonly release: () => void;
}
