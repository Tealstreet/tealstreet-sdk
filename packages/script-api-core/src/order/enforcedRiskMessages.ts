import type { EnforcedRiskRefusal, EnforcedRiskUnknownBracketEntry } from './enforcedRisk';

type Entries = readonly EnforcedRiskUnknownBracketEntry[];
type StopAction = 'move' | 'moveFarther' | 'makeLarger' | 'makeSmaller';
type Recovery = 'none' | 'closer' | 'largerOrCloser' | 'cancelOrPastMarket';

/**
 * Stable semantic variants for hosts to translate without parsing the English fallback. `autoStop: true` (only on a book
 * with `autoStopLoss`) marks the auto stop loss wording: its translation must not ask the trader for a stop.
 */
export type EnforcedRiskMessageInfo =
  // Checked actions have no translation variant yet; hosts use the whole English fallback.
  | {
      readonly kind: 'checkedAdvice';
      readonly params: { readonly reason?: EnforcedRiskRefusal; readonly entries?: Entries };
    }
  | {
      readonly kind: 'riskReason';
      readonly params: { readonly reason: EnforcedRiskRefusal; readonly entries?: Entries; readonly autoStop?: true };
    }
  | { readonly kind: 'stopMissing'; readonly params: Record<string, never> }
  | { readonly kind: 'stopPastLimit'; readonly params: { readonly limit: number } }
  | { readonly kind: 'entryStopExceedsMaxLoss'; readonly params: Record<string, never> }
  | { readonly kind: 'marketAlternative'; readonly params: { readonly size?: string } }
  | {
      readonly kind: 'marketAlternativeWithStop';
      readonly params: { readonly stopPrice: number; readonly size?: string };
    }
  | { readonly kind: 'marketAlternativeRefused'; readonly params: { readonly why: EnforcedRiskMessageInfo } }
  | {
      readonly kind: 'restingOrderUnsupported';
      readonly params: { readonly advice: EnforcedRiskMessageInfo; readonly autoStop?: true };
    }
  | { readonly kind: 'openingSizeCap'; readonly params: { readonly availableSize: number } }
  | { readonly kind: 'openingUnreadBlockers'; readonly params: { readonly entries: Entries } }
  | {
      readonly kind: 'openingEntryStopRepair';
      readonly params: { readonly entry: EnforcedRiskUnknownBracketEntry; readonly stopPrice: number };
    }
  | {
      readonly kind: 'openingAmendCapped';
      readonly params: {
        readonly adjusted: 'size' | 'price';
        readonly nativeSize: number;
        readonly price: number;
        readonly requestedNativeSize: number;
        readonly requestedPrice: number;
      };
    }
  | {
      readonly kind: 'openingAmendRefused';
      readonly params: {
        readonly why: EnforcedRiskMessageInfo;
        readonly fittingPrice: number | null;
      };
    }
  | { readonly kind: 'openingAmendOver'; readonly params: Record<string, never> }
  | { readonly kind: 'openingAmendOrderNotFound'; readonly params: Record<string, never> }
  | { readonly kind: 'openingAmendNotOpening'; readonly params: Record<string, never> }
  /** The web already has it as `trade.enforced-risk-runtime-amend-stop-size`, a whole message with its own "Not changed." */
  | { readonly kind: 'openingAmendStopSize'; readonly params: Record<string, never> }
  | {
      readonly kind: 'openingRefused';
      readonly params: {
        readonly closing: 'flip' | 'taken' | 'resting' | 'noReduceOnly' | 'none';
        readonly why: EnforcedRiskMessageInfo;
      };
    }
  | {
      readonly kind: 'stopEditRefused';
      readonly params: {
        readonly action: StopAction;
        readonly why: EnforcedRiskMessageInfo;
        readonly recovery: Recovery;
      };
    }
  | { readonly kind: 'stopCloseWarning'; readonly params: { readonly entries: Entries } }
  | {
      readonly kind: 'unboundedTrade';
      /** `cancellable: false`: some named resting entry cannot be cancelled now, so only a stop is offered. */
      readonly params: {
        readonly entries: Entries;
        readonly preceding?: EnforcedRiskMessageInfo;
        readonly cancellable?: false;
        readonly autoStop?: true;
      };
    }
  | {
      readonly kind: 'stopEditUnbounded';
      readonly params: {
        readonly refusal?: EnforcedRiskMessageInfo;
        readonly entries: Entries;
        readonly autoStop?: true;
      };
    }
  | {
      readonly kind: 'stopEntriesStranded';
      readonly params: {
        readonly action: StopAction;
        readonly entries?: Entries;
        readonly covering?: number;
        readonly cancel: boolean;
        readonly pastMarket: boolean;
      };
    }
  | {
      readonly kind: 'stopLoweringExceedsMaxLoss';
      readonly params: {
        readonly action: 'move' | 'makeLarger';
        readonly entries: Entries;
        readonly nearest: number | null;
      };
    }
  | { readonly kind: 'stopPriceExceedsMaxLoss'; readonly params: { readonly farthest: number | null } }
  | { readonly kind: 'stopSizeExceedsMaxLoss'; readonly params: { readonly smallest: number | null } }
  | { readonly kind: 'stopCoversLess'; readonly params: { readonly smallest: number } }
  | { readonly kind: 'stopNewPriceUnreadable'; readonly params: Record<string, never> }
  | { readonly kind: 'stopCurrentPriceUnreadable'; readonly params: Record<string, never> }
  | { readonly kind: 'stopSizeUnreadable'; readonly params: Record<string, never> }
  | { readonly kind: 'stopLargerNotReduceOnly'; readonly params: Record<string, never> }
  | { readonly kind: 'stopSmallerPastMarket'; readonly params: Record<string, never> }
  | { readonly kind: 'stopLimitPastMarket'; readonly params: { readonly limit: number } }
  | { readonly kind: 'stopLimitExceeded'; readonly params: { readonly limit: number; readonly farthest: number } }
  | {
      readonly kind: 'entryStopRefused';
      readonly params: {
        readonly action: 'add' | 'move' | 'moveFarther';
        readonly why: EnforcedRiskMessageInfo;
      };
    }
  | { readonly kind: 'entryStopEntriesStranded'; readonly params: { readonly entries: Entries } }
  | { readonly kind: 'entryStopRemoval'; readonly params: { readonly hadStop: boolean } }
  | {
      readonly kind: 'autoStopUnavailable';
      readonly params: {
        readonly venueLabel: string;
        readonly reason: 'unknownVenue' | 'noGaplessReplace';
      };
    };

export interface EnforcedRiskMessage {
  readonly message: string;
  readonly messageInfo: EnforcedRiskMessageInfo;
}

/** English stays the fallback; an unrecognised kind must fall back to this whole message. */
export const riskMessage = (messageInfo: EnforcedRiskMessageInfo, message: string): EnforcedRiskMessage => ({
  message,
  messageInfo,
});
