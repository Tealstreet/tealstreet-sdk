import {
  getStorageEpoch,
  assertStorageSession,
  captureStorageSession,
  isStorageSessionCurrent,
  onStorageOwnerChange,
} from './storage-context';
import { warnAboutClockSkew } from './clock-skew-warning';
import chalk from 'chalk';
import { terminalText } from './console-glyphs';
import type { CLIPlatformAdapter, ExchangeLike, ExchangeAccountConfig } from '@tealstreet/cli-core';
import {
  getAccount as getAccountFromConfig,
  addAccount as addAccountToConfig,
  updateAccount as updateAccountInConfig,
  removeAccount as removeAccountFromConfig,
  setDefaultAccount as setDefaultAccountInConfig,
  setDefaultSymbol as setDefaultSymbolInConfig,
  listAccounts as listAccountsFromConfig,
  getActiveAccounts as getActiveAccountsFromConfig,
  loadConfig,
} from './config';
import { isLoggedIn, checkAndRefreshToken, getProxyTokenFromConfig } from './auth';
import { readBuilderFeeExempt } from './builder-fee-policy';
// Import original console functions to bypass rate limiting for CLI command output
import {
  isStdoutReservedForJson,
  originalConsoleLog,
  originalConsoleError,
  originalConsoleWarn,
  writeAbovePrompt,
} from './logger';
import { classifyLog } from './log-classify';
import { setStatus } from './status-line';
import type { ExchangeManager } from './exchange-manager';
import { getAdapterContext } from './listener/adapter-context';
import { logAccountRoute } from './account-log';
// Static import for token management - must match what safe-cex uses internally
import {
  setProxyToken,
  setTokenRefreshFunction,
  setContextualProxyTokenProvider,
} from '@tealstreet/safe-cex/src/accessToken';
import { forgetCliExchange } from '@tealstreet/cli-core/src/order/enforcedRisk/ledger';
import { getExchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';
import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import { chaserOrderManagerInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import { assertBetaVenue } from '@tealstreet/safe-cex/src/exchanges/rust/betaVenues';
import {
  defaultProxyRegion,
  resolveAccountTransport,
} from '@tealstreet/safe-cex/src/transport/tealstreet/transportResolution';
import { BRAND } from './brand';

// Default timeout for exchange operations (30 seconds)
const EXCHANGE_OPERATION_TIMEOUT = 30000;

/**
 * Extended adapter interface that supports setting the exchange manager
 */
export interface StandalonePlatformAdapter extends CLIPlatformAdapter {
  /** Set the exchange manager reference (called after manager is created) */
  setExchangeManager(manager: ExchangeManager): void;

  /**
   * Plumb a getter so the adapter can ask repl.ts for the live readline
   * + monitor-mode state at prompt-time. Both can change while the
   * adapter is alive (readline is recreated after watch-mode raw-mode
   * takedown), so we resolve via callback rather than caching.
   */
  setPromptReadline(getReadline: () => import('readline').Interface | null, isInMonitorMode: () => boolean): void;

  /**
   * Start capturing output instead of printing to console
   * Returns a function to stop capturing and get the captured output
   */
  startCapture(): () => string;
}

// Dynamic import to avoid circular dependency issues
const getCreateExchangeFromAccount = async () => {
  const { createExchangeFromAccount } = await import('@tealstreet/safe-cex/src/createExchangeFromAccount');
  return createExchangeFromAccount;
};

/**
 * Standalone CLI platform adapter
 * Implements CLIPlatformAdapter interface for the standalone CLI
 */
export function createStandalonePlatformAdapter(): StandalonePlatformAdapter {
  let exchangeManager: ExchangeManager | null = null;
  let captureBuffer: string[] | null = null;
  onStorageOwnerChange(() => {
    captureBuffer = null;
  });
  let getReadlineRef: (() => import('readline').Interface | null) | null = null;
  let isInMonitorRef: (() => boolean) | null = null;
  const disposed = new WeakSet<ExchangeLike>();
  const disposeOnce = (exchange: ExchangeLike) => {
    if (disposed.has(exchange)) return;
    disposed.add(exchange);
    exchange.dispose?.();
  };

  // Wire the proxy-token refresh function once, regardless of account flags.
  // Many exchanges (Bitget, KuCoin, etc.) force the HOW tunnel via metadata
  // even when the user hasn't set tealstreetTunnel on their account, and the
  // HOW adapter polls getProxyToken() globally. Setting this once here means
  // HOW always sees the freshest token from config; login() also primes the
  // in-memory cache; old-session requests remain fenced when the owner changes.
  setContextualProxyTokenProvider(() => {
    const epoch = getStorageEpoch();
    return () => {
      assertStorageSession(epoch);
      return getProxyTokenFromConfig() || '';
    };
  });
  setTokenRefreshFunction(async () => getProxyTokenFromConfig() || '');
  const initialToken = getProxyTokenFromConfig();
  if (initialToken) {
    setProxyToken(initialToken);
  }

  // Helper to either capture or print. Terminal prints go through
  // writeAbovePrompt so async status lines (connect/listener/errors) don't
  // shred the user's in-progress input — same readline-aware path as the
  // console patches. The capture branch (cmd:exec / `export`) is untouched.
  const output = (text: string) => {
    if (captureBuffer !== null) {
      captureBuffer.push(text);
    } else {
      // Under --json, stdout holds only the result document.
      writeAbovePrompt(
        () => (isStdoutReservedForJson() ? originalConsoleError : originalConsoleLog)(terminalText(text)),
        { type: 'info', text: terminalText(text) },
      );
    }
  };

  const outputError = (text: string) => {
    if (captureBuffer !== null) {
      captureBuffer.push(text);
    } else {
      writeAbovePrompt(() => originalConsoleError(terminalText(text)), { type: 'error', text: terminalText(text) });
    }
  };

  const outputWarn = (text: string) => {
    if (captureBuffer !== null) {
      captureBuffer.push(text);
    } else {
      writeAbovePrompt(() => originalConsoleWarn(terminalText(text)), { type: 'warning', text: terminalText(text) });
    }
  };

  return {
    // Set exchange manager reference (called after manager is created)
    setExchangeManager(manager: ExchangeManager): void {
      exchangeManager = manager;
    },

    setPromptReadline(getReadline: () => import('readline').Interface | null, isInMonitorMode: () => boolean): void {
      getReadlineRef = getReadline;
      isInMonitorRef = isInMonitorMode;
    },

    async promptYesNo(message: string, options?: { timeoutMs?: number }): Promise<boolean> {
      // Watch-mode collision: if the REPL is in alt-screen / raw mode,
      // stdin is consumed by keypress handlers. Auto-reject so the caller
      // doesn't hang waiting on a paused readline.
      if (isInMonitorRef?.()) return false;
      const rl = getReadlineRef?.();
      if (!rl) return false;
      const timeoutMs = options?.timeoutMs ?? 30000;
      return new Promise<boolean>((resolve) => {
        let settled = false;
        const finish = (value: boolean) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          resolve(value);
        };
        const timer = setTimeout(() => {
          // Settle the caller first, then cancel the pending rl.question
          // so the next REPL line the user types doesn't get absorbed by
          // the (now-discarded) question callback. node:readline doesn't
          // have a native cancel; writing a newline to stdin resolves the
          // pending question with an empty answer, which our callback
          // below treats as a no-op since `settled` is already true.
          finish(false);
          try {
            process.stdin.write('\n');
          } catch {
            /* stdin may have closed; nothing useful to do */
          }
        }, timeoutMs);
        rl.question(message, (answer) => {
          const a = (answer || '').trim().toLowerCase();
          finish(a === 'y' || a === 'yes');
        });
      });
    },

    // Account management
    listAccounts(): ExchangeAccountConfig[] {
      return listAccountsFromConfig();
    },

    getAccount(name?: string): ExchangeAccountConfig | undefined {
      return getAccountFromConfig(name);
    },

    addAccount(account: ExchangeAccountConfig): void {
      addAccountToConfig(account);
    },

    updateAccount(name: string, updates: Partial<ExchangeAccountConfig>): boolean {
      return updateAccountInConfig(name, updates);
    },

    removeAccount(name: string): boolean {
      return removeAccountFromConfig(name);
    },

    setDefaultAccount(name: string): boolean {
      return setDefaultAccountInConfig(name);
    },

    getDefaultSymbol(): string | undefined {
      const config = loadConfig();
      return config.defaultSymbol;
    },

    setDefaultSymbol(symbol: string): void {
      setDefaultSymbolInConfig(symbol);
    },

    getActiveAccounts(): ExchangeAccountConfig[] {
      return getActiveAccountsFromConfig();
    },

    // Exchange management
    async createExchange(account: ExchangeAccountConfig): Promise<ExchangeLike> {
      const ownerEpoch = getStorageEpoch();
      exchangeManager?.assertCanConnect(account.name);
      // Removed or unsupported venues (saved bitmex, breakoutprop) refuse typed
      // before any transport or login work, so only that account fails.
      assertBetaVenue(account.exchange);
      // Use safe-cex's single source of truth for transport resolution instead of
      // re-deriving it: tunnel/proxy may be forced on by metadata (enforceWsTunnel /
      // requiresCors) even when the user didn't enable it on the account.
      const metadata = getExchangeMetadata(account.exchange);
      const transport = resolveAccountTransport(account, metadata);
      const requiresAuth = Boolean(transport.tealstreetProxy || transport.tealstreetTunnel);
      const resolvedProxyRegion = account.proxyRegion || defaultProxyRegion(metadata);

      logAccountRoute('account-route createExchange', account, {
        runtime: 'cli',
        requiresAuth: Boolean(requiresAuth),
        requiresCors: metadata.requiresCors,
        enforceWsTunnel: metadata.enforceWsTunnel,
        supportsTunnel: metadata.supportsTunnel,
        privateProxyRegions: Object.keys(metadata.privateProxyRegions || {}),
        resolvedProxyRegion,
        effectiveTealstreetProxy: account.tealstreetProxy || metadata.requiresCors,
        effectiveTealstreetTunnel: account.tealstreetTunnel || metadata.enforceWsTunnel,
      });

      if (requiresAuth) {
        if (!isLoggedIn()) {
          throw new Error(`${BRAND.displayName} proxy/tunnel requires authentication. Run "login" first.`);
        }
        await checkAndRefreshToken();

        const proxyToken = getProxyTokenFromConfig();
        if (!proxyToken) {
          throw new Error('No proxy token found. Please run "login" to authenticate.');
        }
        // Refresh the in-memory token in case it changed since startup.
        setProxyToken(proxyToken);
      }

      // Use the shared createExchangeFromAccount which handles all account fields
      // including tealstreetProxy, tealstreetTunnel, proxyRegion, etc.
      const createExchangeFromAccount = await getCreateExchangeFromAccount();
      // TEAL-571: the server's Builder Fee Opt Out for this login; unknown keeps the fee.
      const builderFeeExempt = await readBuilderFeeExempt();
      assertStorageSession(ownerEpoch);
      exchangeManager?.assertCanConnect(account.name);
      const exchange = await createExchangeFromAccount(account, { builderFeeExempt, confirmPlacements: true });
      try {
        assertStorageSession(ownerEpoch);
        exchangeManager?.assertCanConnect(account.name);
      } catch (error) {
        exchange.dispose();
        throw error;
      }
      exchange.on('clock-advice', warnAboutClockSkew);
      return exchange;
    },

    async startExchange(exchange: ExchangeLike): Promise<void> {
      const session = captureStorageSession();
      if (exchange.start) {
        // Add timeout to prevent hanging on network issues. The timer is
        // cleared once the race settles — left armed it keeps the event loop
        // alive for its full duration after the work is done, which is the
        // class of leak that made one-shot commands hang.
        const disposeIfStale = () => {
          if (!session.isCurrent()) disposeOnce(exchange);
        };
        const startPromise = (async () => {
          try {
            await exchange.start?.();
          } finally {
            disposeIfStale();
          }
        })();
        let timeoutId: ReturnType<typeof setTimeout> | undefined;
        const timeoutPromise = new Promise<never>((_, reject) => {
          timeoutId = setTimeout(() => {
            reject(new Error(`Exchange connection timed out after ${EXCHANGE_OPERATION_TIMEOUT / 1000} seconds`));
          }, EXCHANGE_OPERATION_TIMEOUT);
        });

        try {
          await Promise.race([startPromise, timeoutPromise]);
          session.assertCurrent();
        } catch (error) {
          disposeIfStale();
          throw error;
        } finally {
          if (timeoutId) clearTimeout(timeoutId);
        }
      }
    },

    async stopExchange(exchange: ExchangeLike): Promise<void> {
      forgetCliExchange(exchange);
      const phemex = exchange.name === 'phemex';
      // Admission closes synchronously, before any TWAP timer can fire again.
      const admissionClosed = phemex ? exchange.stopAcceptingNewOrders?.() : undefined;
      if (phemex) {
        for (const twap of twapManager.runningTwaps.values()) {
          if (twap.exchange === exchange) void twap.terminate();
        }
      }
      try {
        const cleanup = chaserOrderManagerInstance.cleanupExchange(exchange as Exchange);
        // Dispose only after both settle, so a failure cannot cut chaser cleanup short.
        if (phemex) {
          const settled = await Promise.allSettled([admissionClosed, cleanup]);
          for (const result of settled) if (result.status === 'rejected') throw result.reason;
        }
      } finally {
        disposeOnce(exchange);
      }
    },

    async connectAccount(account: ExchangeAccountConfig): Promise<ExchangeLike> {
      if (!exchangeManager) throw new Error('Exchange manager is not ready');
      return exchangeManager.enable(account);
    },

    // Get exchange by account name
    getExchange(accountName: string): ExchangeLike | undefined {
      return exchangeManager?.getExchange(accountName);
    },

    // Check if account is connected
    isAccountConnected(accountName: string): boolean {
      return exchangeManager?.isConnected(accountName) ?? false;
    },

    // Output
    // Use original console functions to bypass rate limiting for CLI command output
    // When capturing, output goes to buffer instead.
    // When an AsyncLocalStorage adapter context is active (set by the loopback
    // listener's cmd:exec handler), print* methods route into the context's
    // sink instead so output streams as WS frames.
    print(lines: string[]): void {
      if (!isStorageSessionCurrent()) return;
      const ctx = getAdapterContext();
      if (ctx?.printSink) {
        for (const line of lines) ctx.printSink('print', line);
        return;
      }
      lines.forEach((line) => output(line));
    },

    printError(message: string): void {
      if (!isStorageSessionCurrent()) return;
      const ctx = getAdapterContext();
      if (ctx?.printSink) return ctx.printSink('error', message);
      outputError(chalk.red(message));
      // Mirror to the top status line (raw, uncolored message). No-op when the
      // status line is disabled/suspended/non-TTY.
      setStatus(message, classifyLog(message, 'error'));
    },

    printSuccess(message: string): void {
      if (!isStorageSessionCurrent()) return;
      const ctx = getAdapterContext();
      if (ctx?.printSink) return ctx.printSink('success', message);
      output(chalk.green(message));
    },

    printWarning(message: string): void {
      if (!isStorageSessionCurrent()) return;
      const ctx = getAdapterContext();
      if (ctx?.printSink) return ctx.printSink('warn', message);
      outputWarn(chalk.yellow(message));
      setStatus(message, classifyLog(message, 'warn'));
    },

    printInfo(message: string): void {
      if (!isStorageSessionCurrent()) return;
      const ctx = getAdapterContext();
      if (ctx?.printSink) return ctx.printSink('info', message);
      output(chalk.gray(message));
    },

    /**
     * Start capturing output - returns function to stop and get captured output
     */
    startCapture(): () => string {
      const ownerSession = captureStorageSession();
      const buffer: string[] = [];
      captureBuffer = buffer;
      return () => {
        if (!ownerSession.isCurrent()) return '';
        const result = buffer.join('\n');
        if (captureBuffer === buffer) captureBuffer = null;
        return result;
      };
    },
  };
}
