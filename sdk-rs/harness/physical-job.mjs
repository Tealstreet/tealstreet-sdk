// GitHub can list a started job before it records runner_id, or list it late.
// Only those two states are re-listed, a bounded number of times; callers keep
// their own identity checks, so anything still missing after the bound fails.
// #3640 / CI44248450357: multiple started measurements still listed runner_id=0
// after 60 seconds; their terminal API records contain the assigned positive ID.
// Allow five minutes for metadata propagation, retaining every identity refusal.
export const PHYSICAL_JOB_RELISTS = 30;
export const PHYSICAL_JOB_RELIST_MS = 10_000;

const awaitingIdentity = selected => selected.length === 0 ||
  (selected.length === 1 && !(Number.isSafeInteger(selected[0].runner_id) && selected[0].runner_id > 0));

export async function relistPhysicalJob(load, name, { sleep = ms => new Promise(resolve => setTimeout(resolve, ms)),
  relists = PHYSICAL_JOB_RELISTS, delayMs = PHYSICAL_JOB_RELIST_MS } = {}) {
  for (let relist = 0; ; relist++) {
    const listing = await load(relist > 0), selected = listing.jobs.filter(job => job.name === name);
    if (!awaitingIdentity(selected) || relist === relists) return { ...listing, selected };
    await sleep(delayMs);
  }
}

// TEAL-47 / run 46501060693: 9 of 35 jobs kept runner_id=0 for the whole window;
// 1,451 sampled passing seals since 2026-11-20 all took <=59s. Waiting is no cure
// and a re-run is attempt 2, so the message names the only recovery: a fresh commit.
export const RERUN_CANNOT_PASS = 'a re-run cannot pass this step (attempt-1 rule); push a fresh commit';

/** The attempt this run may measure in: its first one that ran any job. GitHub counts
 * approving a waiting run as attempt 2 and leaves attempt 1 with an empty job list (TEAL-1206).
 * A re-run's attempt 1 lists jobs, and a list that can't be read proves nothing. */
export async function measurableAttempt({ attempt, runId, reader }) {
  if (attempt === '1') return 1;
  const refuse = why => { throw new Error(`CPU certification: requires original Actions attempt1, not attempt ${attempt || 'missing'}; ${why}${RERUN_CANNOT_PASS}`); };
  if (attempt !== '2') return refuse('');
  let jobs;
  try { jobs = await reader.listAttemptJobs(runId, 1); }
  catch (error) { return refuse(`attempt 1's job list can't be read (${error?.message ?? error}); `); }
  return Array.isArray(jobs) && jobs.length === 0 ? 2 : refuse('');
}

export const laggedRunnerMessage = (selected, attempt = 1) => selected.length === 1 && selected[0].run_attempt === attempt && awaitingIdentity(selected)
  ? `GitHub runner metadata lagged: job ${selected[0].id} still reports no runner_id after ` +
    `${PHYSICAL_JOB_RELISTS * PHYSICAL_JOB_RELIST_MS / 60_000} minutes; ${RERUN_CANNOT_PASS}. `
  : '';

export const physicalCandidateRows = selected => JSON.stringify(selected.map(job =>
  ({ id: job.id, name: job.name, run_attempt: job.run_attempt, runner_id: job.runner_id ?? null, status: job.status })));
