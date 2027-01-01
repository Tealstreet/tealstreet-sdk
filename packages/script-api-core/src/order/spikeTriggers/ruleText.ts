import type { SpikeRuleProblem } from './rules';
import type { SpikeActionSpec, SpikeExecution, SpikeRuleDraft } from './types';

import type { SpikeText } from './text';

import { MAX_ACTIONS, MAX_RULES_PER_ACCOUNT } from './rules';
import { englishText } from './text';

export const formatSpikeDuration = (ms: number, text: SpikeText = englishText): string =>
  ms % 60_000 === 0
    ? text('trade.spike-rule-minutes', '{{value}}m', { value: ms / 60_000 })
    : text('trade.spike-rule-seconds', '{{value}}s', { value: ms / 1_000 });

const executionText = (execution: SpikeExecution, text: SpikeText): string => {
  if (execution.style === 'chase') return text('trade.spike-rule-by-chase', 'chase');
  if (execution.style === 'limit') return text('trade.spike-rule-by-limit', 'limit at the trigger price');
  return text('trade.spike-rule-by-market', 'market');
};

const actionText = (spec: SpikeActionSpec, text: SpikeText): string => {
  const execution = executionText(spec.execution, text);
  if (spec.kind === 'close') {
    const values = { percent: spec.percent, execution };
    if (spec.side === 'long')
      return text('trade.spike-rule-close-long', 'close {{percent}}% of long ({{execution}})', values);
    if (spec.side === 'short')
      return text('trade.spike-rule-close-short', 'close {{percent}}% of short ({{execution}})', values);
    return text('trade.spike-rule-close-any', 'close {{percent}}% ({{execution}})', values);
  }
  const values = { size: spec.size, execution };
  if (spec.kind === 'reduceOnly')
    return spec.side === 'buy'
      ? text('trade.spike-rule-reduce-buy', 'buy {{size}} reduce-only ({{execution}})', values)
      : text('trade.spike-rule-reduce-sell', 'sell {{size}} reduce-only ({{execution}})', values);
  return spec.side === 'buy'
    ? text('trade.spike-rule-open-buy', 'open buy {{size}} ({{execution}})', values)
    : text('trade.spike-rule-open-sell', 'open sell {{size}} ({{execution}})', values);
};

/** "BTCUSDT moves 300 within 1m: close 50% (market), then open buy 0.5 (market)". */
export const spikeRuleSummary = (rule: SpikeRuleDraft, text: SpikeText = englishText): string => {
  const { threshold, windowMs, direction } = rule.trigger;
  const values = {
    symbol: rule.symbol,
    move: threshold.kind === 'percent' ? `${threshold.value}%` : `${threshold.value}`,
    window: formatSpikeDuration(windowMs, text),
    actions: rule.actions.map((spec) => actionText(spec, text)).join(text('trade.spike-rule-then', ', then ')),
  };
  if (direction === 'up')
    return text('trade.spike-rule-summary-up', '{{symbol}} rises {{move}} within {{window}}: {{actions}}', values);
  if (direction === 'down')
    return text('trade.spike-rule-summary-down', '{{symbol}} falls {{move}} within {{window}}: {{actions}}', values);
  return text('trade.spike-rule-summary-either', '{{symbol}} moves {{move}} within {{window}}: {{actions}}', values);
};

export const spikeProblemText = (problem: SpikeRuleProblem, text: SpikeText = englishText): string => {
  const step = 'action' in problem ? { step: problem.action + 1 } : {};
  switch (problem.kind) {
    case 'account':
      return text('trade.spike-problem-account', 'Choose an account and save this rule again.');
    case 'symbol':
      return text('trade.spike-problem-symbol', 'This account doesn’t list that symbol. Choose another one.');
    case 'window':
      return text('trade.spike-problem-window', 'Set a time window from 10 seconds to 15 minutes.');
    case 'threshold':
      return text('trade.spike-problem-threshold', 'Enter a price move above 0, or a percentage below 100.');
    case 'cooldown':
      return text('trade.spike-problem-cooldown', 'Set a cooldown of at least 1 minute.');
    case 'noActions':
      return text('trade.spike-problem-no-actions', 'Add at least one action.');
    case 'tooManyActions':
      return text('trade.spike-problem-too-many-actions', 'Use up to {{max}} actions.', { max: MAX_ACTIONS });
    case 'tooManyRules':
      return text('trade.spike-problem-too-many-rules', 'This account already has {{max}} rules. Remove one first.', {
        max: MAX_RULES_PER_ACCOUNT,
      });
    case 'percent':
      return text('trade.spike-problem-percent', 'Action {{step}}: enter a percentage from 1 to 100.', step);
    case 'size':
      return text('trade.spike-problem-size', 'Action {{step}}: enter a size above 0.', step);
    case 'restTime':
      return text(
        'trade.spike-problem-rest-time',
        'Action {{step}}: keep the limit open for 1 second to 1 hour.',
        step,
      );
    case 'openingChase':
      return text(
        'trade.spike-problem-opening-chase',
        'Action {{step}}: a chase can’t open a position here because it can’t carry a stop. Use market or limit.',
        step,
      );
    case 'chaseUnsupported':
      return text(
        'trade.spike-problem-chase-unsupported',
        'Action {{step}}: this exchange doesn’t support chase orders. Use market or limit.',
        step,
      );
    case 'openingLimit':
      return text(
        'trade.spike-problem-opening-limit',
        'Action {{step}}: this exchange can’t attach a stop to an opening limit. Use market.',
        step,
      );
    case 'signedOut':
      return text('trade.spike-problem-signed-out', 'Sign in to use spike rules.');
    case 'cloudAccount':
      return text(
        'trade.spike-problem-cloud-account',
        'Spike rules run on Local accounts for now. Switch this account to Local to use them.',
      );
    case 'noKey':
      return text('trade.spike-problem-no-key', 'Connect this account to its exchange to use spike rules.');
    case 'spot':
      return text('trade.spike-problem-spot', 'Spike rules need a futures market. Choose a perpetual or future.');
    case 'option':
      return text('trade.spike-problem-option', 'Spike rules don’t support options. Choose a perpetual or future.');
    case 'noLastTrade':
      return text(
        'trade.spike-problem-no-last-trade',
        'This exchange doesn’t publish last trades, so spike rules can’t run on it. Use an account on another exchange.',
      );
    case 'needsAutoStop':
      return text(
        'trade.spike-problem-needs-auto-stop',
        'Action {{step}} opens a position, so it needs a stop. Turn on Auto stop loss for this account first.',
        step,
      );
    case 'fatFinger':
      return text(
        'trade.spike-problem-fat-finger',
        'Action {{step}} is above your fat finger limit of ${{limit}}. Lower its size or raise the limit.',
        { ...step, limit: problem.limit },
      );
    case 'needsAcknowledgement':
      return text(
        'trade.spike-problem-acknowledgement',
        'This market asks for your confirmation before its first order. Place one order on it yourself, then arm the rule.',
      );
    case 'oneActionOnly':
      return text(
        'trade.spike-problem-one-action-only',
        'This exchange can’t confirm order fills, so a rule here can have only one action. Keep one, or make a separate rule for each.',
      );
    case 'exchangeLoading':
      return text('trade.connecting-to-exchange', 'Connecting to exchange...');
  }
};
