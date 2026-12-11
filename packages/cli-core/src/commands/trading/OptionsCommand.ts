import type { AccountGreeks, OptionChainRow, OptionChainSummary, OptionRight } from '@tealstreet/safe-cex/src/types';
import {
  readAccountGreeks,
  readOptionChain,
  readOptionChains,
} from '@tealstreet/script-api-core/src/options/optionReads';

import { BaseCommand } from '../BaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { cell, renderTable, type TableRow } from '../../table';

const DAY_MS = 86_400_000;
const DASH = '—';

/** A venue number for display; null, absent and non-finite all read as unknown. */
const num = (value: number | null | undefined): string =>
  value === null || value === undefined || !Number.isFinite(value) ? DASH : String(Number(value.toPrecision(6)));

/** A quote price, where zero means the venue published none. */
const quote = (value: number | null | undefined): string => (value ? num(value) : DASH);

const percent = (fraction: number | null | undefined): string =>
  fraction === null || fraction === undefined || !Number.isFinite(fraction) ? DASH : `${(fraction * 100).toFixed(1)}%`;

const isoDate = (ms: number): string => new Date(ms).toISOString().slice(0, 10);

/**
 * `YYYY-MM-DD` (UTC) or epoch milliseconds, matched to a listed expiry. A date
 * matches the expiry on that UTC day, because venues settle at different times
 * of day and the user should not have to know which.
 */
const resolveExpiry = (input: string, listed: readonly number[]): number => {
  const asNumber = Number(input);
  if (/^\d+$/.test(input) && Number.isFinite(asNumber)) {
    if (!listed.includes(asNumber)) throw new Error(`No listed expiry at ${input}. Listed: ${describe(listed)}`);
    return asNumber;
  }
  if (!/^\d{4}-\d{2}-\d{2}$/.test(input))
    throw new Error(`--expiry takes YYYY-MM-DD or epoch milliseconds, not "${input}"`);
  const dayStart = Date.parse(`${input}T00:00:00Z`);
  const match = listed.find((expiry) => expiry >= dayStart && expiry < dayStart + DAY_MS);
  if (match === undefined) throw new Error(`No listed expiry on ${input}. Listed: ${describe(listed)}`);
  return match;
};

const describe = (expiries: readonly number[]): string =>
  expiries.length === 0 ? 'none' : expiries.map(isoDate).join(', ');

const parseStrike = (value: string | undefined, flag: string): number | undefined => {
  if (value === undefined) return undefined;
  const strike = Number(value);
  if (!Number.isFinite(strike) || strike < 0) throw new Error(`--${flag} must be a strike price, not "${value}"`);
  return strike;
};

/**
 * `options chains`, `options chain <underlying>` and `options greeks`.
 *
 * Read-only. The rows come from the same `optionReads` helpers scripts and the
 * Agent reach through `createCoreAdapter`, so an account without option markets
 * refuses here exactly as it does there. Orders on an option use the ordinary
 * `buy` / `sell` commands with the option symbol, plus `--iv` to price by
 * implied volatility.
 */
export class OptionsCommand extends BaseCommand {
  readonly name = 'options';
  readonly description = 'Option chains, one chain, and account greeks';
  readonly category = CommandCategory.Trading;
  readonly aliases: string[] = [];
  readonly examples = [
    'options chains',
    'options chain BTC',
    'options chain BTC --expiry 2026-12-26 --right call --min 90000 --max 110000',
    'options chain ETH --chain ETH-USD',
    'options greeks',
  ];
  readonly requiresConnection = true;

  async execute(ctx: CommandContext): Promise<CommandResult> {
    const exchange = ctx.exchange;
    if (!exchange) return this.error('Not connected to exchange');
    const account = ctx.accountName ?? exchange.name;
    const sub = this.getArg(ctx, 1)?.toLowerCase();
    try {
      switch (sub) {
        case 'chains':
          return this.showChains(ctx, await readOptionChains(exchange, account));
        case 'chain':
          return await this.showChain(ctx, account);
        case 'greeks':
          return this.showGreeks(ctx, await readAccountGreeks(exchange, account));
        default:
          return this.error(`Usage: ${this.examples.slice(0, 2).join(' | ')} | options greeks`);
      }
    } catch (error) {
      return this.error(error instanceof Error ? error.message : String(error));
    }
  }

  private showChains(ctx: CommandContext, chains: readonly OptionChainSummary[]): CommandResult {
    if (chains.length === 0) {
      this.printInfo(ctx, 'No option chains listed on this account');
      return this.success();
    }
    const rows: TableRow[] = chains.map((chain) => ({
      cells: [
        cell(chain.chain, 'cyan'),
        cell(chain.underlying),
        cell(chain.index),
        cell(chain.premiumAsset),
        cell(chain.settleAsset),
        cell(String(chain.expiries.length), 'none', 'right'),
        cell(chain.expiries.length > 0 ? isoDate(chain.expiries[0]) : DASH),
      ],
    }));
    this.print(ctx, [
      renderTable({
        columns: [
          { header: 'Chain', width: 14 },
          { header: 'Underlying', width: 10 },
          { header: 'Index', width: 12 },
          { header: 'Premium', width: 8 },
          { header: 'Settle', width: 8 },
          { header: 'Expiries', width: 8, align: 'right' },
          { header: 'Next', width: 10 },
        ],
        rows,
      }),
    ]);
    return this.success();
  }

  private async showChain(ctx: CommandContext, account: string): Promise<CommandResult> {
    const exchange = ctx.exchange!;
    // parseArgs reads a flag with no value as `true`; a filter the user typed must not vanish.
    const bare = ['chain', 'expiry', 'right', 'min', 'max'].find((flag) => ctx.args[flag] === true);
    if (bare) return this.error(`--${bare} needs a value`);
    const underlying = this.getArg(ctx, 2)?.toUpperCase();
    if (!underlying) return this.error('Usage: options chain <underlying> [--chain id] [--expiry YYYY-MM-DD]');
    const chain = this.getOption(ctx, 'chain');
    const right = this.getOption(ctx, 'right')?.toLowerCase();
    if (right !== undefined && right !== 'call' && right !== 'put') return this.error('--right must be call or put');
    const strikeMin = parseStrike(this.getOption(ctx, 'min'), 'min');
    const strikeMax = parseStrike(this.getOption(ctx, 'max'), 'max');

    // The catalogue answers which expiries exist, so an omitted --expiry can
    // default to the nearest one instead of printing a whole chain.
    const listed = (await readOptionChains(exchange, account))
      .filter((summary) => summary.underlying === underlying && (chain === undefined || summary.chain === chain))
      .flatMap((summary) => summary.expiries);
    const expiries = [...new Set(listed)].sort((a, b) => a - b);
    if (expiries.length === 0) {
      return this.error(`No option chain for ${underlying}${chain ? ` (${chain})` : ''} on this account`);
    }
    const expiryOption = this.getOption(ctx, 'expiry');
    const expiry = expiryOption
      ? resolveExpiry(expiryOption, expiries)
      : (expiries.find((candidate) => candidate >= Date.now()) ?? expiries[expiries.length - 1]);

    const rows = await readOptionChain(
      exchange,
      { underlying, chain, expiry, right: right as OptionRight | undefined, strikeMin, strikeMax },
      account,
    );
    this.printInfo(
      ctx,
      `${underlying}${chain ? ` ${chain}` : ''} expiring ${isoDate(expiry)} (${rows.length} markets)`,
    );
    if (rows.length > 0) this.print(ctx, [renderChain(rows)]);
    return this.success();
  }

  private showGreeks(ctx: CommandContext, greeks: readonly AccountGreeks[]): CommandResult {
    if (greeks.length === 0) {
      this.printInfo(ctx, 'No account greeks reported');
      return this.success();
    }
    const rows: TableRow[] = greeks.map((row) => ({
      cells: [
        cell(row.underlying, 'cyan'),
        cell(num(row.delta), 'none', 'right'),
        cell(num(row.gamma), 'none', 'right'),
        cell(num(row.vega), 'none', 'right'),
        cell(num(row.theta), 'none', 'right'),
        cell(num(row.rho), 'none', 'right'),
        cell(row.convention, row.convention === 'unmeasured' ? 'yellow' : 'none'),
        cell(row.units, 'dim'),
      ],
    }));
    this.print(ctx, [
      renderTable({
        columns: [
          { header: 'Underlying', width: 10 },
          { header: 'Delta', width: 10, align: 'right' },
          { header: 'Gamma', width: 10, align: 'right' },
          { header: 'Vega', width: 10, align: 'right' },
          { header: 'Theta', width: 10, align: 'right' },
          { header: 'Rho', width: 10, align: 'right' },
          { header: 'Convention', width: 10 },
          { header: 'Units', width: 24 },
        ],
        rows,
        footer: `${DASH} is unpublished, not zero. An unmeasured convention has no established scale.`,
        footerStyle: 'dim',
      }),
    ]);
    return this.success();
  }
}

export const renderChain = (rows: readonly OptionChainRow[]): string => {
  const sorted = [...rows].sort(
    (a, b) =>
      (a.market.option?.strike ?? 0) - (b.market.option?.strike ?? 0) ||
      (a.market.option?.right ?? '').localeCompare(b.market.option?.right ?? ''),
  );
  return renderTable({
    columns: [
      { header: 'Symbol', width: 28 },
      { header: 'Strike', width: 10, align: 'right' },
      { header: 'Right', width: 5 },
      { header: 'Bid', width: 10, align: 'right' },
      { header: 'Ask', width: 10, align: 'right' },
      { header: 'Mark', width: 10, align: 'right' },
      { header: 'Mark IV', width: 8, align: 'right' },
      { header: 'Delta', width: 8, align: 'right' },
    ],
    rows: sorted.map(({ market, ticker }) => ({
      cells: [
        cell(market.symbol),
        cell(num(market.option?.strike), 'none', 'right'),
        cell(market.option?.right ?? DASH, market.option?.right === 'put' ? 'red' : 'green'),
        cell(quote(ticker.bid), 'none', 'right'),
        cell(quote(ticker.ask), 'none', 'right'),
        cell(quote(ticker.mark), 'none', 'right'),
        cell(percent(ticker.option?.markIv), 'none', 'right'),
        cell(num(ticker.option?.greeks?.delta), 'none', 'right'),
      ],
    })),
  });
};
