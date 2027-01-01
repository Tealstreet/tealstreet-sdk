// Only the output of a successful invocation is eligible for public upload.
const fs = require('node:fs');
const path = require('node:path');
const { VALID_EXCHANGES } = require('../config/exchangeLists.js');

// The scenario registry lands independently. Older checkouts get numbered
// labels instead of trusting arbitrary test titles from a runner.
const registry = path.resolve(__dirname, '../config/scenarios.js');
const titles = new Set(fs.existsSync(registry) ? require(registry).TEST_NAMES : []);

function httpFailures(requests) {
  if (!Array.isArray(requests)) return '';
  const statuses = requests.map((r) => r?.status).filter((s) => Number.isInteger(s) && s >= 400 && s <= 599);
  return statuses.length ? 'HTTP ' + [...new Set(statuses)].slice(0, 5).join(', ') : '';
}

function loadFailure(diagnostic) {
  const phase = ['env', 'auth', 'visit', 'load'].includes(diagnostic.phase) ? diagnostic.phase : 'unknown';
  const missing = ['balance', 'orders', 'positions', 'markets', 'tickers'].filter(
    (flag) => diagnostic.loadingFlags?.[flag] === false,
  );
  const reasons = [
    missing.length && 'Waiting for ' + missing.join(', '),
    diagnostic.orderbookSpinning === true && 'Order book still loading',
    httpFailures(diagnostic.failedRequests),
  ].filter(Boolean);
  return { phase, failureReason: reasons.join(' / ') || 'Setup failed' };
}

// Only return fixed categories, never the original diagnostic or a regex capture.
function testFailure(error, requests) {
  const reasons = [httpFailures(requests)];
  if (typeof error === 'string') {
    if (/refusing cleanup/i.test(error)) reasons.push('Cleanup safety check refused');
    else if (/timed out|timeout/i.test(error)) reasons.push('Timeout');
    else if (/assertionerror|expected /i.test(error)) reasons.push('Assertion failed');
  }
  return reasons.filter(Boolean).join(' / ');
}

// Public artifacts must not contain arbitrary strings. A response may already
// have been truncated, escaped or encoded before Cypress writes it to disk.
function publicResult(raw, exchange) {
  const data = JSON.parse(raw);
  const { totalPassed, totalFailed, totalBlocked = 0 } = data;
  if (
    data.exchange !== exchange ||
    ![totalPassed, totalFailed, totalBlocked].every((n) => Number.isSafeInteger(n) && n >= 0)
  )
    throw new Error('Invalid result');
  const seen = new Set();
  const tests = data.tests.map(({ name, state, duration, blockedReason, error }, index) => {
    if (!['passed', 'failed', 'blocked', 'pending', 'skipped'].includes(state)) throw new Error('Invalid test state');
    if (typeof name !== 'string' || !name.trim() || seen.has(name)) throw new Error('Invalid test title');
    seen.add(name);
    const requests = data.testFailureDiagnostics?.[name + '__failedHttp'];
    const reason = state === 'failed' && testFailure(error, requests);
    return {
      ...(reason ? { error: reason } : {}),
      name: titles.has(name) ? name : 'Test ' + (index + 1),
      state,
      duration: Number.isSafeInteger(duration) && duration >= 0 ? duration : 0,
      ...(['spec aborted after prior failure', 'beforeEach/before failed'].includes(blockedReason)
        ? { blockedReason }
        : {}),
    };
  });
  return JSON.stringify({
    exchange,
    totalPassed,
    totalFailed,
    totalBlocked,
    tests,
    ...(data.loadFailureDiagnostics ? { loadFailureDiagnostics: loadFailure(data.loadFailureDiagnostics) } : {}),
    ...(data.partial ? { partial: true } : {}),
    ...(data.transportFailureReason ? { transportFailureReason: 'Transport failure' } : {}),
  });
}

function publicLog(raw) {
  // Keep the event timeline without messages, request URLs or response bodies.
  const events = raw.match(
    /^\[\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z\] \[(?:REST|PRIVATEWS|PRIVATEWSSUB|HTTPREQUEST|HTTPRESPONSE|EXCHANGEERROR|EXCHANGEWARNING|ERROR|DIAGNOSTIC)\]/gm,
  );
  return (events || []).join('\n');
}

function stageArtifacts(web, exchange, output) {
  if (!VALID_EXCHANGES.includes(exchange)) throw new Error('Invalid exchange');
  // Never reuse an earlier staging directory or copy arbitrary filenames.
  fs.mkdirSync(output);
  for (const [dir, name] of [
    ['results', exchange + '.json'],
    ['logs', exchange + '-api.log'],
  ]) {
    const file = path.join(web, 'cypress', dir, name);
    const stat = fs.lstatSync(file, { throwIfNoEntry: false });
    if (!stat) {
      if (dir === 'results') {
        console.warn('Cypress did not produce a result file. Check runner setup and browser startup.');
      }
      continue;
    }
    if (!stat.isFile()) throw new Error('Unexpected artifact type');
    const raw = fs.readFileSync(file, 'utf8');
    const text = dir === 'results' ? publicResult(raw, exchange) : publicLog(raw);
    fs.mkdirSync(path.join(output, dir));
    fs.writeFileSync(path.join(output, dir, name), text, { flag: 'wx' });
    if (dir === 'results') console.log('E2E summary', text);
  }
}

if (require.main === module) {
  try {
    stageArtifacts(process.cwd(), process.env.EXCHANGE, process.argv[2]);
  } catch {
    // Parser exceptions can contain excerpts of the raw diagnostic.
    console.error('Cannot safely stage E2E artifacts. Skipping public uploads.');
    process.exitCode = 1;
  }
}
module.exports = { stageArtifacts };
