// `spike`: the synced spike rules, their firings and who runs them (TEAL-1316). It edits rules and decides nothing.

import type { ExchangeLike } from '@tealstreet/cli-core';
import type { ExchangeName, Market } from '@tealstreet/safe-cex/src/types';
import type { SpikeStanding } from '@tealstreet/script-api-core/src/order/spikeTriggers/engine';
import type { SpikeAccountFacts } from '@tealstreet/script-api-core/src/order/spikeTriggers/rules';
import type {
  SpikeFirings,
  SpikeRule,
  SpikeRuleDraft,
  SpikeTriggersSetting,
} from '@tealstreet/script-api-core/src/order/spikeTriggers/types';
import type { AutoStopPrinter } from '../auto-stop/commands';
import type { SpikeClauses } from './grammar';

import { marketRefusal, resolveMarketSymbol } from '@tealstreet/cli-core/src/utils/resolveMarketSymbol';
import { exchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';
import { tradfiPreflightMessage } from '@tealstreet/safe-cex/src/instrument-class/describe';
import { classifyMarket } from '@tealstreet/safe-cex/src/instrument-class/resolve';
import { attachesStopOnResting } from '@tealstreet/script-api-core/src/order/enforcedRiskPlannedStopVenues';
import {
  exchangeProvesFills,
  publishesLastTrade,
} from '@tealstreet/script-api-core/src/order/spikeTriggers/accountView';
import { stopStartsOnlyWhenWhole } from '@tealstreet/script-api-core/src/order/spikeTriggers/filledPartStop';
import {
  armSpikeRule,
  disarmSpikeRule,
  hasRoomForSpikeRule,
  isReadableSpikeRule,
  saveSpikeDraft,
  spikeArmProblem,
  spikeRuleId,
  spikeRuleState,
  spikeSaveProblem,
  storedSpikeRules,
  withoutSpikeRule,
  withSpikeRule,
} from '@tealstreet/script-api-core/src/order/spikeTriggers/rules';
import {
  formatSpikeDuration,
  spikeProblemText,
  spikeRuleSummary,
} from '@tealstreet/script-api-core/src/order/spikeTriggers/ruleText';
import { getAuthState } from '../auth';
import { autoStopActive } from '../auto-stop';
import { autoStopLeaseKey } from '../auto-stop/lease';
import { BRAND } from '../brand';
import { getAccount } from '../config';
import { readSpikeSettings, refreshEnforcedRiskSettings, saveSpikeTriggers } from '../enforced-risk-settings';
import { spikeStandings } from './index';
import { readSpikeFirings } from './claims';
import { parseSpikeClauses } from './grammar';

const PRICE_WAIT_MS = 10_000;
const PRICE_LOOK_MS = 50;
const LISTED_FIRINGS = 10;
const SHORT_ID = 8;

export const SPIKE_USAGE = [
  'Usage: spike [list]',
  '       spike add <symbol> move <300|1.5%> in <30s|5m> [up|down] [once|every <5m>] [name <word>] [account <name>] do <action> [then <action>]',
  '       spike edit <rule> <what changes, as in add>',
  '       spike arm|disarm|remove <rule>',
  'Actions: close <50%> [long|short] [market|chase|limit [30s]]',
  '         reduce buy|sell <size> [market|chase|limit [30s]]',
  '         open buy|sell <size> [market|limit [30s]]',
].join('\n');

export interface SpikeCommandHost {
  /** A connected account's exchange. */
  readonly exchangeOf: (account: string) => ExchangeLike | null | undefined;
  /** The account a new rule belongs to when none is typed. */
  readonly currentAccount: string | undefined;
}

const STANDING_TEXT: Record<SpikeStanding, string> = {
  holder: 'this CLI runs its rules',
  fallback: 'this CLI runs its rules',
  standby: 'another device runs its rules',
  pending: 'waiting to run its rules',
  off: 'its rules are paused here (simulation is on or the settings are not up to date)',
};

const shortId = (id: string) => id.slice(0, SHORT_ID);
const labelOf = (rule: SpikeRule) => (rule.name ? `${rule.name} (${shortId(rule.id)})` : shortId(rule.id));
const timeOf = (at: number) => new Date(at).toLocaleString('en-GB', { hour12: false });

const priceOf = (exchange: ExchangeLike | null | undefined, symbol: string): number =>
  exchange?.store?.tickers?.find((ticker) => ticker.symbol === symbol)?.last || 0;

const factsOf = (name: string, symbol: string, exchange: ExchangeLike | null | undefined): SpikeAccountFacts => {
  const config = getAccount(name);
  const venue = (config?.exchange ?? '') as ExchangeName;
  const market = exchange?.store?.markets?.find((listed) => listed.symbol === symbol) as Market | undefined;
  return {
    signedIn: getAuthState().state === 'signed_in',
    runsHere: true,
    accountKey: config && autoStopLeaseKey(config),
    market,
    supportsChase: exchangeMetadata[venue]?.supportsChaser === true,
    stopsRestingEntries: attachesStopOnResting(venue, false),
    stopStartsWhenWhole: stopStartsOnlyWhenWhole(venue),
    publishesLastTrade: publishesLastTrade(venue),
    provesFills: exchangeProvesFills(exchange),
    autoStopOn: Boolean(
      exchange &&
      market &&
      (autoStopActive(exchange, name, symbol, 'long') || autoStopActive(exchange, name, symbol, 'short')),
    ),
    needsAcknowledgement: Boolean(market && tradfiPreflightMessage(symbol, venue, classifyMarket(venue, market))),
    fatFingerLimit: readSpikeSettings()?.fatFingerCeiling ?? 0,
    price: priceOf(exchange, symbol),
  };
};

/** The one rule a typed id or name means. */
const findRule = (setting: SpikeTriggersSetting | undefined, typed: string): { stored: unknown } | string => {
  const wanted = typed.toLowerCase();
  const rules = storedSpikeRules(setting);
  const exact = rules.filter((rule) => spikeRuleId(rule)?.toLowerCase() === wanted);
  const matches = exact.length
    ? exact
    : rules.filter(
        (rule) =>
          spikeRuleId(rule)?.toLowerCase().startsWith(wanted) ||
          (isReadableSpikeRule(rule) && rule.name?.toLowerCase() === wanted),
      );
  if (matches.length === 1) return { stored: matches[0] };
  return matches.length === 0
    ? `No spike rule is called "${typed}". Run "spike list" to see them.`
    : `"${typed}" matches ${matches.length} rules. Type more of the id shown by "spike list".`;
};

const unreadable = `A newer version of ${BRAND.displayName} made this rule, so it can only be removed here. Update the CLI to change it.`;

const findReadable = (setting: SpikeTriggersSetting | undefined, typed: string): SpikeRule | string => {
  const found = findRule(setting, typed);
  if (typeof found === 'string') return found;
  return isReadableSpikeRule(found.stored) ? found.stored : unreadable;
};

const stateText = (rule: SpikeRule, firings: SpikeFirings, exchange: ExchangeLike | null | undefined): string => {
  const state = spikeRuleState(rule, firings, Date.now());
  if (state.kind === 'disarmed') return 'off';
  if (state.kind === 'fired') return `fired at ${timeOf(state.at)}`;
  const problem = exchange && spikeArmProblem(rule, factsOf(rule.account, rule.symbol, exchange));
  if (problem && problem.kind !== 'symbol') return `not running. ${spikeProblemText(problem)}`;
  // an account not connected here is judged where it runs
  const unchecked =
    !exchange && rule.actions.length > 1
      ? `, unless its exchange can't confirm order fills: then it needs one rule per action (${rule.account} is not connected here to check)`
      : '';
  return `${state.kind === 'coolingDown' ? `waiting until ${timeOf(state.until)} to fire again` : 'on'}${unchecked}`;
};

const list = async (out: AutoStopPrinter, host: SpikeCommandHost): Promise<boolean> => {
  if (getAuthState().state === 'not_logged_in') {
    out.printError('Not logged in. Run "login" first.');
    return false;
  }
  const [, firings] = await Promise.all([refreshEnforcedRiskSettings(), readSpikeFirings()]);
  const settings = readSpikeSettings();
  if (!settings) {
    out.printError('Your spike rules could not be read. Try again in a moment.');
    return false;
  }
  if (!settings.spikeTriggers) {
    out.printError('This server does not serve spike rules to the CLI yet. Use them in the web app.');
    return false;
  }
  const rules = storedSpikeRules(settings.spikeTriggers);
  if (rules.length === 0) {
    out.printInfo('No spike rules. Add one with "spike add"; "spike help" shows how.');
    return true;
  }
  out.printInfo('Spike rules:');
  const names = new Map<string, string>();
  for (const rule of rules) {
    if (!isReadableSpikeRule(rule)) {
      const id = spikeRuleId(rule);
      out.printWarning(`  ${id ? shortId(id) : 'unknown'}: made by a newer version, so it does not run here`);
      continue;
    }
    names.set(rule.id, labelOf(rule));
    const repeat =
      rule.repeat.mode === 'once' ? 'once' : `every ${formatSpikeDuration(rule.repeat.cooldownMs)} at most`;
    out.printInfo(
      `  ${labelOf(rule)} [${rule.account}] ${stateText(rule, firings ?? {}, host.exchangeOf(rule.account))}`,
    );
    out.printInfo(`    ${spikeRuleSummary(rule)}; ${repeat}`);
  }
  if (!firings) out.printWarning('The firings could not be read. Try again in a moment.');
  else {
    const latest = Object.entries(firings)
      .flatMap(([ruleId, fired]) => fired.map((firing) => ({ ruleId, ...firing })))
      .sort((a, b) => b.firedAt - a.firedAt)
      .slice(0, LISTED_FIRINGS);
    out.printInfo(latest.length > 0 ? 'Firings:' : 'No rule has fired yet.');
    for (const { ruleId, firedAt, host: by } of latest)
      out.printInfo(
        `  ${timeOf(firedAt)} ${names.get(ruleId) ?? shortId(ruleId)} (${by.startsWith('cli-') ? 'CLI' : 'web'})`,
      );
  }
  const standings = [...spikeStandings()];
  for (const [account, standing] of standings) out.printInfo(`${account}: ${STANDING_TEXT[standing]}`);
  if (standings.length === 0)
    out.printInfo('This command runs no rules: they run while the interactive CLI or the web app is open.');
  return true;
};

const symbolOn = (exchange: ExchangeLike, account: string, typed: string): string => {
  if (!exchange.store?.markets?.length)
    throw new Error(`The markets of ${account} are still loading. Try again in a moment.`);
  const symbol = resolveMarketSymbol(exchange, typed);
  if (!symbol) throw new Error(marketRefusal(exchange, typed) ?? `${account} does not list "${typed}".`);
  return symbol;
};

const connected = (host: SpikeCommandHost, account: string): ExchangeLike => {
  const exchange = host.exchangeOf(account);
  if (exchange) return exchange;
  throw new Error(
    getAccount(account)
      ? `${account} is not connected here. Run "accounts enable ${account}" first, or pass --account ${account} in the shell.`
      : `There is no account "${account}" here. Run "accounts" to see yours.`,
  );
};

const draftOf = (clauses: SpikeClauses, host: SpikeCommandHost, previous?: SpikeRule): SpikeRuleDraft => {
  const account = clauses.account ?? previous?.account ?? host.currentAccount;
  if (!account) throw new Error('Type the account, like: account main');
  const exchange = connected(host, account);
  const typedSymbol = clauses.symbol ?? (account === previous?.account ? undefined : previous?.symbol);
  const symbol = typedSymbol === undefined ? previous?.symbol : symbolOn(exchange, account, typedSymbol);
  const threshold = clauses.threshold ?? previous?.trigger.threshold;
  const windowMs = clauses.windowMs ?? previous?.trigger.windowMs;
  const actions = clauses.actions ?? previous?.actions;
  if (!symbol) throw new Error('Type the symbol first, like: spike add BTC move 1% in 1m do close 50%');
  if (!threshold) throw new Error('Type the price move, like: move 300 or move 1.5%');
  if (windowMs === undefined) throw new Error('Type the time window, like: in 30s');
  if (!actions) throw new Error('Type what the rule does, like: do close 50%');
  const name = clauses.name ?? previous?.name;
  return {
    ...(name ? { name } : {}),
    account,
    symbol,
    trigger: { threshold, windowMs, direction: clauses.direction ?? previous?.trigger.direction ?? 'either' },
    repeat: clauses.repeat ?? previous?.repeat ?? { mode: 'once' },
    actions,
  };
};

type Change = { readonly setting: SpikeTriggersSetting; readonly rule?: SpikeRule; readonly wasArmed?: boolean };

/** Saves what `change` makes of the rules as stored now, and answers it once the server confirmed. */
const save = async (change: (stored: SpikeTriggersSetting) => Change | string): Promise<Change> => {
  let made: Change | undefined;
  const result = await saveSpikeTriggers((stored) => {
    const next = change(stored);
    if (typeof next === 'string') return next;
    made = next;
    return next.setting;
  });
  if (!result.ok) throw new Error(result.message);
  return made as Change;
};

const put = async (out: AutoStopPrinter, host: SpikeCommandHost, clauses: SpikeClauses, typedRule?: string) => {
  const { rule, wasArmed } = await save((stored) => {
    const previous = typedRule === undefined ? undefined : findReadable(stored, typedRule);
    if (typeof previous === 'string') return previous;
    const draft = draftOf(clauses, host, previous);
    const facts = factsOf(draft.account, draft.symbol, host.exchangeOf(draft.account));
    const problem = spikeSaveProblem(draft, facts);
    if (problem) return spikeProblemText(problem);
    const accountKey = facts.accountKey as string;
    if (previous?.accountKey !== accountKey && !hasRoomForSpikeRule(stored, accountKey))
      return spikeProblemText({ kind: 'tooManyRules' });
    const next = saveSpikeDraft(draft, accountKey, Date.now(), previous);
    return { setting: withSpikeRule(stored, next), rule: next, wasArmed: previous?.armed };
  });
  if (!rule) return;
  out.printSuccess(`Saved ${labelOf(rule)} on ${rule.account}: ${spikeRuleSummary(rule)}`);
  out.printInfo(
    wasArmed
      ? `The rule is off now. Turn it on again with "spike arm ${shortId(rule.id)}".`
      : `The rule is off. Turn it on with "spike arm ${shortId(rule.id)}".`,
  );
};

/** The fat finger limit needs a price, and a one-shot command can run before the first one arrives. */
const waitForPrice = async (exchange: ExchangeLike, rule: SpikeRule) => {
  if (!rule.actions.some((spec) => spec.kind === 'open')) return;
  const deadline = Date.now() + PRICE_WAIT_MS;
  while (!priceOf(exchange, rule.symbol) && Date.now() < deadline)
    await new Promise((resolve) => setTimeout(resolve, PRICE_LOOK_MS));
  if (!priceOf(exchange, rule.symbol)) throw new Error(`No price for ${rule.symbol} yet. Try again in a moment.`);
};

const arm = async (out: AutoStopPrinter, host: SpikeCommandHost, typed: string) => {
  await refreshEnforcedRiskSettings();
  const shown = findReadable(readSpikeSettings()?.spikeTriggers, typed);
  if (typeof shown === 'string') throw new Error(shown);
  const exchange = connected(host, shown.account);
  await waitForPrice(exchange, shown);
  const firings = await readSpikeFirings();
  const { rule } = await save((stored) => {
    const current = findReadable(stored, shown.id);
    if (typeof current === 'string') return current;
    if (current.updatedAt !== shown.updatedAt) return 'The rule changed, so it stays off. Check it and try again.';
    const spent = firings && spikeRuleState(current, firings, Date.now()).kind === 'fired';
    if (current.armed && !spent) return `${labelOf(current)} is already on.`;
    const problem = spikeArmProblem(current, factsOf(current.account, current.symbol, exchange));
    if (problem) return spikeProblemText(problem);
    const next = armSpikeRule(current, Date.now());
    return { setting: withSpikeRule(stored, next), rule: next };
  });
  if (!rule) return;
  out.printSuccess(`${labelOf(rule)} is on: ${spikeRuleSummary(rule)}`);
  out.printInfo(
    `It places real orders on ${rule.account} without asking again, while the interactive CLI or the web app is open.`,
  );
  if (rule.actions.some((spec) => spec.kind === 'open'))
    out.printInfo('Opening orders are sized down to fit your max loss.');
};

const disarm = async (out: AutoStopPrinter, typed: string) => {
  const { rule } = await save((stored) => {
    const current = findReadable(stored, typed);
    if (typeof current === 'string') return current;
    const next = disarmSpikeRule(current, Date.now());
    return { setting: withSpikeRule(stored, next), rule: next };
  });
  if (rule) out.printSuccess(`${labelOf(rule)} is off.`);
};

const remove = async (out: AutoStopPrinter, typed: string) => {
  await save((stored) => {
    const found = findRule(stored, typed);
    return typeof found === 'string' ? found : { setting: withoutSpikeRule(stored, found.stored) };
  });
  out.printSuccess(`Removed ${typed}.`);
};

/** Whether `args` changes the synced rules; only `list` and `help` read. */
export const spikeCommandWrites = (args: string): boolean =>
  !['', 'list', 'ls', 'help'].includes(args.trim().split(/\s+/)[0].toLowerCase());

/** `spike [list|add|edit|arm|disarm|remove]`; false once a failure is printed. */
export async function runSpikeCommand(out: AutoStopPrinter, args: string, host: SpikeCommandHost): Promise<boolean> {
  const words = args.trim().split(/\s+/).filter(Boolean);
  const sub = words.shift()?.toLowerCase() ?? 'list';
  if (sub === 'help') {
    out.printInfo(SPIKE_USAGE);
    return true;
  }
  if ((sub === 'list' || sub === 'ls') && words.length === 0) return list(out, host);
  const rule = words[0];
  const alone = words.length === 1;
  try {
    if (sub === 'add' && words.length > 1) await put(out, host, parseSpikeClauses(['symbol', ...words]));
    else if (sub === 'edit' && words.length > 1) await put(out, host, parseSpikeClauses(words.slice(1)), rule);
    else if (sub === 'arm' && alone) await arm(out, host, rule);
    else if (sub === 'disarm' && alone) await disarm(out, rule);
    else if (sub === 'remove' && alone) await remove(out, rule);
    else {
      out.printError(SPIKE_USAGE);
      return false;
    }
    return true;
  } catch (error) {
    out.printError(error instanceof Error ? error.message : String(error));
    return false;
  }
}
