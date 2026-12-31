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

module.exports = {
  VALID_TESTS: ['all', ...Object.keys(scenarios)],
  TEST_NAMES: Object.values(scenarios),
};
