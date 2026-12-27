import { preprocessCommand, type ExchangeLike, type PreprocessStore } from '@tealstreet/cli-core';
import { commandRegistry } from '../../../packages/cli-core/src/commands/CommandRegistry';
import { ensureCommandsRegistered } from '../../../packages/cli-core/src/commands/CommandExecutor';
import { marketRefusal, resolveMarketSymbol } from '../../../packages/cli-core/src/utils/resolveMarketSymbol';

const PRICE_WAIT_MS = 10_000;
const PRICE_POLL_MS = 50;

// Commands that refuse to run without the market's last price. Anything that cancels,
// closes or only reads must stay off these lists: it may never wait for a price.
const PRICED_COMMANDS = new Set(['buy', 'sell', 'scale', 'swarm', 'stop', 'trail', 'be', 'max']);
const PRICED_SUBCOMMANDS: Record<string, readonly string[]> = {
  chase: ['buy', 'sell'],
  twap: ['buy', 'sell', 'chase'],
};

const words = (command: string) => command.trim().split(/\s+/);

function needsPrice(command: string): boolean {
  const [head = '', subcommand = ''] = words(command);
  const name = commandRegistry.find(head)?.name ?? '';
  return PRICED_COMMANDS.has(name) || !!PRICED_SUBCOMMANDS[name]?.includes(subcommand.toLowerCase());
}

type WaitableExchange = ExchangeLike & { isEngineDead?: boolean };

export interface PriceWait {
  /** Before the key checks: waits when nothing in the chain can run without a price. */
  beforeChain(chain: string): Promise<void>;
  /** Before one step: covers an order that follows a step which must not wait. */
  beforeStep(command: string): Promise<void>;
}

/**
 * An account is ready before its first prices arrive, so a one-shot order that ran at
 * once was refused with no price to size it. One run shares one 10 second budget.
 */
export function createPriceWait(
  exchange: WaitableExchange,
  options: { symbol: () => string; store: PreprocessStore; warn: (message: string) => void },
): PriceWait {
  let deadline: number | undefined;
  const warned = new Set<string>();

  const marketsOf = (command: string): string[] => {
    const resolve = (word: string) => {
      const found = word.split(',').map((part) => resolveMarketSymbol(exchange, part));
      return found.every((symbol) => symbol !== undefined) ? (found as string[]) : undefined;
    };
    const args = words(command).slice(1);
    // The command refuses a market the user did not type; waiting for the focused one's price first only delays that.
    if (args.some((word) => word.split(',').some((part) => marketRefusal(exchange, part)))) return [];
    const named = args
      .map(resolve)
      .filter((symbols) => symbols !== undefined);
    return named[0] ?? resolve(options.symbol()) ?? [options.symbol()];
  };
  const unpriced = (markets: string[]) =>
    markets.filter((symbol) => !exchange.store?.tickers?.find((ticker) => ticker.symbol === symbol)?.last);
  const stopped = () => exchange.isDisposed || exchange.isEngineDead || (exchange.authFailureStreak ?? 0) > 0;

  const waitFor = async (markets: string[]) => {
    const ready = () => exchange.store?.loaded?.tickers || unpriced(markets).length === 0;
    if (ready() || stopped()) return;
    deadline ??= Date.now() + PRICE_WAIT_MS;
    while (!ready() && !stopped() && Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, PRICE_POLL_MS));
    }
    if (ready() || stopped()) return;
    const missing = unpriced(markets).filter((symbol) => !warned.has(symbol));
    if (missing.length === 0) return;
    missing.forEach((symbol) => warned.add(symbol));
    options.warn(`No price for ${missing.join(', ')} after ${PRICE_WAIT_MS / 1000} seconds. Orders may be refused.`);
  };

  /** Substitution runs over the whole chain first, so a `$last` anywhere needs the price before any step. */
  const inspect = (chain: string): { readsPrices: boolean; first: string[] } => {
    let readsPrices = false;
    const store = Object.create(exchange.store ?? null, {
      tickers: {
        get: () => {
          readsPrices = true;
          return exchange.store?.tickers;
        },
      },
    });
    const probe: ExchangeLike = Object.create(exchange, {
      store: { value: store },
      syncAccountState: { value: () => exchange.syncAccountState?.() },
    });
    try {
      const { steps } = preprocessCommand(chain, { exchange: probe, symbol: options.symbol(), store: options.store });
      const barrier = steps.findIndex((step, index) => index > 0 && step.awaitPrior);
      return { readsPrices, first: steps.slice(0, barrier < 0 ? undefined : barrier).map((step) => step.command) };
    } catch {
      // The run reports a bad chain itself; only a missing price is worth waiting for.
      return { readsPrices, first: [] };
    }
  };

  return {
    async beforeChain(chain) {
      ensureCommandsRegistered();
      const { readsPrices, first } = inspect(chain);
      if (readsPrices) return waitFor(marketsOf(''));
      if (first.length > 0 && first.every(needsPrice)) await waitFor([...new Set(first.flatMap(marketsOf))]);
    },
    async beforeStep(command) {
      if (!needsPrice(command)) return;
      await waitFor(marketsOf(command));
      if ((exchange.authFailureStreak ?? 0) > 0) throw new Error('The exchange rejected this API key.');
    },
  };
}
