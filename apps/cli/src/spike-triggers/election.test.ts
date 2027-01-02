import { describe, expect, it, vi } from 'vitest';

import type { LeaseStanding } from '../auto-stop/lease';
import { createSpikeElection } from './election';

const setup = () => {
  const state = { standing: 'pending' as LeaseStanding, simulating: false, current: true };
  const leases = { contend: vi.fn(), leave: vi.fn(), noteFrame: vi.fn(), standing: () => state.standing };
  const election = createSpikeElection({
    account: 'main',
    accountKey: 'asl:abc',
    leases,
    simulating: () => state.simulating,
    settingsCurrent: () => state.current,
  });
  return { state, leases, election };
};

describe('the spike election', () => {
  it('contends for a lease of its own, not Auto SL’s', () => {
    const { leases, election } = setup();
    expect(election.read()).toEqual({ standing: 'pending', takeover: false });
    expect(leases.contend).toHaveBeenCalledWith('main', 'spike:asl:abc', expect.anything());
  });

  it('marks only the grant after another device held it as a takeover', () => {
    const { state, election } = setup();
    state.standing = 'holder';
    expect(election.read()).toEqual({ standing: 'holder', takeover: false });
    state.standing = 'standby';
    expect(election.read()).toEqual({ standing: 'standby', takeover: false });
    state.standing = 'holder';
    expect(election.read()).toEqual({ standing: 'holder', takeover: true });
    expect(election.read()).toEqual({ standing: 'holder', takeover: false });
  });

  it('is off and gives the lease up while simulating', () => {
    const { state, leases, election } = setup();
    state.standing = 'holder';
    state.simulating = true;
    expect(election.read()).toEqual({ standing: 'off', takeover: false });
    expect(leases.leave).toHaveBeenCalledWith('main', true);
    expect(leases.contend).not.toHaveBeenCalled();
  });

  it('lets the lease lapse while the settings are not current', () => {
    const { state, leases, election } = setup();
    const health = { privateInitialized: true } as Parameters<typeof election.noteFrame>[0];
    state.current = false;
    election.noteFrame(health);
    expect(leases.noteFrame).not.toHaveBeenCalled();
    state.current = true;
    election.noteFrame(health);
    expect(leases.noteFrame).toHaveBeenCalledWith('main', health);
  });
});
