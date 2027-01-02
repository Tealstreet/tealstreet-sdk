// Keep the spec's literal selectors and Mocha titles readable. SDK CI checks
// this registry and the manual workflow choices against those declarations.
const scenarios = {
  'bad-api-key': 'Bad API Key — error message and bounded reconnects',
  'add-api-key': 'Add API Key — good and bad credentials via UI form',
  'load-balance': 'Load Balance',
  'place-market-orders': 'Place Market Orders',
  'position-flip': 'Flip position through zero in a single order',
  'partial-closes': 'Close a position in thirds',
  'place-limit-orders': 'Place Limit Orders with GTC, Post',
  'position-mode': 'Test Position Mode, Margin Type and Leverage',
  'reduce-orders': 'Test reduce orders and opening position',
  'hedge-mode': 'Test Hedge Mode Behavior',
  'bracket-orders': 'Place Bracket Orders',
  'margin-slider': 'Test Margin Slider',
  'stop-orders': 'Place stop orders with partial, full close, all trigger types',
};

const VALID_TESTS = ['all', ...Object.keys(scenarios)];

function validateScenarios(input, venues) {
  const keys = input.split(',').map((key) => key.trim());
  if (
    keys.some((key) => !VALID_TESTS.includes(key)) ||
    new Set(keys).size !== keys.length ||
    (keys.includes('all') && keys.length !== 1)
  ) {
    throw new Error('Invalid test selection. Available tests: ' + VALID_TESTS.join(', '));
  }
  if (keys.some((key) => ['position-flip', 'partial-closes'].includes(key))) {
    const configs = require('./exchanges.js');
    const supported = Object.keys(configs).filter((venue) => configs[venue]?.supportsPositionFlip === true);
    if (!venues.length || venues.some((venue) => !supported.includes(venue))) {
      throw new Error('For this scenario select only these exchanges: ' + supported.join(', '));
    }
  }
  return keys.join(',');
}

// A missing value must not silently turn a targeted run into every scenario.
function selectTests(args, venues, fallback) {
  const flags = args.filter((arg) => arg === '--tests' || arg.startsWith('--tests='));
  if (!flags.length) return fallback === undefined ? undefined : validateScenarios(fallback, venues);
  if (flags.length !== 1 || flags[0] !== '--tests') throw new Error('Invalid test selection. Use --tests once.');
  return validateScenarios(args[args.indexOf('--tests') + 1] ?? '', venues);
}

module.exports = { VALID_TESTS, TEST_NAMES: Object.values(scenarios), selectTests };

if (require.main === module) {
  validateScenarios(process.env.SCENARIO || 'all', JSON.parse(process.env.MATRIX));
}
