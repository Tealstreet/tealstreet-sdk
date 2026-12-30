//! TS: enforcedRiskMessages.ts. Stable semantic variants for hosts to translate without parsing
//! the English fallback; an unrecognised kind falls back to the whole message.

use serde::{Deserialize, Serialize};

use crate::types::{Refusal, UnknownBracketEntry};

/// `Record<string, never>`: serializes as `{}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmptyParams {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopAction {
    Move,
    MoveFarther,
    MakeLarger,
    MakeSmaller,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Recovery {
    None,
    Closer,
    LargerOrCloser,
    CancelOrPastMarket,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OpeningClosing {
    Flip,
    Taken,
    Resting,
    NoReduceOnly,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AmendAdjusted {
    Size,
    Price,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EntryStopAction {
    Add,
    Move,
    MoveFarther,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LoweringAction {
    Move,
    MakeLarger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoStopUnavailableReason {
    UnknownVenue,
    NoGaplessReplace,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckedAdviceParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Refusal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<UnknownBracketEntry>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RiskReasonParams {
    pub reason: Refusal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<UnknownBracketEntry>>,
    /// `autoStop?: true`: present only as `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_stop: Option<crate::types::Literal<true>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitParams {
    pub limit: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketAlternativeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketAlternativeWithStopParams {
    pub stop_price: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhyParams {
    pub why: Box<MessageInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdviceParams {
    pub advice: Box<MessageInfo>,
    /// `autoStop?: true`: present only as `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_stop: Option<crate::types::Literal<true>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableSizeParams {
    pub available_size: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntriesParams {
    pub entries: Vec<UnknownBracketEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryStopRepairParams {
    pub entry: UnknownBracketEntry,
    pub stop_price: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StopCoversLessParams {
    pub smallest: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpeningAmendCappedParams {
    pub adjusted: AmendAdjusted,
    pub native_size: f64,
    pub price: f64,
    pub requested_native_size: f64,
    pub requested_price: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpeningAmendRefusedParams {
    pub why: Box<MessageInfo>,
    /// `number | null`, always present.
    #[serde(default)]
    pub fitting_price: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpeningRefusedParams {
    pub closing: OpeningClosing,
    pub why: Box<MessageInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopEditRefusedParams {
    pub action: StopAction,
    pub why: Box<MessageInfo>,
    pub recovery: Recovery,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnboundedTradeParams {
    pub entries: Vec<UnknownBracketEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preceding: Option<Box<MessageInfo>>,
    /// `cancellable?: false`: present only as `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellable: Option<crate::types::Literal<false>>,
    /// `autoStop?: true`: present only as `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_stop: Option<crate::types::Literal<true>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopEditUnboundedParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<Box<MessageInfo>>,
    pub entries: Vec<UnknownBracketEntry>,
    /// `autoStop?: true`: present only as `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_stop: Option<crate::types::Literal<true>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopEntriesStrandedParams {
    pub action: StopAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<UnknownBracketEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covering: Option<f64>,
    pub cancel: bool,
    pub past_market: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopLoweringExceedsMaxLossParams {
    pub action: LoweringAction,
    pub entries: Vec<UnknownBracketEntry>,
    /// `number | null`, always present.
    #[serde(default)]
    pub nearest: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FarthestParams {
    /// `number | null`, always present.
    #[serde(default)]
    pub farthest: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmallestParams {
    /// `number | null`, always present.
    #[serde(default)]
    pub smallest: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopLimitExceededParams {
    pub limit: f64,
    pub farthest: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryStopRefusedParams {
    pub action: EntryStopAction,
    pub why: Box<MessageInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryStopRemovalParams {
    pub had_stop: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopUnavailableParams {
    pub venue_label: String,
    pub reason: AutoStopUnavailableReason,
}

/// TS: EnforcedRiskMessageInfo (`{ kind, params }`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "params", rename_all = "camelCase")]
pub enum MessageInfo {
    CheckedAdvice(CheckedAdviceParams),
    RiskReason(RiskReasonParams),
    StopMissing(EmptyParams),
    StopPastLimit(LimitParams),
    EntryStopExceedsMaxLoss(EmptyParams),
    MarketAlternative(MarketAlternativeParams),
    MarketAlternativeWithStop(MarketAlternativeWithStopParams),
    MarketAlternativeRefused(WhyParams),
    RestingOrderUnsupported(AdviceParams),
    OpeningSizeCap(AvailableSizeParams),
    OpeningUnreadBlockers(EntriesParams),
    OpeningEntryStopRepair(EntryStopRepairParams),
    OpeningAmendCapped(OpeningAmendCappedParams),
    OpeningAmendRefused(OpeningAmendRefusedParams),
    OpeningAmendOver(EmptyParams),
    OpeningAmendOrderNotFound(EmptyParams),
    OpeningAmendNotOpening(EmptyParams),
    OpeningAmendStopSize(EmptyParams),
    OpeningRefused(OpeningRefusedParams),
    StopEditRefused(StopEditRefusedParams),
    StopCloseWarning(EntriesParams),
    UnboundedTrade(UnboundedTradeParams),
    StopEditUnbounded(StopEditUnboundedParams),
    StopEntriesStranded(StopEntriesStrandedParams),
    StopLoweringExceedsMaxLoss(StopLoweringExceedsMaxLossParams),
    StopPriceExceedsMaxLoss(FarthestParams),
    StopCoversLess(StopCoversLessParams),
    StopSizeExceedsMaxLoss(SmallestParams),
    StopNewPriceUnreadable(EmptyParams),
    StopCurrentPriceUnreadable(EmptyParams),
    StopSizeUnreadable(EmptyParams),
    StopLargerNotReduceOnly(EmptyParams),
    StopSmallerPastMarket(EmptyParams),
    StopLimitPastMarket(LimitParams),
    StopLimitExceeded(StopLimitExceededParams),
    EntryStopRefused(EntryStopRefusedParams),
    EntryStopEntriesStranded(EntriesParams),
    EntryStopRemoval(EntryStopRemovalParams),
    AutoStopUnavailable(AutoStopUnavailableParams),
}

/// TS: EnforcedRiskMessage.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub message: String,
    pub message_info: MessageInfo,
}

/// TS: riskMessage. English stays the fallback.
pub fn risk_message(message_info: MessageInfo, message: String) -> Message {
    Message {
        message,
        message_info,
    }
}
