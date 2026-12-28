import { execFileSync, spawnSync } from 'node:child_process';
import { appendFileSync, mkdirSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { publicLine } from './nx-command.mjs';

export const READY_REF = 'refs/remotes/origin/copybara/sdk-import-ready';

const run = (root, args) => execFileSync('git', args, {
  cwd: root, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024, stdio: ['ignore', 'pipe', 'pipe'],
}).trim();
// Every Git command that can reach the server, lazy file fetches included, gets three tries: the caller ends a stuck
// connection, and Git then fails. Each of these commands is safe to repeat.
const TRIES = 3;
const reach = (step) => {
  for (let left = TRIES - 1; ; left -= 1) {
    try { return step(); } catch (error) {
      if (!left) throw error;
      console.error(publicLine('An NX fetch failed; trying it again'));
    }
  }
};
// Only Git's documented "no" status (1) is an answer; any other failure fails closed.
const answer = (root, args) => {
  const result = spawnSync('git', args, { cwd: root, encoding: 'utf8' });
  if (result.status === 0 || result.status === 1) return result.status === 0;
  throw new Error(`git ${args[0]} failed: ${result.stderr?.trim() || result.error?.message}`);
};
const isSha = (value) => /^[a-f0-9]{40}$/.test(value ?? '');
const identity = ['-c', 'user.name=SDK integration CI', '-c', 'user.email=sdk-integration@example.invalid', '-c', 'commit.gpgsign=false'];

// NX master lags SDK master while an import waits on copybara/sdk-import-ready, so the
// newest base is master plus that staged batch, combined like the pin admission job.
export function selectNxBase({ sdk, nx, prBase, readyRef = READY_REF }) {
  if (!isSha(prBase)) throw new Error('Expected an immutable full SDK base SHA');
  if (run(nx, ['status', '--porcelain', '--untracked-files=all'])) throw new Error('NX checkout is dirty');
  const master = run(nx, ['rev-parse', 'HEAD']);
  if (!isSha(master)) throw new Error('NX master did not resolve');
  const fallback = (reason) => ({ kind: 'master', nxSha: master, sdkBase: prBase, reason });
  if (!answer(nx, ['show-ref', '--verify', '--quiet', readyRef])) return fallback('no staged SDK import branch');
  const ready = run(nx, ['rev-parse', '--verify', `${readyRef}^{commit}`]);
  if (answer(nx, ['merge-base', '--is-ancestor', ready, master])) {
    return fallback(`staged import ${ready} is already on NX master`);
  }
  const labels = run(nx, ['log', '-1', '--format=%(trailers:key=SdkMirror-RevId,valueonly)', ready])
    .split('\n').map((label) => label.trim()).filter(Boolean);
  if (labels.length !== 1 || !isSha(labels[0])) {
    return fallback(`staged import ${ready} has ${labels.length ? 'an ambiguous or malformed' : 'no'} SdkMirror-RevId`);
  }
  const [revision] = labels;
  // An unknown label is a bad label; with --quiet, rev-parse only fails for a missing commit.
  if (!answer(sdk, ['rev-parse', '--verify', '--quiet', `${revision}^{commit}`]) ||
      !answer(sdk, ['merge-base', '--is-ancestor', revision, prBase])) {
    return fallback(`staged import ${ready} carries SDK ${revision}, which is not on the PR base ${prBase}`);
  }
  if (answer(nx, ['merge-base', '--is-ancestor', master, ready])) {
    reach(() => run(nx, ['checkout', '--quiet', '--force', '--detach', ready]));
    return { kind: 'import-ready', nxSha: ready, sdkBase: revision,
      reason: `staged import ${ready} contains NX master ${master} and carries SDK ${revision}` };
  }
  // Status 1 is a merge conflict; anything else (a failed blob fetch) is an error, not a fallback.
  const merge = reach(() => {
    const result = spawnSync('git', ['merge-tree', '--write-tree', '--no-messages', ready, master], { cwd: nx, encoding: 'utf8' });
    if (result.status !== 0 && result.status !== 1) throw new Error(`NX merge failed: ${result.stderr?.trim() || result.error?.message}`);
    return result;
  });
  if (merge.status === 1) return fallback(`staged import ${ready} conflicts with NX master`);
  const tree = merge.stdout.trim().split('\n')[0];
  if (!isSha(tree)) throw new Error('NX merge failed: no tree');
  const merged = run(nx, [...identity, 'commit-tree', tree, '-p', ready, '-p', master,
    '-m', `Ephemeral NX base: master ${master} into staged import ${ready}`]);
  reach(() => run(nx, ['checkout', '--quiet', '--force', '--detach', merged]));
  return { kind: 'import-ready+master', nxSha: merged, sdkBase: revision,
    reason: `merged NX master ${master} into staged import ${ready}, which carries SDK ${revision}` };
}

// Checks NX out with the full history of the two refs the base needs and nothing else, quietly. Commits and trees
// are enough to test ancestry; Git fetches the files it checks out or merges. The base job resolves the refs once
// (no pins) and later jobs pass its answer, so a branch that moves in between cannot give them another tree.
export function checkoutNx(nx, url, { master = '', ready = '' } = {}) {
  if (master && !isSha(master)) throw new Error('Expected an immutable NX master SHA');
  if (ready && ready !== 'none' && !isSha(ready)) throw new Error('Expected an immutable staged import SHA');
  mkdirSync(nx, { recursive: true });
  run(nx, ['init', '--quiet']);
  const config = { 'remote.origin.url': url, 'remote.origin.promisor': 'true', 'remote.origin.partialclonefilter': 'blob:none',
    'gc.auto': '0', 'maintenance.auto': 'false' };
  for (const [name, value] of Object.entries(config)) run(nx, ['config', name, value]);
  const staged = READY_REF.replace('refs/remotes/origin/', 'refs/heads/');
  const from = ready || (reach(() => run(nx, ['ls-remote', 'origin', staged])) ? staged : 'none');
  reach(() => run(nx, ['fetch', '--quiet', '--no-tags', '--filter=blob:none', 'origin',
    `+${master || 'refs/heads/master'}:refs/remotes/origin/master`, ...(from === 'none' ? [] : [`+${from}:${READY_REF}`])]));
  reach(() => run(nx, ['checkout', '--quiet', '--force', '--detach', 'refs/remotes/origin/master']));
  return { master: run(nx, ['rev-parse', 'HEAD']), ready: from === 'none' ? 'none' : run(nx, ['rev-parse', `${READY_REF}^{commit}`]) };
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) {
  try {
    const [sdk, nx, prBase, url, pinnedMaster, pinnedReady] = process.argv.slice(2);
    const { master, ready } = checkoutNx(nx, url, { master: pinnedMaster, ready: pinnedReady });
    const base = selectNxBase({ sdk, nx, prBase });
    const line = `NX base: ${base.kind} ${base.nxSha}, SDK base ${base.sdkBase} (${base.reason})`;
    console.log(line);
    if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${line}\n`);
    if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, `sha=${base.nxSha}\nsdk-base=${base.sdkBase}\nmaster=${master}\nready=${ready}\n`);
  } catch (error) {
    for (const line of (error.stderr?.toString() || error.message).split('\n')) console.error(publicLine(line));
    process.exitCode = 1;
  }
}
