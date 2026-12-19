/**
 * Test data: TEAL-566's copyable TradingView alert messages and the CLI's TradingView recipe,
 * filled in as TradingView sends them (`{{ticker}}`, `{{close}}`, `{{strategy.order.action}}`).
 * The router's front door needs every one classified (TEAL-656), so a refusal here is a failing test.
 */

export const TEAL_566_TICKERS = ['BTCUSDT.P', 'BINANCE:BTCUSDT.P', 'BTCUSDT', 'BYBIT:BTCUSDT.P'] as const;

export const TEAL_566_TEMPLATES = [
  'buy $100 {{ticker}}',
  'sell $100 {{ticker}}',
  'buy $100 {{ticker}} at {{close}} po',
  'buy $100 {{ticker}} at {{close}} po stop $last -1%',
  'close longs; buy $500 {{ticker}}',
  '{{strategy.order.action}} $100 {{ticker}}',
] as const;

/** `apps/documentation/cli/recipes/webhook-from-tradingview.md`. */
export const CLI_TRADINGVIEW_RECIPE = 'close longs; buy $500 BTCUSDT';

/** TEAL-566's description writes `buy {{ticker}} 0.01`; the CLI takes no plain size (Phase 0 decision 1). */
export const TEAL_566_PLAIN_SIZE_EXAMPLE = 'buy BTCUSDT.P 0.01';

export const TEAL_566_CLOSE = '48210.5';

export function fillTeal566(template: string, ticker: string, action: 'buy' | 'sell'): string {
  return template
    .replaceAll('{{ticker}}', ticker)
    .replaceAll('{{close}}', TEAL_566_CLOSE)
    .replaceAll('{{strategy.order.action}}', action);
}

/** Every copyable example, filled for every ticker form and strategy action. */
export const TEAL_566_FILLED: readonly string[] = [
  ...new Set([
    ...TEAL_566_TEMPLATES.flatMap((template) =>
      TEAL_566_TICKERS.flatMap((ticker) =>
        (['buy', 'sell'] as const).map((action) => fillTeal566(template, ticker, action)),
      ),
    ),
    CLI_TRADINGVIEW_RECIPE,
  ]),
];
