// Derived exchange lists from exchanges.js — the single definition of what
// `--exchanges all` / the CI `all` matrix means. Both the local runners and
// the e2e workflow (mirrors/tealstreet-sdk/.github/workflows/e2e.yml) read this so the two cannot drift apart.

const exchangeConfigs = require('./exchanges.js');

const VALID_EXCHANGES = Object.keys(exchangeConfigs).filter((k) => !k.startsWith('_'));
const DEFAULT_EXCHANGES = VALID_EXCHANGES;

// The workflow concurrency group serializes runs, not jobs inside a matrix.
function selectExchanges(input) {
  const names = input.trim() === 'all' ? [...DEFAULT_EXCHANGES] : input.split(',').map((name) => name.trim());
  if (!names.length || names.some((name) => !VALID_EXCHANGES.includes(name))) {
    throw new Error('Expected a nonempty list of configured exchanges');
  }
  if (new Set(names).size !== names.length) throw new Error('Duplicate exchange in E2E selection');
  return names;
}

module.exports = { VALID_EXCHANGES, DEFAULT_EXCHANGES, selectExchanges };
