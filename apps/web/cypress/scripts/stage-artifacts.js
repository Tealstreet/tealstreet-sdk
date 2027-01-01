// Only the output of a successful invocation is eligible for public upload.
const fs = require('node:fs');
const path = require('node:path');
const { VALID_EXCHANGES } = require('../config/exchangeLists.js');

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
  const spec = fs.readFileSync(path.resolve(__dirname, '../e2e/spec.cy.ts'), 'utf8');
  const titles = new Set([...spec.matchAll(/^\s*it\('([^']+)'/gm)].map((m) => m[1]));
  const tests = data.tests.map(({ name, state, duration, blockedReason }, index) => {
    if (!['passed', 'failed', 'blocked', 'pending', 'skipped'].includes(state)) throw new Error('Invalid test state');
    return {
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
    if (!stat) continue;
    if (!stat.isFile()) throw new Error('Unexpected artifact type');
    const raw = fs.readFileSync(file, 'utf8');
    const text = dir === 'results' ? publicResult(raw, exchange) : publicLog(raw);
    fs.mkdirSync(path.join(output, dir));
    fs.writeFileSync(path.join(output, dir, name), text, { flag: 'wx' });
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
