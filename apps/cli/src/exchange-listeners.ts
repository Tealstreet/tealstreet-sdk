import type { CLIPlatformAdapter, ExchangeLike } from '../../../packages/cli-core/src/types';
import { noteCliEnforcedRiskFill } from '../../../packages/cli-core/src/order/enforcedRisk/gate';
import type { ExchangeHealthMonitor } from '../../../packages/safe-cex/src/health/ExchangeHealthMonitor';
import { OrderSide, type OrderFillEvent } from '../../../packages/safe-cex/src/types';
import {
  formatAmountAtStep,
  formatPriceAtStep,
  groupThousands,
} from '../../../packages/utils/src/formatting/formatAtStep';
import type { recordFill } from './audit-log';
import { classifyForCLI, criticalErrorKey, errorEventClassification } from './error-classifier';
import { U } from './console-glyphs';
import type { logger } from './logger';
import { captureStorageSession, onStorageOwnerChange } from './storage-context';

export interface ExchangeListenerContext {
  adapter: Pick<CLIPlatformAdapter, 'printSuccess' | 'printError'>;
  logger: Pick<typeof logger, 'info'>;
  recordFill: typeof recordFill;
  isMonitorMode(): boolean;
  getCurrentAccountName(): string | undefined;
  getHealthMonitor(accountName: string): Pick<ExchangeHealthMonitor, 'processMessage'> | undefined;
  addWatchMessage(type: 'error' | 'warning' | 'info' | 'fill', message: string): void;
}

// Track critical errors that have already been shown (account:category)
const shownCriticalErrors = new Set<string>();
onStorageOwnerChange(() => shownCriticalErrors.clear());

/** Format a fill event for display. */
function formatFill(fill: OrderFillEvent, exchange?: ExchangeLike): string {
  const market = exchange?.store?.markets?.find((candidate) => candidate.symbol === fill.symbol);
  const side = fill.side === OrderSide.Buy ? 'Bought' : 'Sold';
  const price = fill.price ? `$${groupThousands(formatPriceAtStep(fill.price, market))}` : 'market';
  return `${side} ${formatAmountAtStep(fill.amount, market)} ${fill.symbol} @ ${price}`;
}

// `use <account>` on an account that is already enabled hands back the same
// exchange; wiring it again printed every fill once per switch.
const wiredEmitters = new WeakSet<object>();

/**
 * Setup event listeners on an exchange, once per exchange
 */
export function setupExchangeListeners(
  exchange: Pick<ExchangeLike, 'emitter'>,
  context: ExchangeListenerContext,
  accountName?: string,
): void {
  if (wiredEmitters.has(exchange.emitter)) return;
  wiredEmitters.add(exchange.emitter);
  const ownerSession = captureStorageSession();
  const tradable = 'store' in exchange ? (exchange as ExchangeLike) : undefined;

  const { adapter, logger, recordFill, addWatchMessage } = context;

  // Listen for command output. ExchangeLike.emitter is a generic
  // `(...args: unknown[]) => void` shape, so per-event payload types are
  // narrowed locally at each handler entry.
  exchange.emitter.on('exec-log', (...args: unknown[]) => {
    if (!ownerSession.isCurrent()) return;
    const { message } = args[0] as { message: string };
    if (context.isMonitorMode()) {
      // Buffer messages during watch mode so they don't get wiped
      addWatchMessage('info', message);
    } else {
      console.log(message);
    }
  });

  // Listen for fills
  exchange.emitter.on('fill', (...args: unknown[]) => {
    if (!ownerSession.isCurrent()) return;
    const fill = args[0] as OrderFillEvent;
    // the enforced-risk ledger journals every fill on a governed trade, whatever is shown
    try {
      if (tradable) noteCliEnforcedRiskFill(tradable, fill);
    } catch (error) {
      logger.info(`enforced risk: fill not journaled: ${error instanceof Error ? error.message : String(error)}`);
    }
    const fillMsg = formatFill(fill, tradable);
    logger.info(`Fill: ${fillMsg}`, fill);
    // TSBUG-107 slice 4: attribute the fill back to the run/command that
    // placed the order (no-op when auditing is off or the order isn't
    // tracked). Account comes from the remembered lineage. Independent of
    // display mode.
    recordFill(fill.orderId ?? fill.id, fillMsg);
    if (context.isMonitorMode()) {
      addWatchMessage('fill', fillMsg);
    } else {
      adapter.printSuccess(`${U.ok} Fill: ${fillMsg}`);
    }
  });

  // Listen for errors — classify via health monitor before displaying
  exchange.emitter.on('error', (...args: unknown[]) => {
    if (!ownerSession.isCurrent()) return;
    const error = args[0] as string;
    const acctName = accountName || context.getCurrentAccountName() || 'unknown';
    const monitor = context.getHealthMonitor(acctName);
    const category = monitor ? monitor.processMessage(error, true, errorEventClassification(args[1])) : null;
    const action = classifyForCLI(category, 'error', error);

    switch (action.action) {
      case 'suppress':
        // Don't print at all
        return;
      case 'critical': {
        const key = criticalErrorKey(acctName, category!);
        if (shownCriticalErrors.has(key)) return; // Already shown
        shownCriticalErrors.add(key);
        const msg = action.message || error;
        if (context.isMonitorMode()) {
          addWatchMessage('error', `[${category!.toUpperCase()}] ${acctName}: ${msg}`);
        } else {
          adapter.printError(
            `[${category!.toUpperCase()}] Account "${acctName}": ${msg}. Run "accounts disable ${acctName}" to stop.`,
          );
        }
        return;
      }
      case 'warn':
        if (context.isMonitorMode()) {
          addWatchMessage('warning', error);
        } else {
          console.warn(`Exchange warning: ${error}`);
        }
        return;
      case 'error': {
        const errMsg = action.message ? `${action.message}: ${error}` : error;
        if (context.isMonitorMode()) {
          addWatchMessage('error', errMsg);
        } else {
          console.error(`Exchange error: ${errMsg}`);
        }
        return;
      }
      case 'passthrough':
      default:
        if (context.isMonitorMode()) {
          addWatchMessage('error', error);
        } else {
          console.error(`Exchange error: ${error}`);
        }
        return;
    }
  });

  // Listen for warnings — classify via health monitor before displaying
  exchange.emitter.on('warning', (...args: unknown[]) => {
    if (!ownerSession.isCurrent()) return;
    const warning = args[0] as string;
    const acctName = accountName || context.getCurrentAccountName() || 'unknown';
    const monitor = context.getHealthMonitor(acctName);
    const category = monitor ? monitor.processMessage(warning, false) : null;
    const action = classifyForCLI(category, 'warning', warning);

    if (action.action === 'suppress') return;

    if (context.isMonitorMode()) {
      addWatchMessage('warning', warning);
    } else {
      console.warn(`Exchange warning: ${warning}`);
    }
  });
}
