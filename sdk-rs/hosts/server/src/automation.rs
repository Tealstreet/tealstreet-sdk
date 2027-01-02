//! Box automation dispatch (REALTIME_EVENTS_v1 §13.2b, TEAL-656): the router DO's signed
//! `/proof/automation/dispatch` runs one trigger action on an existing DELEGATED resident.
//!
//! The action is `cli-core`'s `ClassifiedOrderAction` (`classifyOrderCommand`, the DO's parse):
//! symbol as written and size unconverted. Here the resident resolves the market, converts the
//! size as `TradingBaseCommand.parseSizeAndConvertIfUsd` does, and checks the allowlist, the
//! size cap and the enforced-risk interim in that order (§13.5) before the typed placement.
//! Contract: `docs/plans/callers/teal-656-automation-dispatch.md`.
use crate::symbols::UnnamedMarket;
use base64::Engine as _;
use safe_cex_engine::model::{
    Balance, CurrencyBalance, InstrumentClassification, Market, Position, PositionSide, Ticker,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The router signs `ENVELOPE_DOMAIN || envelope bytes` with its Ed25519 dispatch key.
pub const ENVELOPE_DOMAIN: &[u8] = b"tealstreet/automation-dispatch/v1\0";
const FINGERPRINT_DOMAIN: &str = "tealstreet/automation-action/v1\0";
/// An envelope lives at most this long (§13.2b).
pub const ENVELOPE_TTL_MS: u64 = 10_000;
/// The signed request; the command is capped at 4 KiB before the DO classifies it.
pub const BODY_MAX: usize = 16 * 1024;
/// Base64 of the router's 32-byte Ed25519 public key. Without it every dispatch is refused.
pub const PUBLIC_KEY_ENV: &str = "TEALSTREET_AUTOMATION_DISPATCH_PUBLIC_KEY";
const ID_MAX: usize = 128;
/// The router's symbol length. An action may also hold the `|` of a Hyperliquid builder market
/// (`XYZ|TSLA-PERP`): the router writes the user's mapped market there as the account lists it.
const SYMBOL_MAX: usize = 40;
/// How many markets a symbol refusal names (`tealstreet_events::v1::MAX_SYMBOL_CHOICES`).
const CHOICES_MAX: usize = tealstreet_events::v1::MAX_SYMBOL_CHOICES;

/// Why a dispatch did nothing. The wire names are closed; hosts word them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    InvalidEnvelope,
    BadSignature,
    Expired,
    FingerprintDiffers,
    /// No dispatch key, or the box lacks the DELEGATED write capability for the venue.
    Unavailable,
    Draining,
    Fenced,
    NoSession,
    AccountNotFound,
    NotLoaded,
    /// Nothing fits; the refusal names the closest markets, when there are any.
    NoMarket,
    /// The symbol names a stock exchange and the account has no market marked as that stock.
    NoStockMarket,
    /// Several of the account's markets fit equally well; the refusal names them.
    AmbiguousSymbol,
    /// The coin is listed only in another contract multiple (`PEPE` / `1000PEPE`).
    ContractMultiplier,
    SymbolNotAllowed,
    OverSizeCap,
    /// A size or price the resident cannot read now (no ticker, balance or position size).
    SizeUnavailable,
    InvalidSize,
    InvalidPrice,
    NoPosition,
    /// A close over the cap needs a current position list, and it could not be read again.
    PositionsStale,
    /// A spot sell over the cap needs current coin balances, and none were read in time.
    BalancesStale,
    AmbiguousClose,
    RiskPolicyStale,
    EnforcedRiskOn,
    /// A governed opening's farthest-bracket fold was not acknowledged (§14, TEAL-837).
    BracketUnacknowledged,
    Busy,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidEnvelope => "invalidEnvelope",
            Self::BadSignature => "badSignature",
            Self::Expired => "expired",
            Self::FingerprintDiffers => "fingerprintDiffers",
            Self::Unavailable => "unavailable",
            Self::Draining => "draining",
            Self::Fenced => "fenced",
            Self::NoSession => "noSession",
            Self::AccountNotFound => "accountNotFound",
            Self::NotLoaded => "notLoaded",
            Self::NoMarket => "noMarket",
            Self::NoStockMarket => "noStockMarket",
            Self::AmbiguousSymbol => "ambiguousSymbol",
            Self::ContractMultiplier => "contractMultiplier",
            Self::SymbolNotAllowed => "symbolNotAllowed",
            Self::OverSizeCap => "overSizeCap",
            Self::SizeUnavailable => "sizeUnavailable",
            Self::InvalidSize => "invalidSize",
            Self::InvalidPrice => "invalidPrice",
            Self::NoPosition => "noPosition",
            Self::PositionsStale => "positionsStale",
            Self::BalancesStale => "balancesStale",
            Self::AmbiguousClose => "ambiguousClose",
            Self::RiskPolicyStale => "riskPolicyStale",
            Self::EnforcedRiskOn => "enforcedRiskOn",
            Self::BracketUnacknowledged => "bracketUnacknowledged",
            Self::Busy => "busy",
        }
    }

    /// Plain words for the audit line and the receipt's `message`.
    fn message(self) -> &'static str {
        match self {
            Self::NoSession => "This account isn't running in the cloud",
            Self::AccountNotFound => "This account isn't running in the cloud under that name",
            Self::NoMarket => "This account has no market that fits that symbol",
            Self::NoStockMarket => "This account has no market marked as that stock",
            Self::AmbiguousSymbol => "Several markets of this account fit that symbol equally well",
            Self::ContractMultiplier => {
                "This account lists that coin only with another contract multiplier"
            }
            Self::SymbolNotAllowed => "This automation isn't allowed to trade that market",
            Self::OverSizeCap => "The order is larger than this automation's size cap",
            Self::RiskPolicyStale => "Enforced risk settings haven't reached the cloud yet",
            Self::EnforcedRiskOn => "Automations can't open positions while enforced risk is on",
            Self::BracketUnacknowledged => {
                "The risk record couldn't be checked, so the order wasn't sent"
            }
            Self::NoPosition => "There is no position to size this from",
            Self::PositionsStale => {
                "The account's positions are out of date and couldn't be read again"
            }
            Self::BalancesStale => {
                "The account's balances are out of date and couldn't be read again"
            }
            Self::AmbiguousClose => "Both sides are open: name long or short to close a size",
            Self::Draining | Self::Fenced => "The cloud server is moving this account",
            _ => "The automation's order wasn't sent",
        }
    }
}

/// The DO's limits for this webhook, signed into every dispatch (§13.5).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Limits {
    /// The per-order cap in USD notional, required to open. It refuses; it never shrinks.
    #[serde(default)]
    pub max_order_usd: Option<f64>,
    /// Resolved markets of the target account (`Market.symbol`).
    #[serde(default)]
    pub symbols: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Source {
    Webhook,
    Alert,
    Study,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Webhook => "webhook",
            Self::Alert => "alert",
            Self::Study => "study",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed {
    envelope: String,
    signature: String,
}

/// A verified dispatch: everything the router signed.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Dispatch {
    pub v: u8,
    pub owner: String,
    pub account_digest: String,
    /// The exchange the automation was made for, as its `ExchangeName`.
    pub venue: String,
    pub trigger_id: String,
    pub automation_id: String,
    pub source: Source,
    pub intent_id: String,
    pub fingerprint: String,
    pub limits: Limits,
    /// The DO's newest risk-policy revision (§14).
    pub risk_revision: u64,
    pub expires_at_ms: u64,
    pub action: Value,
}

/// `cli-core`'s `ClassifiedOrderAction`, plus the chase start a trigger may carry. Closed like
/// the envelope; a kind without fields is `{}`, since serde lets a unit one carry anything.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Action {
    #[serde(rename_all = "camelCase")]
    Order {
        side: Side,
        symbol: String,
        size: OrderSize,
        entry: Entry,
        reduce_only: bool,
        post_only: bool,
        #[serde(default)]
        stop_loss: Option<PriceSpec>,
        #[serde(default)]
        take_profit: Option<PriceSpec>,
    },
    Close {
        target: CloseTarget,
        #[serde(default)]
        size: Option<OrderSize>,
    },
    /// A chase start: its job id comes back in the receipt (§13.2b).
    #[serde(rename_all = "camelCase")]
    Chase {
        side: Side,
        symbol: String,
        size: OrderSize,
        reduce_only: bool,
        max_attempts: u32,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    fn as_str(self) -> &'static str {
        match self {
            Self::Buy => "buy",
            Self::Sell => "sell",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Position,
    Balance,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum OrderSize {
    Usd {
        usd: f64,
    },
    #[serde(rename_all = "camelCase")]
    Percent {
        percent: f64,
        scope: Scope,
        default_scope: Scope,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Anchor {
    Last,
    Bid,
    Ask,
    Mark,
    Index,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Offset {
    Percent { percent: f64 },
    Amount { amount: f64 },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum PriceSpec {
    Absolute {
        price: f64,
    },
    Relative {
        anchor: Anchor,
        #[serde(default)]
        offset: Option<Offset>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Entry {
    Market {},
    Limit { price: PriceSpec },
    Best {},
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum CloseTarget {
    All {},
    Longs {},
    Shorts {},
    Symbol {
        symbol: String,
        #[serde(default)]
        side: Option<LegSide>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LegSide {
    Long,
    Short,
}

/// The canonical action hash the router stores beside the intent in its ledger.
pub fn fingerprint(intent_id: &str, venue: &str, action: &Value) -> Result<String, &'static str> {
    if crate::order_contract::key_time(intent_id).is_none() {
        return Err("invalid intent");
    }
    let value = json!({"action": action, "intentId": intent_id, "venue": venue});
    let mut canonical = String::from(FINGERPRINT_DOMAIN);
    crate::order_contract::canonical_value(&value, &mut canonical, 0)?;
    Ok(safe_cex_crypto::hex(&safe_cex_crypto::sha256(
        canonical.as_bytes(),
    )))
}

/// The router's public key from `PUBLIC_KEY_ENV`, read once. `None` refuses every dispatch.
pub fn dispatch_key() -> Option<[u8; 32]> {
    static KEY: std::sync::OnceLock<Option<[u8; 32]>> = std::sync::OnceLock::new();
    *KEY.get_or_init(|| parse_key(std::env::var(PUBLIC_KEY_ENV).ok().as_deref()))
}

pub fn parse_key(value: Option<&str>) -> Option<[u8; 32]> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value?.trim())
        .ok()?;
    let key: [u8; 32] = bytes.try_into().ok()?;
    // A point that does not decode verifies nothing: refuse it at load.
    safe_cex_crypto::ed25519::verify(b"", &key, &[0; 64])
        .is_ok()
        .then_some(key)
}

fn bounded_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= ID_MAX && value.bytes().all(|b| b.is_ascii_graphic())
}

/// Whether the envelope and its intent are still within their lives.
pub(crate) fn live(dispatch: &Dispatch, now_ms: u64) -> Result<(), Reason> {
    if dispatch.expires_at_ms <= now_ms || dispatch.expires_at_ms - now_ms > ENVELOPE_TTL_MS {
        return Err(Reason::Expired);
    }
    crate::order_contract::check_key(&dispatch.intent_id, now_ms).map_err(|_| Reason::Expired)
}

/// Verifies the signed envelope and its fingerprint, and that both are still `live`.
pub fn verify(body: &[u8], key: &[u8; 32], now_ms: u64) -> Result<(Dispatch, Action), Reason> {
    let verified = authenticate(body, key)?;
    live(&verified.0, now_ms)?;
    Ok(verified)
}

/// `verify` without the clock: a repeat may arrive after its first copy's envelope expired.
fn authenticate(body: &[u8], key: &[u8; 32]) -> Result<(Dispatch, Action), Reason> {
    let signed: Signed = serde_json::from_slice(body).map_err(|_| Reason::InvalidEnvelope)?;
    let standard = base64::engine::general_purpose::STANDARD;
    let envelope = standard
        .decode(&signed.envelope)
        .map_err(|_| Reason::InvalidEnvelope)?;
    let signature = standard
        .decode(&signed.signature)
        .map_err(|_| Reason::InvalidEnvelope)?;
    let message = [ENVELOPE_DOMAIN, &envelope].concat();
    if !safe_cex_crypto::ed25519::verify(&message, key, &signature).unwrap_or(false) {
        return Err(Reason::BadSignature);
    }
    let dispatch: Dispatch =
        serde_json::from_slice(&envelope).map_err(|_| Reason::InvalidEnvelope)?;
    if dispatch.v != 1
        || dispatch.owner.is_empty()
        || dispatch.owner.len() > 512
        || dispatch.owner.chars().any(char::is_control)
        || dispatch.account_digest.len() != 64
        || !dispatch
            .account_digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !bounded_id(&dispatch.venue)
        || !bounded_id(&dispatch.trigger_id)
        || !bounded_id(&dispatch.automation_id)
    {
        return Err(Reason::InvalidEnvelope);
    }
    match fingerprint(&dispatch.intent_id, &dispatch.venue, &dispatch.action) {
        Ok(value) if value == dispatch.fingerprint => {}
        _ => return Err(Reason::FingerprintDiffers),
    }
    let action: Action =
        serde_json::from_value(dispatch.action.clone()).map_err(|_| Reason::InvalidEnvelope)?;
    let symbol_ok = |symbol: &str| {
        !symbol.is_empty()
            && symbol.len() <= SYMBOL_MAX
            && symbol
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_/.:|".contains(&b))
    };
    let symbols_ok = match &action {
        Action::Order { symbol, .. } | Action::Chase { symbol, .. } => symbol_ok(symbol),
        Action::Close {
            target: CloseTarget::Symbol { symbol, .. },
            ..
        } => symbol_ok(symbol),
        Action::Close { .. } => true,
    };
    if !symbols_ok {
        return Err(Reason::InvalidEnvelope);
    }
    Ok((dispatch, action))
}

/// The enforced-risk interim (§14): an automated opening needs the resident's reported policy
/// at the DO's newest revision or later, with enforced risk off. Closes never reach this.
pub fn risk_gate(reported: Option<(u64, bool)>, newest: u64) -> Result<(), Reason> {
    match reported {
        Some((revision, _)) if revision < newest => Err(Reason::RiskPolicyStale),
        None => Err(Reason::RiskPolicyStale),
        Some((_, true)) => Err(Reason::EnforcedRiskOn),
        Some((_, false)) => Ok(()),
    }
}

/// The resident's reported policy, `(revision, enforced risk on)`.
/// None until a client reports one, so an automated opening is refused `riskPolicyStale`.
pub fn reported_risk_policy(account: &crate::accounts::Account) -> Option<(u64, bool)> {
    account.running.automation_risk_policy()
}

/// §14: a governed opening reads the trader's farthest-bracket record under every label the box
/// knows for the account, folding in the farthest stop it carries, through the web app's box route
/// and the router's own envelope, and goes only once every label answered (TEAL-837). `Ok(None)`:
/// nothing opens. A governed chase start is refused: the web host's algo starts skip the fold but
/// still decide on the record, which the route cannot read for a chase yet. Contract:
/// `docs/plans/callers/teal-837-farthest-bracket-fold.md`.
pub async fn fold_brackets(
    folder: Option<&crate::farthest_brackets::Folder>,
    body: &[u8],
    dispatch: &Dispatch,
    labels: &[String],
    work: &Work,
    who: &crate::audit::Who,
    now_ms: u64,
) -> Result<Option<crate::farthest_brackets::Folded>, Reason> {
    use crate::farthest_brackets::{Unacknowledged, audit_fields, opening};
    let opening = match work {
        Work::Orders(orders) => opening(orders),
        Work::Chase(chase) if chase["reduceOnly"] != true => Err(Unacknowledged::Unsupported),
        Work::Chase(_) | Work::Nothing => Ok(None),
    };
    let started = std::time::Instant::now();
    // The route acts only while both the envelope and its intent are live.
    let deadline = deadline_ms(dispatch);
    let result = match (opening.as_ref(), folder) {
        (Ok(None), _) => return Ok(None),
        (Err(cause), _) => Err(*cause),
        (Ok(Some(_)), None) => Err(Unacknowledged::Unconfigured),
        (Ok(Some(opening)), Some(folder)) => match serde_json::from_slice::<Signed>(body) {
            Ok(signed) => {
                folder
                    .fold(
                        &signed.envelope,
                        &signed.signature,
                        labels,
                        opening,
                        deadline,
                        now_ms,
                    )
                    .await
            }
            Err(_) => Err(Unacknowledged::Malformed),
        },
    };
    let folds = matches!(&opening, Ok(Some(opening)) if opening.stop.is_some());
    let mut fields = audit_fields(&result, folds, labels.len(), started.elapsed());
    fields.insert("triggerId".into(), dispatch.trigger_id.clone().into());
    fields.insert("intentId".into(), dispatch.intent_id.clone().into());
    let outcome = if result.is_ok() {
        "ok"
    } else {
        "unacknowledged"
    };
    crate::audit::log(who, "automation", &fields, outcome.into());
    result.map(Some).map_err(|cause| match cause {
        Unacknowledged::Expired => Reason::Expired,
        _ => Reason::BracketUnacknowledged,
    })
}

/// A governed opening's step before it goes (§14): ask the record under the account's labels,
/// then recheck what the round trip may have outlived, since it can use most of the envelope's
/// life. Once TEAL-835 sizes governed openings down, its decision runs before this step and
/// again on the answer, as the web host decides, folds and decides again.
pub async fn admit_governed(
    registry: &crate::accounts::Registry,
    account: &crate::accounts::Account,
    folder: Option<&crate::farthest_brackets::Folder>,
    body: &[u8],
    dispatch: &Dispatch,
    work: &Work,
    clock: &(dyn Fn() -> u64 + Sync),
) -> Result<Option<crate::farthest_brackets::Folded>, Reason> {
    let who = crate::audit::Who {
        user: account.user.clone(),
        account: account.name.clone(),
        venue: account.venue.clone(),
    };
    let labels: Vec<String> = account.known_labels().into_iter().collect();
    let folded = fold_brackets(folder, body, dispatch, &labels, work, &who, clock()).await?;
    if folded.is_none() {
        return Ok(None);
    }
    let now = clock();
    let intent_live = crate::order_contract::key_time(&dispatch.intent_id)
        .is_some_and(|created| crate::order_contract::key_age(created, now).is_ok());
    if now >= dispatch.expires_at_ms || !intent_live {
        return Err(Reason::Expired);
    }
    if registry.drain_state() != crate::accounts::Drain::Off {
        return Err(Reason::Draining);
    }
    // A Cosigned choice during the round trip returns the account to the browser's signer.
    if account.delegated().is_none() {
        return Err(Reason::NoSession);
    }
    if !account.running.io_allowed() {
        return Err(Reason::Fenced);
    }
    Ok(folded)
}

/// What the store holds for planning, read in one engine turn.
pub struct View<'a> {
    pub venue: &'a str,
    pub markets: &'a [Market],
    /// What the venue marks its markets as, by market index (`Store::instrument_classifications`).
    pub labels: &'a [InstrumentClassification],
    pub tickers: &'a [Ticker],
    pub positions: &'a [Position],
    pub balance: Option<&'a Balance>,
    pub markets_loaded: bool,
    pub positions_loaded: bool,
    /// The private stream dropped and the positions have not been listed since.
    pub positions_stale: bool,
    /// What the account holds of each currency; empty until the venue reports it.
    pub currencies: &'a [CurrencyBalance],
    /// Whether they were read whole since the private stream last dropped
    /// (`Store::currency_balances_current`).
    pub currencies_current: bool,
    /// Whether the venue itself holds a reduce-only order on this symbol to reducing
    /// (`Capabilities::reduce_only_enforced`).
    pub reduce_only_enforced: &'a dyn Fn(&str) -> bool,
}

/// The market an action resolved to, for the receipt and the audit (§13.7).
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub symbol: String,
    pub step: crate::symbols::MatchStep,
}

impl Resolved {
    pub fn to_json(&self) -> Value {
        let step = match self.step {
            crate::symbols::MatchStep::Exact => "exact",
            crate::symbols::MatchStep::TradingView => "tradingView",
            crate::symbols::MatchStep::Canonical => "canonical",
            crate::symbols::MatchStep::BaseQuote => "baseQuote",
        };
        json!({"symbol": self.symbol, "step": step})
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Work {
    /// `PlaceOrderOpts` JSON, one per order; a `close longs` sends one per position.
    Orders(Vec<Value>),
    /// `ChaserOptions` JSON.
    Chase(Value),
    /// A close with nothing to close: applied, a no-op (§13.4).
    Nothing,
}

/// Why an amount over the size cap was let through (TEAL-566), as the audit names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapExempt {
    /// A reduce-only order or chase the venue itself holds to reducing.
    ReduceOnlyEnforced,
    /// A close sized from a current position list.
    CloseCurrentList,
    /// A close sized from an out-of-date list, which the venue holds to reducing.
    CloseEnforced,
    /// A spot sell of coins the account holds free.
    SpotHeld,
}

impl CapExempt {
    fn as_str(self) -> &'static str {
        match self {
            Self::ReduceOnlyEnforced => "reduceOnlyEnforced",
            Self::CloseCurrentList => "closeCurrentList",
            Self::CloseEnforced => "closeEnforced",
            Self::SpotHeld => "spotHeld",
        }
    }
}

/// What the size cap and the position did to an action's amounts, for the audit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapRecord {
    pub exempt: Option<CapExempt>,
    /// An amount was cut to the position it reduces.
    pub capped: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub symbol_input: Option<String>,
    pub market: Option<Resolved>,
    /// Whether enforced risk governs it: an opening, on a market the mode covers (not spot).
    pub opening: bool,
    pub work: Work,
    pub cap: CapRecord,
}

/// What stopped a plan, with what it had resolved by then.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub reason: Reason,
    pub symbol_input: Option<String>,
    pub market: Option<Resolved>,
    /// With `NoMarket`, `AmbiguousSymbol` and `ContractMultiplier`: the markets it names, capped.
    pub choices: Vec<String>,
}

/// Resolves, sizes and limits one action (§13.5 order: market, allowlist, size, cap).
/// Enforced risk is checked by the caller on `Plan::opening`.
pub fn plan(action: &Action, limits: &Limits, view: &View<'_>) -> Result<Plan, Refusal> {
    let input = match action {
        Action::Order { symbol, .. } | Action::Chase { symbol, .. } => Some(symbol.clone()),
        Action::Close {
            target: CloseTarget::Symbol { symbol, .. },
            ..
        } => Some(symbol.clone()),
        Action::Close { .. } => None,
    };
    let refuse = |reason, market: Option<&Resolved>| Refusal {
        reason,
        symbol_input: input.clone(),
        market: market.cloned(),
        choices: Vec::new(),
    };
    if !view.markets_loaded {
        return Err(refuse(Reason::NotLoaded, None));
    }
    let allowed = |symbol: &str| {
        limits
            .symbols
            .as_ref()
            .is_none_or(|list| list.iter().any(|allowed| allowed == symbol))
    };
    let resolved = match &input {
        Some(input) => {
            // Nobody is there to correct a guess, so several that fit are refused by name.
            let (market, step) =
                crate::symbols::named_account_market(input, view.venue, view.markets, view.labels)
                    .map_err(|unnamed| {
                        let (reason, markets) = match unnamed {
                            UnnamedMarket::NoMarket(near) => (Reason::NoMarket, near),
                            UnnamedMarket::NoStockMarket => (Reason::NoStockMarket, Vec::new()),
                            UnnamedMarket::Ambiguous(fit) => (Reason::AmbiguousSymbol, fit),
                            UnnamedMarket::Multiplier(fit) => (Reason::ContractMultiplier, fit),
                        };
                        let named = markets.iter().take(CHOICES_MAX);
                        Refusal {
                            choices: named.map(|market| market.symbol.clone()).collect(),
                            ..refuse(reason, None)
                        }
                    })?;
            let resolved = Resolved {
                symbol: market.symbol.clone(),
                step,
            };
            if !allowed(&market.symbol) {
                return Err(refuse(Reason::SymbolNotAllowed, Some(&resolved)));
            }
            Some((market, resolved))
        }
        None => None,
    };
    let with = |work, opening, cap| Plan {
        symbol_input: input.clone(),
        market: resolved.as_ref().map(|(_, resolved)| resolved.clone()),
        opening,
        work,
        cap,
    };
    let market_ref = resolved.as_ref().map(|(_, r)| r);
    // An opening needs its cap. Enforced risk leaves spot alone, as it does for hand-placed orders.
    let governed = |market: &Market, side: Side, reduce_only: bool| {
        let spot = market.is_spot == Some(true);
        let opens = if spot {
            side == Side::Buy
        } else {
            !reduce_only || !(view.reduce_only_enforced)(&market.symbol)
        };
        if opens && limits.max_order_usd.is_none() {
            return Err(refuse(Reason::OverSizeCap, market_ref));
        }
        Ok(opens && !spot)
    };
    match action {
        Action::Order {
            side,
            size,
            entry,
            reduce_only,
            post_only,
            stop_loss,
            take_profit,
            ..
        } => {
            let (market, _) = resolved.as_ref().expect("an order names a market");
            let opening = governed(market, *side, *reduce_only)?;
            let sizing = Sizing::new(market, view);
            let price = match entry {
                Entry::Market {} => None,
                Entry::Limit { price } => {
                    Some(sizing.price(price).map_err(|r| refuse(r, market_ref))?)
                }
                Entry::Best {} => Some(sizing.best(*side).map_err(|r| refuse(r, market_ref))?),
            };
            let reduce_side = reduce_only.then_some(match side {
                Side::Buy => PositionSide::Short,
                Side::Sell => PositionSide::Long,
            });
            let default = if *reduce_only {
                Scope::Position
            } else {
                Scope::Balance
            };
            let amount = sizing
                .amount(size, reduce_side, default, price)
                .map_err(|r| refuse(r, market_ref))?;
            let (amount, cap) = sizing
                .capped(amount, *side, price, *reduce_only, limits)
                .map_err(|r| refuse(r, market_ref))?;
            let bracket = |spec: &Option<PriceSpec>| {
                spec.as_ref()
                    .map(|spec| sizing.price(spec))
                    .transpose()
                    .map_err(|r| refuse(r, market_ref))
            };
            let (stop_loss, take_profit) = (bracket(stop_loss)?, bracket(take_profit)?);
            let mut order = json!({
                "symbol": market.symbol,
                "type": if price.is_some() { "limit" } else { "market" },
                "side": side.as_str(),
                "amount": amount,
            });
            if let Some(price) = price {
                order["price"] = price.into();
                order["timeInForce"] = if *post_only {
                    "PostOnly"
                } else {
                    "GoodTillCancel"
                }
                .into();
            }
            if *reduce_only {
                order["reduceOnly"] = true.into();
            }
            if let Some(stop) = stop_loss {
                order["stopLoss"] = stop.into();
            }
            if let Some(tp) = take_profit {
                order["takeProfit"] = tp.into();
            }
            Ok(with(Work::Orders(vec![order]), opening, cap))
        }
        Action::Chase {
            side,
            size,
            reduce_only,
            max_attempts,
            ..
        } => {
            let (market, _) = resolved.as_ref().expect("a chase names a market");
            let opening = governed(market, *side, *reduce_only)?;
            let sizing = Sizing::new(market, view);
            let reduce_side = reduce_only.then_some(match side {
                Side::Buy => PositionSide::Short,
                Side::Sell => PositionSide::Long,
            });
            let default = if *reduce_only {
                Scope::Position
            } else {
                Scope::Balance
            };
            // A chase rests at its side's best price, which converts its notional.
            let price = sizing.best(*side).map_err(|r| refuse(r, market_ref))?;
            let amount = sizing
                .amount(size, reduce_side, default, Some(price))
                .map_err(|r| refuse(r, market_ref))?;
            let (amount, cap) = sizing
                .capped(amount, *side, Some(price), *reduce_only, limits)
                .map_err(|r| refuse(r, market_ref))?;
            let chase = json!({
                "symbol": market.symbol,
                "size": amount,
                "side": side.as_str(),
                "maxAttempts": max_attempts,
                "reduceOnly": reduce_only,
                "origin": "automation",
            });
            Ok(with(Work::Chase(chase), opening, cap))
        }
        Action::Close { target, size } => {
            if !view.positions_loaded {
                return Err(refuse(Reason::NotLoaded, market_ref));
            }
            let mut orders = Vec::new();
            let mut cap = CapRecord::default();
            match target {
                CloseTarget::Symbol { side, .. } => {
                    let (market, _) = resolved.as_ref().expect("a symbol close names a market");
                    let legs: Vec<&Position> = open_positions(view.positions)
                        .filter(|p| p.symbol == market.symbol)
                        .filter(|p| side.is_none_or(|side| leg_side(side) == p.side))
                        .collect();
                    if size.is_some() && legs.len() > 1 {
                        return Err(refuse(Reason::AmbiguousClose, market_ref));
                    }
                    let sizing = Sizing::new(market, view);
                    for position in legs {
                        let full = sizing
                            .native_position(position)
                            .map_err(|r| refuse(r, market_ref))?;
                        let amount = match size {
                            Some(size) => sizing
                                .amount(size, Some(position.side), Scope::Position, None)
                                .map_err(|r| refuse(r, market_ref))?
                                .abs(),
                            None => full,
                        };
                        cap.capped |= amount > full;
                        let amount = amount.min(full);
                        let exempt = sizing
                            .check_close(amount, position.side, limits)
                            .map_err(|r| refuse(r, market_ref))?;
                        cap.exempt = cap.exempt.or(exempt);
                        orders.push(close_order(&market.symbol, position.side, amount));
                    }
                }
                CloseTarget::All {} | CloseTarget::Longs {} | CloseTarget::Shorts {} => {
                    for position in open_positions(view.positions).filter(|p| match target {
                        CloseTarget::Longs {} => p.side == PositionSide::Long,
                        CloseTarget::Shorts {} => p.side == PositionSide::Short,
                        _ => true,
                    }) {
                        // An allowlist limits what an automation touches, global closes included.
                        if !allowed(&position.symbol) {
                            continue;
                        }
                        let Some(market) =
                            view.markets.iter().find(|m| m.symbol == position.symbol)
                        else {
                            return Err(refuse(Reason::NoMarket, None));
                        };
                        let sizing = Sizing::new(market, view);
                        let full = sizing
                            .native_position(position)
                            .map_err(|r| refuse(r, None))?;
                        let amount = match size {
                            Some(size) => sizing
                                .amount(size, Some(position.side), Scope::Position, None)
                                .map_err(|r| refuse(r, None))?
                                .abs(),
                            None => full,
                        };
                        cap.capped |= amount > full;
                        let amount = amount.min(full);
                        let exempt = sizing
                            .check_close(amount, position.side, limits)
                            .map_err(|r| refuse(r, None))?;
                        cap.exempt = cap.exempt.or(exempt);
                        orders.push(close_order(&market.symbol, position.side, amount));
                    }
                }
            }
            Ok(with(
                if orders.is_empty() {
                    Work::Nothing
                } else {
                    Work::Orders(orders)
                },
                false,
                cap,
            ))
        }
    }
}

fn leg_side(side: LegSide) -> PositionSide {
    match side {
        LegSide::Long => PositionSide::Long,
        LegSide::Short => PositionSide::Short,
    }
}

fn close_side(leg: PositionSide) -> Side {
    if leg == PositionSide::Long {
        Side::Sell
    } else {
        Side::Buy
    }
}

fn open_positions(positions: &[Position]) -> impl Iterator<Item = &Position> {
    positions.iter().filter(|p| p.contracts != 0.0)
}

fn close_order(symbol: &str, side: PositionSide, amount: f64) -> Value {
    json!({
        "symbol": symbol,
        "type": "market",
        "side": close_side(side).as_str(),
        "amount": amount,
        "reduceOnly": true,
    })
}

/// `parseSizeAndConvertIfUsd` and its helpers over one market.
struct Sizing<'a> {
    market: &'a Market,
    view: &'a View<'a>,
}

impl<'a> Sizing<'a> {
    fn new(market: &'a Market, view: &'a View<'a>) -> Self {
        Self { market, view }
    }

    fn ticker(&self) -> Option<&Ticker> {
        self.view
            .tickers
            .iter()
            .find(|t| t.symbol == self.market.symbol)
    }

    fn contract_size(&self) -> f64 {
        self.market
            .contract_size
            .filter(|size| size.is_finite() && *size > 0.0)
            .unwrap_or(1.0)
    }

    /// MEXC sizes in base on native rails (`nativeAmountRules`); every other venue in its step.
    fn base_rails(&self) -> bool {
        self.view.venue == "mexc"
    }

    fn step(&self) -> f64 {
        let precision = self.market.precision.amount;
        let precision = if precision > 0.0 { precision } else { 1e-8 };
        if self.base_rails() {
            precision / self.contract_size()
        } else {
            precision
        }
    }

    /// `roundParsedSize`: down for an opening size (TEAL-1400), to the nearest step for a close.
    /// MEXC's close goes to the engine as it is.
    fn round(&self, raw: f64, closing: bool) -> f64 {
        match closing {
            false => safe_cex_engine::num::floor_to_step(raw, self.step()),
            true if self.base_rails() => raw,
            true => safe_cex_engine::num::adjust(raw, self.step()),
        }
    }

    /// `prepareCliAmendPrice`: tick-rounded, finite and positive, at or above the minimum.
    fn round_price(&self, price: f64) -> Result<f64, Reason> {
        let tick = self.market.precision.price;
        let rounded = round_to_nearest_multiple(price, if tick > 0.0 { tick } else { 1e-8 });
        if !rounded.is_finite()
            || rounded <= 0.0
            || self
                .market
                .limits
                .price
                .as_ref()
                .is_some_and(|limits| rounded < limits.min)
        {
            return Err(Reason::InvalidPrice);
        }
        Ok(rounded)
    }

    fn anchor(&self, anchor: Anchor) -> Result<f64, Reason> {
        let ticker = self.ticker().ok_or(Reason::SizeUnavailable)?;
        let value = match anchor {
            Anchor::Last => ticker.last,
            Anchor::Bid => ticker.bid,
            Anchor::Ask => ticker.ask,
            Anchor::Mark => ticker.mark,
            Anchor::Index => ticker.index,
        };
        if value.is_finite() && value > 0.0 {
            Ok(value)
        } else {
            Err(Reason::SizeUnavailable)
        }
    }

    /// A `PriceSpec` at the order's own market: an amount offset adds with safe-math `add`.
    fn price(&self, spec: &PriceSpec) -> Result<f64, Reason> {
        let raw = match *spec {
            PriceSpec::Absolute { price } => price,
            PriceSpec::Relative { anchor, offset } => {
                let base = self.anchor(anchor)?;
                match offset {
                    None => base,
                    Some(Offset::Amount { amount }) => {
                        safe_cex_engine::num::decimal_subtract(base, -amount)
                    }
                    Some(Offset::Percent { percent }) => base + base * percent / 100.0,
                }
            }
        };
        self.round_price(raw)
    }

    /// `handleBestOrder`: best bid for a buy, best ask for a sell, else the last price.
    fn best(&self, side: Side) -> Result<f64, Reason> {
        let ticker = self.ticker().ok_or(Reason::SizeUnavailable)?;
        let best = match side {
            Side::Buy => ticker.bid,
            Side::Sell => ticker.ask,
        };
        let price = if best.is_finite() && best > 0.0 {
            best
        } else {
            ticker.last
        };
        if !(price.is_finite() && price > 0.0) {
            return Err(Reason::SizeUnavailable);
        }
        self.round_price(price)
    }

    fn native_position(&self, position: &Position) -> Result<f64, Reason> {
        let native = safe_cex_position_math::native_position_size(
            &safe_cex_position_math::NativeSizeInputs {
                contracts: Some(position.contracts),
                notional: Some(position.notional),
                contracts_native: None,
            },
            &safe_cex_position_math::NativeSizeMarket {
                contract_size: self.market.contract_size,
                is_inverse: self.market.is_inverse,
            },
        );
        native
            .filter(|amount| amount.is_finite() && *amount > 0.0)
            .ok_or(Reason::SizeUnavailable)
    }

    /// The price a notional converts at: the order's own, else the last price.
    fn conversion_price(&self, price: Option<f64>) -> Result<f64, Reason> {
        match price {
            Some(price) => Ok(price),
            None => self.anchor(Anchor::Last),
        }
    }

    /// `parseSizeAndConvertIfUsd` (`baseToNativeContracts` included), then the zero check of
    /// `parseSizeForEntry`: native contracts, finite and positive.
    fn amount(
        &self,
        size: &OrderSize,
        side: Option<PositionSide>,
        default_scope: Scope,
        price: Option<f64>,
    ) -> Result<f64, Reason> {
        let inverse = self.market.is_inverse == Some(true);
        let closing = default_scope == Scope::Position;
        let amount = match *size {
            OrderSize::Usd { usd } => {
                if !(usd.is_finite() && usd > 0.0) {
                    return Err(Reason::InvalidSize);
                }
                if inverse {
                    self.round(usd / self.contract_size(), closing)
                } else {
                    let base = usd / self.conversion_price(price)?;
                    self.round(base / self.contract_size(), closing)
                }
            }
            OrderSize::Percent { percent, scope, .. } => {
                if !(percent.is_finite() && percent > 0.0) {
                    return Err(Reason::InvalidSize);
                }
                match scope {
                    Scope::Position => {
                        if !self.view.positions_loaded {
                            return Err(Reason::NotLoaded);
                        }
                        let position = open_positions(self.view.positions)
                            .find(|p| {
                                p.symbol == self.market.symbol && side.is_none_or(|s| p.side == s)
                            })
                            .ok_or(Reason::NoPosition)?;
                        let full = self.native_position(position)?;
                        if closing {
                            // `roundPercentageCloseSize`: 100% keeps the exact native size.
                            let percent = percent.min(100.0);
                            if percent == 100.0 {
                                full
                            } else {
                                round_to_nearest_multiple_down(
                                    full * (percent / 100.0),
                                    self.step(),
                                )
                            }
                        } else {
                            self.round(full * percent / 100.0, closing)
                        }
                    }
                    Scope::Balance => {
                        let balance = self.view.balance.ok_or(Reason::SizeUnavailable)?;
                        if !balance.free.is_finite() {
                            return Err(Reason::SizeUnavailable);
                        }
                        let leverage = self
                            .view
                            .positions
                            .iter()
                            .find(|p| p.symbol == self.market.symbol && p.contracts != 0.0)
                            .map_or(1.0, |p| p.leverage);
                        let notional = balance.free * leverage * percent / 100.0;
                        if inverse {
                            self.round(notional / self.contract_size(), closing)
                        } else {
                            let base = notional / self.conversion_price(price)?;
                            self.round(base / self.contract_size(), closing)
                        }
                    }
                }
            }
        };
        if amount.is_finite() && amount > 0.0 {
            Ok(amount)
        } else {
            Err(Reason::InvalidSize)
        }
    }

    /// The price a cap is measured at. A sell counts at the higher of its limit and the current
    /// bid, or the last price without a bid; with neither it cannot be measured.
    fn cap_price(&self, side: Side, price: Option<f64>) -> Result<f64, Reason> {
        if side == Side::Buy {
            return self.conversion_price(price);
        }
        let now = self
            .anchor(Anchor::Bid)
            .or_else(|_| self.anchor(Anchor::Last))?;
        Ok(price.map_or(now, |price| price.max(now)))
    }

    /// Whether the venue itself holds a reduce-only order here to reducing; no spot market does.
    fn held_to_reducing(&self) -> bool {
        self.market.is_spot != Some(true) && (self.view.reduce_only_enforced)(&self.market.symbol)
    }

    /// Whether a spot sell only sells coins the account holds free, which only a current balance
    /// can say.
    fn sells_held_coins(&self, amount: f64, side: Side) -> Result<bool, Reason> {
        if self.market.is_spot != Some(true) || side != Side::Sell {
            return Ok(false);
        }
        if !self.view.currencies_current {
            return Err(Reason::BalancesStale);
        }
        Ok(self
            .view
            .currencies
            .iter()
            .find(|held| held.currency == self.market.base)
            .is_some_and(|held| amount * self.contract_size() <= held.balance.free))
    }

    /// An order's amount once the cap has judged it. Over the cap only an order that can do nothing
    /// but shrink what is held passes (TEAL-566), and never for more than a current position.
    fn capped(
        &self,
        amount: f64,
        side: Side,
        price: Option<f64>,
        reduce_only: bool,
        limits: &Limits,
    ) -> Result<(f64, CapRecord), Reason> {
        let Err(over) = self.check_cap(amount, side, price, limits) else {
            return Ok((amount, CapRecord::default()));
        };
        let passed = |exempt, sent: f64| {
            let record = CapRecord {
                exempt: Some(exempt),
                capped: sent < amount,
            };
            (sent, record)
        };
        if self.sells_held_coins(amount, side)? {
            return Ok(passed(CapExempt::SpotHeld, amount));
        }
        if !(reduce_only && self.held_to_reducing()) {
            return Err(over);
        }
        // An out-of-date list could cut the order short; the venue holds it to the position anyway.
        let reduced = open_positions(self.view.positions)
            .filter(|_| self.view.positions_loaded && !self.view.positions_stale)
            .find(|p| p.symbol == self.market.symbol && close_side(p.side) == side);
        let sent = match reduced {
            Some(position) => amount.min(self.native_position(position)?),
            None => amount,
        };
        Ok(passed(CapExempt::ReduceOnlyEnforced, sent))
    }

    /// A close leg, already sized to its position, may exceed the cap. Where the venue does not hold
    /// it to reducing, an out-of-date list could make it open the other side, so that is refused.
    fn check_close(
        &self,
        amount: f64,
        leg: PositionSide,
        limits: &Limits,
    ) -> Result<Option<CapExempt>, Reason> {
        let within = self
            .check_cap(amount, close_side(leg), None, limits)
            .is_ok();
        if within {
            Ok(None)
        } else if !self.view.positions_stale {
            Ok(Some(CapExempt::CloseCurrentList))
        } else if self.held_to_reducing() {
            Ok(Some(CapExempt::CloseEnforced))
        } else {
            Err(Reason::PositionsStale)
        }
    }

    /// The cap compares the converted, rounded order's USD notional; it refuses, never shrinks.
    fn check_cap(
        &self,
        amount: f64,
        side: Side,
        price: Option<f64>,
        limits: &Limits,
    ) -> Result<(), Reason> {
        let Some(cap) = limits.max_order_usd else {
            return Ok(());
        };
        // Only a linear USD-quoted or inverse USD market can be compared with a USD cap.
        let notional = if self.market.is_inverse == Some(true) {
            amount * self.contract_size()
        } else if crate::symbols::USD_QUOTES.contains(&self.market.quote.as_str()) {
            amount * self.contract_size() * self.cap_price(side, price)?
        } else {
            return Err(Reason::SizeUnavailable);
        };
        if !notional.is_finite() || !cap.is_finite() {
            return Err(Reason::SizeUnavailable);
        }
        if notional > cap {
            return Err(Reason::OverSizeCap);
        }
        Ok(())
    }
}

/// TS `roundToNearestMultiple` (`@tealstreet/math`), through `handleRoundingError`.
fn round_to_nearest_multiple(n: f64, m: f64) -> f64 {
    rounding_error(safe_cex_engine::num::round_half_up(n / m) * m)
}

/// TS `roundToNearestMultipleDown`: floors to a multiple, except a quotient within a relative
/// 1e-12 of an integer is that integer.
fn round_to_nearest_multiple_down(n: f64, m: f64) -> f64 {
    let quotient = n / m;
    let nearest = safe_cex_engine::num::round_half_up(quotient);
    let exact = (quotient - nearest).abs() <= quotient.abs().max(1.0) * 1e-12;
    rounding_error((if exact { nearest } else { quotient.floor() }) * m)
}

/// TS `handleRoundingError`: `Number(value.toFixed(10))`, NaN as zero.
fn rounding_error(value: f64) -> f64 {
    if value.is_nan() {
        0.0
    } else {
        format!("{value:.10}").parse().unwrap_or(value)
    }
}

/// One dispatch's receipt (§13.2b): the outcome, the input and the market it resolved.
pub struct Receipt<'a> {
    pub dispatch: &'a Dispatch,
    pub symbol_input: Option<&'a str>,
    pub market: Option<&'a Resolved>,
    /// The markets a symbol refusal names (`Refusal::choices`).
    pub choices: &'a [String],
    /// How the size cap was applied (`Plan::cap`).
    pub cap: CapRecord,
}

impl Receipt<'_> {
    fn base(&self, outcome: &str) -> Value {
        json!({
            "intentId": self.dispatch.intent_id,
            "triggerId": self.dispatch.trigger_id,
            "outcome": outcome,
            "venueOrderId": null,
            "clientOrderId": null,
            "jobId": null,
            "symbolInput": self.symbol_input,
            "market": self.market.map(Resolved::to_json),
            "error": null,
        })
    }

    /// Nothing was sent; `reason` names the limit or state that stopped it.
    pub fn refused(&self, reason: Reason) -> Value {
        let mut data = self.base("refused");
        data["error"] = json!({
            "message": reason.message(),
            "outcome": "notSent",
            "reason": reason.as_str(),
        });
        if reason == Reason::RiskPolicyStale {
            data["error"]["revision"] = self.dispatch.risk_revision.into();
        }
        if !self.choices.is_empty() {
            data["error"]["choices"] = json!(self.choices);
        }
        data
    }

    /// One placement, built by the socket's own receipt builder (`order_frames`).
    pub fn placement(&self, intent: Value) -> Value {
        let mut data = self.base("unknown");
        for key in ["outcome", "venueOrderId", "clientOrderId", "error"] {
            data[key] = intent[key].clone();
        }
        data
    }

    /// Several reduce-only closes under one intent: applied only when every one placed.
    pub fn closes(&self, legs: Vec<Value>) -> Value {
        let placed = legs.iter().all(|leg| leg["outcome"] == "placed");
        let none_sent = legs
            .iter()
            .all(|leg| leg["outcome"] == "refused" && leg["error"]["outcome"] == "notSent");
        let mut data = self.base(if placed {
            "applied"
        } else if none_sent {
            "refused"
        } else {
            "unknown"
        });
        if !placed {
            data["error"] = legs
                .iter()
                .find(|leg| leg["outcome"] != "placed")
                .map(|leg| leg["error"].clone())
                .unwrap_or(Value::Null);
        }
        data["orders"] = legs
            .into_iter()
            .map(|leg| json!({"outcome": leg["outcome"], "venueOrderId": leg["venueOrderId"]}))
            .collect();
        data
    }

    /// A close with nothing to close (§13.4).
    pub fn nothing(&self) -> Value {
        let mut data = self.base("applied");
        data["orders"] = json!([]);
        data
    }

    /// A chase the resident created: the job runs on, reported `started` with its id.
    pub fn started(&self, job_id: &str) -> Value {
        let mut data = self.base("started");
        data["jobId"] = job_id.into();
        data
    }

    /// A chase the algo host refused before creating it.
    pub fn algo_refused(&self, message: &str) -> Value {
        let mut data = self.base("refused");
        data["error"] = json!({
            "message": message.chars().take(512).collect::<String>(),
            "outcome": "notSent",
        });
        data
    }

    /// The fields the order audit adds for an automated action (§13.2b).
    pub fn audit_fields(&self) -> serde_json::Map<String, Value> {
        let mut fields = serde_json::Map::new();
        fields.insert("source".into(), self.dispatch.source.as_str().into());
        fields.insert("triggerId".into(), self.dispatch.trigger_id.clone().into());
        fields.insert(
            "automationId".into(),
            self.dispatch.automation_id.clone().into(),
        );
        fields.insert("intentId".into(), self.dispatch.intent_id.clone().into());
        fields.insert("symbolInput".into(), self.symbol_input.into());
        fields.insert("market".into(), self.market.map(Resolved::to_json).into());
        fields.insert(
            "capExempt".into(),
            self.cap.exempt.map(CapExempt::as_str).into(),
        );
        fields.insert("capped".into(), self.cap.capped.into());
        fields
    }
}

/// The route acts only while both the envelope and its intent are live.
pub(crate) fn deadline_ms(dispatch: &Dispatch) -> u64 {
    crate::order_contract::key_time(&dispatch.intent_id)
        .map_or(0, |created| created + ENVELOPE_TTL_MS)
        .min(dispatch.expires_at_ms)
}

/// Whether a leg may start now: the held resident key if so. While it is held the account
/// cannot return to the browser's signer, as for a resident Auto SL write.
pub type MayStart = std::sync::Arc<dyn Fn() -> Option<Box<dyn std::any::Any>> + Send + Sync>;

/// The work the algo host runs on the resident's own port.
pub struct Run {
    pub work: Work,
    pub intent_id: String,
    /// No leg starts at or past it (`deadline_ms`).
    pub deadline_ms: u64,
    /// Whether a leg may start: deadline and resident key (`Account::automation_gates`).
    pub may_start: MayStart,
    /// Each command's send authority, on a venue that fences its writes.
    pub authority: Option<safe_cex_engine::CommandAuthority>,
    /// Set just before the first order or chase is handed off, never unset.
    pub started: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Fields every order audit line of this dispatch carries (`Receipt::audit_fields`).
    pub audit: serde_json::Map<String, Value>,
    /// The account's owner binding at the hand-off; a chase starts only while it still holds.
    pub owner: safe_cex_algo_twap::TwapOwner,
    /// The account's automation turn, held until this work ends however it ends.
    pub turn: std::sync::Arc<crate::automation_lanes::Turn>,
    pub reply: tokio::sync::oneshot::Sender<RunResult>,
}

pub enum RunResult {
    /// One socket-built placement receipt per order sent.
    Orders(Vec<Value>),
    Started(String),
    AlgoRefused(String),
    Refused(Reason),
}

/// How long the resident's engine may take to answer the planning read.
const PLAN_READ: std::time::Duration = std::time::Duration::from_secs(5);

/// One dispatch, end to end: `(HTTP status, body)`. An envelope that does not verify gets no
/// receipt; everything after it does, refusals included, so the DO can settle the intent.
/// An account runs one at a time in arrival order, and a repeat hears its first copy's answer.
pub async fn run(
    registry: std::sync::Arc<crate::accounts::Registry>,
    key: Option<[u8; 32]>,
    body: &[u8],
    now_ms: u64,
) -> (u16, Value) {
    let Some(key) = key else {
        return (503, json!({"reason": Reason::Unavailable.as_str()}));
    };
    let (dispatch, action) = match authenticate(body, &key) {
        Ok(verified) => verified,
        Err(reason @ Reason::InvalidEnvelope) => return (400, json!({"reason": reason.as_str()})),
        Err(reason) => return (403, json!({"reason": reason.as_str()})),
    };
    use crate::automation_lanes::Entry;
    // Neither a clash nor a lost first copy proves anything about what was sent.
    let unproven = || (500, json!({"reason": "unknown"}));
    let ticket = match registry.automation_lanes.enter(&dispatch, now_ms) {
        Entry::Mine(ticket) => ticket,
        Entry::Repeat(first) => return first.answer().await.unwrap_or_else(unproven),
        Entry::Conflict => return unproven(),
        Entry::Expired => return (403, json!({"reason": Reason::Expired.as_str()})),
    };
    let (answering, turn) = ticket.turn().await;
    answering.answered(run_in_turn(registry, body, dispatch, action, turn).await)
}

impl Action {
    /// Whether it can open or grow something, as far as the action itself says: a close and a
    /// reduce-only order cannot, and on a spot market neither can a sell.
    fn opens(&self, spot: bool) -> bool {
        match self {
            Self::Order {
                side, reduce_only, ..
            }
            | Self::Chase {
                side, reduce_only, ..
            } => !reduce_only && !(spot && *side == Side::Sell),
            Self::Close { .. } => false,
        }
    }
}

/// One planning read of the resident's store. An opening on a market without a current price is
/// refused `SizeUnavailable`, naming the market, so that its price can be read (TEAL-1575): with
/// no page open only the prices the account needs stream.
async fn plan_on(
    account: &crate::accounts::Account,
    action: &Action,
    limits: &Limits,
) -> Result<Result<Plan, Refusal>, Reason> {
    let (action, limits, venue) = (action.clone(), limits.clone(), account.venue.clone());
    let capabilities = *account.handle.capabilities();
    let prices = account.handle.price_state();
    let read = account.handle.read(move |store| {
        let loaded = store.loaded();
        let view = View {
            venue: &venue,
            markets: store.markets(),
            labels: store.instrument_classifications().unwrap_or_default(),
            tickers: store.tickers(),
            positions: store.positions(),
            balance: loaded.balance.then(|| store.balance()),
            markets_loaded: loaded.markets,
            positions_loaded: loaded.positions,
            positions_stale: loaded.positions_stale,
            currencies: store.currency_balances().unwrap_or_default(),
            currencies_current: store.currency_balances_current(),
            reduce_only_enforced: &|symbol| {
                let order = serde_json::from_value(json!({"symbol": symbol, "type": "market",
                    "side": "sell", "amount": 0, "reduceOnly": true}));
                order.is_ok_and(|order| capabilities.reduce_only_enforced(store, &order))
            },
        };
        let plan = plan(&action, &limits, &view)?;
        if let Some(market) = &plan.market
            && action.opens(
                (store.market(&market.symbol)).is_some_and(|market| market.is_spot == Some(true)),
            )
            && !prices.current(store.quoted_at(&market.symbol), safe_cex_native::now_ms())
        {
            return Err(Refusal {
                reason: Reason::SizeUnavailable,
                symbol_input: plan.symbol_input,
                market: plan.market,
                choices: Vec::new(),
            });
        }
        Ok(plan)
    });
    match tokio::time::timeout(PLAN_READ, read).await {
        Ok(planned) => planned.ok_or(Reason::NoSession),
        Err(_) => Err(Reason::Busy),
    }
}

/// How often a wait for the venue's own balance read looks at the store.
const BALANCE_POLL: std::time::Duration = std::time::Duration::from_millis(100);
/// How long a trigger's opening waits for its price.
const PRICE_READ: std::time::Duration = std::time::Duration::from_secs(2);

/// Why a re-read brought nothing new.
#[derive(Debug, PartialEq)]
struct RereadFailure {
    cause: String,
    /// This box lost its right to act for the account, which is what stopped the read.
    fenced: bool,
}

/// Brings what a plan found out of date up to date, within `PLAN_READ`.
async fn refresh(account: &crate::accounts::Account, stale: Reason) -> Result<(), RereadFailure> {
    let read = async {
        if stale == Reason::BalancesStale {
            balances_read(account).await
        } else {
            positions_read(account).await
        }
    };
    let cause = match tokio::time::timeout(PLAN_READ, read).await {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(cause)) => cause,
        Err(_) => format!("no answer within {} s", PLAN_READ.as_secs()),
    };
    // A fence shows as a refused, dropped or unanswered read: the lease itself says which it was.
    if account.running.io_allowed() {
        Err(RereadFailure {
            cause,
            fenced: false,
        })
    } else {
        Err(RereadFailure {
            cause: "the box no longer holds this account's lease".into(),
            fenced: true,
        })
    }
}

/// `refresh`, with a failure logged. The next plan judges the store as it is; only a fence ends
/// the dispatch here.
async fn reread(account: &crate::accounts::Account, stale: Reason) -> Result<(), Reason> {
    let Err(failure) = refresh(account, stale).await else {
        return Ok(());
    };
    crate::state::Log::warn(&format!(
        "{}: automation re-read for {} failed: {}",
        account.name,
        stale.as_str(),
        failure.cause,
    ));
    if failure.fenced {
        Err(Reason::Fenced)
    } else {
        Ok(())
    }
}

/// Asks the exchange for the positions once; the answer lands in the store.
async fn positions_read(account: &crate::accounts::Account) -> Result<(), String> {
    let stopped = || "the account stopped before the read was answered".to_owned();
    let (reply, answer) = tokio::sync::oneshot::channel();
    let algos = account.algos.as_ref().ok_or_else(stopped)?;
    algos
        .send(crate::algos::AlgoInput::ReadPositions { reply })
        .map_err(|_| stopped())?;
    answer.await.unwrap_or_else(|_| Err(stopped()))
}

/// Asks the exchange for the price an opening needs. One that cannot be read leaves the store as
/// it was, and the next plan refuses.
async fn price_read(account: &crate::accounts::Account, symbol: &str) -> Result<(), Reason> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    let symbol = symbol.to_owned();
    let asked = (account.algos.as_ref()).is_some_and(|algos| {
        algos
            .send(crate::algos::AlgoInput::ReadPrice { symbol, reply })
            .is_ok()
    });
    if asked {
        let _ = tokio::time::timeout(PRICE_READ, answer).await;
    }
    if account.running.io_allowed() {
        Ok(())
    } else {
        Err(Reason::Fenced)
    }
}

/// Waits for the balance read every spot venue makes by itself once its private stream is back.
async fn balances_read(account: &crate::accounts::Account) -> Result<(), String> {
    while !account
        .handle
        .read(|store| store.currency_balances_current())
        .await
        .ok_or("the account stopped before the balances were read")?
    {
        tokio::time::sleep(BALANCE_POLL).await;
    }
    Ok(())
}

/// Plans, and once more after a fresh read when out-of-date positions or balances, or a market
/// without a current price, stopped it.
async fn plan_current<P, R>(
    planning: impl Fn() -> P,
    reread: impl FnOnce(Refusal) -> R,
) -> Result<Result<Plan, Refusal>, Reason>
where
    P: Future<Output = Result<Result<Plan, Refusal>, Reason>>,
    R: Future<Output = Result<(), Reason>>,
{
    let refusal = match planning().await? {
        Err(refusal)
            if matches!(
                refusal.reason,
                Reason::PositionsStale | Reason::BalancesStale | Reason::SizeUnavailable
            ) =>
        {
            refusal
        }
        planned => return Ok(planned),
    };
    if let Err(reason) = reread(refusal.clone()).await {
        return Ok(Err(Refusal { reason, ..refusal }));
    }
    planning().await
}

/// The dispatch once its account's turn came, or the refusal of one that never got it.
async fn run_in_turn(
    registry: std::sync::Arc<crate::accounts::Registry>,
    body: &[u8],
    dispatch: Dispatch,
    action: Action,
    turn: Result<std::sync::Arc<crate::automation_lanes::Turn>, Reason>,
) -> (u16, Value) {
    let input = match &action {
        Action::Order { symbol, .. } | Action::Chase { symbol, .. } => Some(symbol.as_str()),
        Action::Close {
            target: CloseTarget::Symbol { symbol, .. },
            ..
        } => Some(symbol.as_str()),
        Action::Close { .. } => None,
    };
    let receipt = Receipt {
        dispatch: &dispatch,
        symbol_input: input,
        market: None,
        choices: &[],
        cap: CapRecord::default(),
    };
    let anonymous = crate::audit::Who {
        user: dispatch.owner.clone(),
        account: String::new(),
        venue: String::new(),
    };
    let refuse = |who: &crate::audit::Who, receipt: &Receipt<'_>, reason: Reason| {
        let data = receipt.refused(reason);
        log(who, receipt, &data);
        (200, data)
    };
    let turn = match turn {
        Ok(turn) => turn,
        Err(reason) => return refuse(&anonymous, &receipt, reason),
    };
    if registry.drain_state() != crate::accounts::Drain::Off {
        return refuse(&anonymous, &receipt, Reason::Draining);
    }
    let residents: Vec<_> = registry
        .event_link_accounts(&dispatch.owner)
        .into_iter()
        .filter(|account| account.delegated().is_some())
        .collect();
    if residents.is_empty() {
        return refuse(&anonymous, &receipt, Reason::NoSession);
    }
    let Some(account) = residents
        .into_iter()
        .find(|account| account.notify_scope().account_digest == dispatch.account_digest)
    else {
        return refuse(&anonymous, &receipt, Reason::AccountNotFound);
    };
    let who = crate::audit::Who {
        user: account.user.clone(),
        account: account.name.clone(),
        venue: account.venue.clone(),
    };
    if account.venue != dispatch.venue {
        return refuse(&who, &receipt, Reason::AccountNotFound);
    }
    if !crate::order_contract::enabled_for(&account.venue) {
        return refuse(&who, &receipt, Reason::Unavailable);
    }
    if !account.running.io_allowed() {
        return refuse(&who, &receipt, Reason::Fenced);
    }
    let planned = plan_current(
        || plan_on(&account, &action, &dispatch.limits),
        |stale: Refusal| {
            let account = &account;
            async move {
                match (stale.reason, stale.market) {
                    (Reason::SizeUnavailable, Some(market)) => {
                        price_read(account, &market.symbol).await
                    }
                    (Reason::SizeUnavailable, None) => Ok(()),
                    (reason, _) => reread(account, reason).await,
                }
            }
        },
    )
    .await;
    let planned = match planned {
        Ok(planned) => planned,
        Err(reason) => return refuse(&who, &receipt, reason),
    };
    let planned = match planned {
        Ok(planned) => planned,
        Err(refusal) => {
            let receipt = Receipt {
                market: refusal.market.as_ref(),
                choices: &refusal.choices,
                ..receipt
            };
            return refuse(&who, &receipt, refusal.reason);
        }
    };
    let receipt = Receipt {
        market: planned.market.as_ref(),
        cap: planned.cap,
        ..receipt
    };
    let reported = planned.opening.then(|| reported_risk_policy(&account));
    if let Some(reported) = reported
        && let Err(reason) = risk_gate(reported, dispatch.risk_revision)
    {
        return refuse(&who, &receipt, reason);
    }
    if planned.work == Work::Nothing {
        let data = receipt.nothing();
        log(&who, &receipt, &data);
        return (200, data);
    }
    let Some(algos) = account.algos.clone() else {
        return refuse(&who, &receipt, Reason::Unavailable);
    };
    // The interim refuses every governed opening above; this runs once TEAL-835 sizes them.
    if reported.flatten().is_some_and(|(_, enforced)| enforced)
        && let Err(reason) = admit_governed(
            &registry,
            &account,
            crate::farthest_brackets::folder(),
            body,
            &dispatch,
            &planned.work,
            &crate::accounts::now_ms,
        )
        .await
    {
        return refuse(&who, &receipt, reason);
    }
    let (reply, answer) = tokio::sync::oneshot::channel();
    let (may_start, authority) = account.automation_gates(deadline_ms(&dispatch));
    let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // The host ended before it started anything: proof that nothing was sent.
    let never_started = || {
        let user = registry.user_drains.get(&account.user);
        let draining = user.admit().is_err();
        if draining {
            Reason::Draining
        } else {
            Reason::NoSession
        }
    };
    let run = Run {
        work: planned.work.clone(),
        intent_id: dispatch.intent_id.clone(),
        deadline_ms: deadline_ms(&dispatch),
        may_start,
        authority,
        started: started.clone(),
        audit: receipt.audit_fields(),
        owner: account.twap_owner.snapshot(),
        turn: turn.clone(),
        reply,
    };
    // The planning read and any fold were awaited: a Cosigned return may have ended DELEGATED.
    if account.delegated().is_none() {
        return refuse(&who, &receipt, Reason::NoSession);
    }
    // A send the host never took started nothing.
    if algos
        .send(crate::algos::AlgoInput::Automation(Box::new(run)))
        .is_err()
    {
        return refuse(&who, &receipt, never_started());
    }
    let unknown = |message: &str| {
        let mut data = receipt.closes(Vec::new());
        data["outcome"] = "unknown".into();
        data["error"] = json!({"message": message, "outcome": "unknown"});
        data
    };
    let answered = match tokio::time::timeout_at(turn.ends(), answer).await {
        Ok(answered) => answered,
        Err(_) => {
            let data = unknown(
                "The exchange didn't answer in time. The order may still be open. Check your open orders.",
            );
            log(&who, &receipt, &data);
            return (200, data);
        }
    };
    let data = match answered {
        Ok(RunResult::Refused(reason)) => return refuse(&who, &receipt, reason),
        Ok(RunResult::Started(job)) => receipt.started(&job),
        Ok(RunResult::AlgoRefused(message)) => receipt.algo_refused(&message),
        Ok(RunResult::Orders(mut legs))
            if legs.len() == 1 && matches!(action, Action::Order { .. }) =>
        {
            receipt.placement(legs.remove(0))
        }
        Ok(RunResult::Orders(legs)) => receipt.closes(legs),
        Err(_) if !started.load(std::sync::atomic::Ordering::Acquire) => {
            return refuse(&who, &receipt, never_started());
        }
        // The host stopped mid-run: whatever was handed off may have reached the venue.
        Err(_) => unknown(
            "The account stopped before the order was confirmed. It may still be open. Check your open orders.",
        ),
    };
    log(&who, &receipt, &data);
    (200, data)
}

/// The dispatch's own journal line, beside each command's order audit (§13.2b, §13.5).
fn log(who: &crate::audit::Who, receipt: &Receipt<'_>, data: &Value) {
    let mut fields = receipt.audit_fields();
    fields.insert("op".into(), "automation.dispatch".into());
    fields.insert("outcome".into(), data["outcome"].clone());
    let result = if data["error"].is_null() {
        Value::from("ok")
    } else {
        data["error"].clone()
    };
    println!("{}", crate::audit::line(who, "automation", &fields, result));
}

#[cfg(test)]
#[path = "automation_tests.rs"]
mod tests;
