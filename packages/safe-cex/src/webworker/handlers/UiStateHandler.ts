import { StoreWorkerPayload } from '../StoreWorkerPayload';
import { isBuilderFeeBps } from '../../exchanges/builderFeeRate';
import { BaseHandler } from './BaseHandler';

type TickerInterestState = { tickerInterest?: unknown; visibleTickers?: unknown };

/** The arguments of `setTickerInterest` a `ui:state` payload carries, if any. */
export function tickerInterestOf(
  data: TickerInterestState | undefined,
): [interest: string[] | 'all', visible?: string[]] | undefined {
  const interest = data?.tickerInterest;
  const symbols = (list: unknown[]) => list.filter((symbol): symbol is string => typeof symbol === 'string');
  if (Array.isArray(interest)) return [symbols(interest)];
  if (interest !== 'all') return undefined;
  return Array.isArray(data?.visibleTickers) ? [interest, symbols(data.visibleTickers)] : [interest];
}

/** The builder rate a `ui:state` payload carries; undefined when it says nothing about one. */
export function builderFeeBpsOf(data: { builderFeeBps?: unknown } | undefined): number | null | undefined {
  const bps = data?.builderFeeBps;
  return bps === null || isBuilderFeeBps(bps) ? bps : undefined;
}

/** The tickers a `ui:state` payload wants every delivery of, if it says. */
export function tickerReceiptsOf(data: { tickerReceipts?: unknown } | undefined): string[] | undefined {
  const symbols = data?.tickerReceipts;
  if (!Array.isArray(symbols)) return undefined;
  return symbols.filter((symbol): symbol is string => typeof symbol === 'string');
}

export class UiStateHandler extends BaseHandler {
  handle(payload: StoreWorkerPayload): void {
    switch (payload.op) {
      case 'ui:state':
        this.handleActiveSymbolsChange(payload.data);
        this.handleActiveMarginSymbolChange(payload.data);
        this.handleOptionInterest(payload.data);
        this.handleTickerInterest(payload.data);
        this.handleBuilderFee(payload.data);
        this.handleTickerReceipts(payload.data);
        break;
    }
  }

  private handleActiveSymbolsChange(data: any) {
    if (!Array.isArray(data?.activeSymbols)) {
      return;
    }

    const activeSymbols = data.activeSymbols.filter((symbol: unknown) => typeof symbol === 'string' && symbol.trim());
    const existingSymbols = this._exchange.getActiveTickerSymbols?.() || [];
    const mergedSymbols = [...new Set([...existingSymbols, ...activeSymbols])];
    this._exchange.setActiveTickerSymbols(mergedSymbols);
  }

  /**
   * `{ tickerInterest, visibleTickers }`: every symbol the page reads, or 'all' while it lists all
   * markets, with the ones that need a live price meanwhile.
   */
  private handleTickerInterest(data: TickerInterestState) {
    const interest = tickerInterestOf(data);
    if (interest) this._exchange.setTickerInterest?.(...interest);
  }

  private handleBuilderFee(data: { builderFeeBps?: unknown }) {
    const bps = builderFeeBpsOf(data);
    if (bps !== undefined) this._exchange.setBuilderFeeBps?.(bps);
  }

  /** `{ tickerReceipts }`: every symbol whose deliveries the page counts. */
  private handleTickerReceipts(data: { tickerReceipts?: unknown }) {
    const symbols = tickerReceiptsOf(data);
    if (symbols) this._exchange.setTickerReceipts?.(symbols);
  }

  /** `{ optionInterest: { viewId, symbols } }`: one chain view's rows; `symbols: []` closes it. */
  private handleOptionInterest(data: { optionInterest?: { viewId?: unknown; symbols?: unknown } }) {
    const interest = data?.optionInterest;
    if (typeof interest?.viewId !== 'string' || !Array.isArray(interest.symbols)) return;
    const symbols = interest.symbols.filter((symbol): symbol is string => typeof symbol === 'string');
    this._exchange.setOptionInterest?.(interest.viewId, symbols);
  }

  private readonly fetchingLeverage = new Set<string>();

  private handleActiveMarginSymbolChange(data: { activeMarginSymbol?: string }) {
    if (!this._metadata.fetchLeverageOnMarginSymbolChange) return;
    const symbol = data?.activeMarginSymbol;
    if (!symbol || this._exchange.store.fetchedLeverage[symbol] || this.fetchingLeverage.has(symbol)) return;
    this.fetchingLeverage.add(symbol);
    // The native read publishes SETTINGS. Pending UI requests do not fabricate state.
    void this._exchange
      .fetchLeverageForSymbol(symbol)
      .catch(() => undefined)
      .finally(() => this.fetchingLeverage.delete(symbol));
  }
}
