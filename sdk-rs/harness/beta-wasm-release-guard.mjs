// Tag custody for the Rust beta wasm release. Only an authenticated 404 counts as
// absent (any other API answer fails), and the tag is created, then read back and
// peeled to the exact source commit, before any release is published under it.
// A lightweight tag already at exactly that commit with no release is resumed, never moved.
// A release also needs no hold, a successful Rust SDK master push run for its commit,
// and inputs no earlier release already carries.
//   RUST_BETA_HOLD=<reason> node sdk-rs/harness/beta-wasm-release-guard.mjs held
//   node sdk-rs/harness/beta-wasm-release-guard.mjs fresh     <owner/repo> <tag> <sha>
//   node sdk-rs/harness/beta-wasm-release-guard.mjs create    <owner/repo> <tag> <sha>
//   node sdk-rs/harness/beta-wasm-release-guard.mjs certified <owner/repo> <sha>
//   node sdk-rs/harness/beta-wasm-release-guard.mjs published <owner/repo> <fingerprint>
//   node sdk-rs/harness/beta-wasm-release-guard.mjs superseded <owner/repo> <sha>
import { pathToFileURL } from 'node:url';

const FETCH_TIMEOUT_MS = 30_000;

/** Fetch a whole reply, headers and body, or fail naming the request that stalled. */
export const fetchText = async (url, init = {}, { fetchImpl = fetch, timeoutMs = FETCH_TIMEOUT_MS } = {}) => {
  const signal = AbortSignal.timeout(timeoutMs);
  try {
    const response = await fetchImpl(url, { ...init, signal });
    return { ok: response.ok, status: response.status, text: await response.text() };
  } catch (error) {
    if (!signal.aborted) throw error;
    throw new Error(`${init.method ?? 'GET'} ${url} did not finish within ${timeoutMs / 1000}s`, { cause: error });
  }
};

/** `api(method, path, body?)` resolves to `{ status, json }`; it never throws for an HTTP status. */
const absent = async (api, path, what) => {
  const { status } = await api('GET', path);
  if (status === 404) return;
  if (status === 200) throw new Error(`${what} already exists; releases are immutable, choose a new commit`);
  throw new Error(`${what} lookup returned HTTP ${status}; refusing to treat it as absent`);
};

const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const refPath = (repo, tag) => `/repos/${repo}/git/ref/tags/${encodeURIComponent(tag)}`;

/** A tag ref a failed run left behind: lightweight, at exactly `sha`. */
const isLeftoverTag = (ref, sha) => ref.json?.object?.type === 'commit' && ref.json.object.sha === sha;

/**
 * No release may exist yet. The tag must be absent, unless it is a lightweight tag at
 * exactly `sha`: a run that created it and failed before publishing may then resume.
 */
export const assertFreshTag = async ({ api, repo, tag, sha }) => {
  const ref = await api('GET', refPath(repo, tag));
  if (ref.status === 200) {
    if (!sha || !isLeftoverTag(ref, sha)) throw new Error(`tag ${tag} already exists; releases are immutable, choose a new commit`);
  } else if (ref.status !== 404) {
    throw new Error(`tag ${tag} lookup returned HTTP ${ref.status}; refusing to treat it as absent`);
  }
  await absent(api, `/repos/${repo}/releases/tags/${encodeURIComponent(tag)}`, `release ${tag}`);
};

/** Peel a tag ref reply to the commit it names, through any annotated tag objects. */
const peelRef = async ({ api, repo, tag, ref }) => {
  if (ref.status !== 200) throw new Error(`tag ${tag} lookup returned HTTP ${ref.status}`);
  let object = ref.json.object;
  for (let depth = 0; object?.type === 'tag'; depth += 1) {
    if (depth > 4) throw new Error(`tag ${tag} peels through too many tag objects`);
    const peeled = await api('GET', `/repos/${repo}/git/tags/${object.sha}`);
    if (peeled.status !== 200) throw new Error(`tag object for ${tag} returned HTTP ${peeled.status}`);
    object = peeled.json.object;
  }
  if (object?.type !== 'commit') throw new Error(`tag ${tag} does not name a commit`);
  return object.sha;
};

/** Resolve a tag ref to the commit it names, peeling an annotated tag object. */
export const peeledTarget = async ({ api, repo, tag }) =>
  peelRef({ api, repo, tag, ref: await api('GET', refPath(repo, tag)) });

// GitHub can answer 404 for a ref it just created: de45f62cbc4 got 201, then 404 on read-back.
const READ_BACK_WAITS_MS = [1000, 2000, 4000, 8000];

/** Read a just-created ref, retrying 404s; only a persistent 404 is returned as one. */
const readCreatedRef = async (api, path, sleep) => {
  let ref = await api('GET', path);
  for (const wait of READ_BACK_WAITS_MS) {
    if (ref.status !== 404) break;
    await sleep(wait);
    ref = await api('GET', path);
  }
  return ref;
};

/**
 * Create the lightweight tag at `sha`, then read it back; a mismatch fails before publishing.
 * If it already exists (422), only a lightweight tag at exactly `sha` is resumed. Resolves to
 * 'created' or 'resumed'.
 */
export const createAndVerifyTag = async ({ api, repo, tag, sha, sleep = pause }) => {
  if (!/^[0-9a-f]{40}$/.test(sha)) throw new Error('source must be a full commit SHA');
  const created = await api('POST', `/repos/${repo}/git/refs`, { ref: `refs/tags/${tag}`, sha });
  if (created.status === 422) {
    const existing = await api('GET', refPath(repo, tag));
    if (existing.status === 200 && isLeftoverTag(existing, sha)) return 'resumed';
    throw new Error(`creating tag ${tag} returned HTTP 422 and it is not a lightweight tag at ${sha}`);
  }
  if (created.status !== 201) throw new Error(`creating tag ${tag} returned HTTP ${created.status}`);
  const ref = await readCreatedRef(api, refPath(repo, tag), sleep);
  const target = await peelRef({ api, repo, tag, ref });
  if (target !== sha) throw new Error(`tag ${tag} names ${target}, not the source ${sha}`);
  return 'created';
};

const REQUIRED_JOB = 'Rust / required coverage';
// GitHub times out (502/504) listing a large re-run's jobs at 100 per page.
const JOBS_PER_PAGE = 50;
const LOOKUP_ATTEMPTS = 3;

/** A GET that retries GitHub's transient 5xx answers; other statuses return at once. */
const getWithRetry = async (api, path, sleep) => {
  for (let attempt = 1; ; attempt += 1) {
    const reply = await api('GET', path);
    if (reply.status < 500 || attempt === LOOKUP_ATTEMPTS) return reply;
    await sleep(2000 * attempt);
  }
};

/** A set RUST_BETA_HOLD variable stops every release, naming why. */
export const assertNotHeld = (hold) => {
  if (hold?.trim()) throw new Error(`beta wasm releases are held: ${hold.trim()}`);
};

/**
 * Require a Rust SDK push run on master with head_sha === sha, whose
 * "Rust / required coverage" job is completed with conclusion success.
 * #3489 relaxed whole-run completion; the run may still be in progress.
 */
export const assertCertified = async ({ api, repo, sha, sleep = pause }) => {
  if (!/^[0-9a-f]{40}$/.test(sha)) throw new Error('source must be a full commit SHA');
  const { status, json } = await getWithRetry(api, `/repos/${repo}/actions/workflows/rust.yml/runs?head_sha=${sha}&event=push&branch=master&per_page=20`, sleep);
  if (status !== 200) throw new Error(`Rust SDK run lookup returned HTTP ${status}`);
  const runs = (json?.workflow_runs ?? []).filter((run) => run.head_sha === sha && run.head_branch === 'master' && run.event === 'push');
  for (const run of runs) {
    for (let page = 1; page <= 10; page += 1) {
      const jobs = await getWithRetry(api, `/repos/${repo}/actions/runs/${run.id}/jobs?filter=latest&per_page=${JOBS_PER_PAGE}&page=${page}`, sleep);
      if (jobs.status !== 200) throw new Error(`Rust SDK jobs lookup returned HTTP ${jobs.status}`);
      const required = (jobs.json?.jobs ?? []).find((job) => job.name === REQUIRED_JOB);
      if (required) {
        if (required.status === 'completed' && required.conclusion === 'success') return;
        break;
      }
      if ((jobs.json?.jobs ?? []).length < JOBS_PER_PAGE) break;
    }
  }
  throw new Error(`no Rust SDK master push run for ${sha} with ${REQUIRED_JOB} success; refusing to publish uncertified source`);
};

const RELEASES_PER_PAGE = 100;

/**
 * The tag of the newest published beta release whose pin carries `fingerprint`, or undefined. Every
 * page is read: a day can bring more than 30 releases, and a commit may be packed days later.
 */
export const publishedFingerprint = async ({ api, repo, fingerprint, fetchImpl = fetch }) => {
  for (let page = 1; ; page += 1) {
    const { status, json } = await api('GET', `/repos/${repo}/releases?per_page=${RELEASES_PER_PAGE}&page=${page}`);
    if (status !== 200) throw new Error(`release listing returned HTTP ${status}`);
    const pins = (json ?? []).flatMap((release) => {
      if (release.draft || !/^rust-beta-wasm-[0-9a-f]{11}$/.test(release.tag_name ?? '')) return [];
      const asset = release.assets?.find((candidate) => candidate.name === 'rust-beta-wasm.pin.json');
      if (!asset) return [];
      const response = fetchText(asset.browser_download_url, { redirect: 'follow' }, { fetchImpl });
      // Read below in order; one behind a match is never awaited, so its failure is no crash.
      response.catch(() => {});
      return [{ tag: release.tag_name, response }];
    });
    for (const { tag, response } of pins) {
      const { ok, status: pinStatus, text } = await response;
      if (!ok) throw new Error(`${tag} pin returned HTTP ${pinStatus}`);
      if (JSON.parse(text).inputs?.fingerprint === fingerprint) return tag;
    }
    if ((json ?? []).length < RELEASES_PER_PAGE) return undefined;
  }
};

/**
 * The tag of a published beta release built from a descendant of `sha`, or undefined. A slow
 * master run that finishes after a newer commit was released must not publish older source.
 */
export const supersededBy = async ({ api, repo, sha }) => {
  if (!/^[0-9a-f]{40}$/.test(sha)) throw new Error('source must be a full commit SHA');
  const { status, json } = await api('GET', `/repos/${repo}/releases?per_page=30`);
  if (status !== 200) throw new Error(`release listing returned HTTP ${status}`);
  for (const release of json ?? []) {
    const tag = release.tag_name ?? '';
    if (release.draft || !/^rust-beta-wasm-[0-9a-f]{11}$/.test(tag)) continue;
    const compare = await api('GET', `/repos/${repo}/compare/${sha}...${encodeURIComponent(tag)}?per_page=1`);
    if (compare.status !== 200) throw new Error(`comparing ${sha} with ${tag} returned HTTP ${compare.status}`);
    if (compare.json?.status === 'ahead') return tag;
  }
  return undefined;
};

const githubApi = (token) => async (method, path, body) => {
  const { status, text } = await fetchText(`https://api.github.com${path}`, {
    method,
    headers: {
      Authorization: `Bearer ${token}`,
      Accept: 'application/vnd.github+json',
      'X-GitHub-Api-Version': '2022-11-28',
      ...(body ? { 'Content-Type': 'application/json' } : {}),
    },
    body: body ? JSON.stringify(body) : undefined,
  });
  return { status, json: text ? JSON.parse(text) : null };
};

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) {
  const [mode, repo, ...args] = process.argv.slice(2);
  const token = process.env.GH_TOKEN;
  try {
    assertNotHeld(process.env.RUST_BETA_HOLD);
    if (mode === 'held') process.exit(0);
    if (!token) throw new Error('GH_TOKEN is required; an unauthenticated 404 is not proof of absence');
    const api = githubApi(token);
    if (mode === 'fresh') await assertFreshTag({ api, repo, tag: args[0], sha: args[1] });
    else if (mode === 'create') {
      if ((await createAndVerifyTag({ api, repo, tag: args[0], sha: args[1] })) === 'resumed')
        console.log(`tag ${args[0]} already names ${args[1]} with no release; resuming without moving it`);
    }
    else if (mode === 'certified') await assertCertified({ api, repo, sha: args[0] });
    else if (mode === 'published') console.log((await publishedFingerprint({ api, repo, fingerprint: args[0] })) ?? '');
    else if (mode === 'superseded') console.log((await supersededBy({ api, repo, sha: args[0] })) ?? '');
    else throw new Error(`unknown mode ${mode}`);
  } catch (error) {
    console.error(`beta wasm release guard: ${error.message}`);
    process.exit(1);
  }
}
