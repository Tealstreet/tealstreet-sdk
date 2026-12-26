import { readFileSync } from 'node:fs';
import { join } from 'node:path';

import { describe, expect, it, vi } from 'vitest';

import { type PlaceOrderOpts, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import type { ExchangeLike } from '../../types';
import type { Command, CommandContext } from '../Command';
import { BuyCommand } from './BuyCommand';
import { CloseCommand } from './CloseCommand';
import { ScaleCommand } from './ScaleCommand';
import { SellCommand } from './SellCommand';
import { StopCommand } from './StopCommand';
import { SwarmCommand } from './SwarmCommand';

// The hosted commands read the same table (sdk-rs/algos/exec/tests/contract_sizes.rs), so a size typed on a
// server-run account sends the contracts it sends here (TEAL-1210).
interface ListedMarket {
  venue: string;
  name: string;
  last: number;
  contractSize: number;
  /** As the venue publishes it: MEXC's is in coins. */
  step: number;
  isInverse?: boolean;
  /** Contracts held long. */
  held: number;
  free: number;
  /** A command and the contracts it sends; none when it is refused. */
  cases: [command: string, contracts: number[]][];
}
const table: ListedMarket[] = JSON.parse(
  readFileSync(join(__dirname, '../../../../../sdk-rs/algos/exec/tests/data/contract-sizes.json'), 'utf8'),
);
const commands: Record<string, new () => Command> = {
  buy: BuyCommand,
  sell: SellCommand,
  close: CloseCommand,
  scale: ScaleCommand,
  stop: StopCommand,
  swarm: SwarmCommand,
};

const run = async (listed: ListedMarket, text: string): Promise<number[]> => {
  const { venue, last, contractSize, step, isInverse, held, free } = listed;
  const sent: number[] = [];
  const quoteValue = isInverse ? held * contractSize : held * contractSize * last;
  const exchange = {
    name: venue,
    store: {
      loaded: { positions: true, positionsComplete: true },
      markets: [
        {
          id: 'COIN',
          symbol: 'COINUSDT',
          base: 'COIN',
          quote: isInverse ? 'USD' : 'USDT',
          contractSize,
          isInverse,
          reduceOnlyMarket: true,
          precision: { amount: step, price: 0.00001 },
          limits: { amount: { min: 0, max: 1e12 }, leverage: { min: 1, max: 100 } },
        },
      ],
      tickers: [{ symbol: 'COINUSDT', last, mark: last, bid: last, ask: last }],
      orders: [],
      positions: [
        {
          symbol: 'COINUSDT',
          side: PositionSide.Long,
          positionMode: PositionMode.OneWay,
          contracts: isInverse ? quoteValue / last : held * contractSize,
          notional: quoteValue,
          leverage: 1,
        },
      ],
      balance: { free, total: free, used: 0, upnl: 0 },
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrder: vi.fn(async ({ amount }: PlaceOrderOpts) => [String(sent.push(amount))]),
    placeOrders: vi.fn(async (orders: PlaceOrderOpts[]) => orders.map(({ amount }) => String(sent.push(amount)))),
  } as unknown as ExchangeLike;
  const args = text.split(' ');
  const print = vi.fn();
  const context = {
    raw: text,
    args: { _: args },
    symbol: 'COINUSDT',
    accountName: 'a',
    exchange,
    adapter: { print, printInfo: print, printError: print, printSuccess: print, printWarning: print },
  } as unknown as CommandContext;
  // A refusal is thrown or returned; either way nothing is sent.
  await new commands[args[0]]().execute(context).catch(() => undefined);
  return sent;
};

describe.each(table)('$name', (listed) => {
  it.each(listed.cases)('%s', async (command, contracts) => {
    expect(await run(listed, command)).toEqual(contracts);
  });
});
