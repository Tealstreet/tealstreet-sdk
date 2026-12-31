//! TS: enforcedRiskAutoStopVenues.ts, enforcedRiskPlannedStopVenues.ts and
//! enforcedRiskAutoStopRefusal.ts: per-venue facts for auto stop loss and planned stops, and what a
//! venue's refusal of an auto stop teaches about its distance band (TEAL-643).

use safe_cex_num::{math_max, math_min, number_from_string};
use serde::{Deserialize, Serialize};

use crate::core::auto_stop::AUTO_STOP_MAX_ADVERSE_MOVE_BPS;
use crate::messages::{AutoStopUnavailableParams, AutoStopUnavailableReason, MessageInfo};
use crate::types::{EntryStopRefused, Literal, PerSide};

/// Every `exchangeMetadata` key in safe-cex `exchangeMetadata.ts`, pinned to the TS source.
pub(crate) const KNOWN_VENUES: [&str; 52] = [
    "asterdex",
    "backpack",
    "bybit",
    "bybitdemo",
    "hyrotrader",
    "paper",
    "bybitspot",
    "bybitinverse",
    "binance",
    "binanceinverse",
    "binanceoptions",
    "binancepm",
    "binancespot",
    "bitget",
    "bitgetinverse",
    "bitgetusdc",
    "bitunix",
    "weex",
    "mexc",
    "coinbase",
    "cryptocom",
    "derive",
    "grvt",
    "phemex",
    "bingx",
    "bingxspot",
    "bitrue",
    "blofin",
    "lighter",
    "lighter-robinhood",
    "okx",
    "okxdemo",
    "okxeu",
    "okxeudemo",
    "okxspot",
    "okxdemospot",
    "woo",
    "woofi",
    "coinbasespot",
    "kodiakfi",
    "mode",
    "what",
    "hyperliquid",
    "hyperliquidspot",
    "txflow",
    "apexomni",
    "kucoin",
    "kucoinspot",
    "kraken",
    "krakenspot",
    "paradex",
    "polymarket",
];

/// The venues whose `exchangeMetadata` sets `supportsInfinityStops`, pinned to the TS source.
const INFINITY_STOP_VENUES: [&str; 28] = [
    "asterdex",
    "bybit",
    "bybitdemo",
    "hyrotrader",
    "paper",
    "bybitinverse",
    "binance",
    "binanceinverse",
    "binancepm",
    "bitget",
    "bitgetinverse",
    "bitgetusdc",
    "bitunix",
    "mexc",
    "phemex",
    "bingx",
    "blofin",
    "okx",
    "okxdemo",
    "okxeu",
    "okxeudemo",
    "woo",
    "woofi",
    "kodiakfi",
    "mode",
    "what",
    "hyperliquid",
    "kucoin",
];

const ONE_WHOLE_STOP: &str =
    "it allows one whole-position stop per side and cannot move it in place";

/// TS: NO_GAPLESS_REPLACE. Closes one whole-position stop per side that must be cancelled before
/// its replacement, and no stop-market amend.
fn no_gapless_replace(exchange_name: &str) -> Option<&'static str> {
    match exchange_name {
        "binance" | "binanceinverse" | "binancepm" | "asterdex" => Some(ONE_WHOLE_STOP),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoStopKind {
    Whole,
    Sized,
}

/// TS: AutoStopVenueSupport, discriminated by the literal `supported`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AutoStopVenueSupport {
    Supported {
        supported: Literal<true>,
        stop: AutoStopKind,
    },
    Unsupported {
        supported: Literal<false>,
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<AutoStopUnavailableReason>,
    },
}

/// TS: autoStopVenueSupport. Which stop primitive auto stop loss keeps on each venue.
pub fn auto_stop_venue_support(exchange_name: &str) -> AutoStopVenueSupport {
    if !KNOWN_VENUES.contains(&exchange_name) {
        return AutoStopVenueSupport::Unsupported {
            supported: Literal,
            why: "it is not a known venue".to_owned(),
            reason: Some(AutoStopUnavailableReason::UnknownVenue),
        };
    }
    if let Some(refused) = no_gapless_replace(exchange_name) {
        return AutoStopVenueSupport::Unsupported {
            supported: Literal,
            why: refused.to_owned(),
            reason: Some(AutoStopUnavailableReason::NoGaplessReplace),
        };
    }
    let stop = if INFINITY_STOP_VENUES.contains(&exchange_name) {
        AutoStopKind::Whole
    } else {
        AutoStopKind::Sized
    };
    AutoStopVenueSupport::Supported {
        supported: Literal,
        stop,
    }
}

/// TS: autoStopPlacesBeforeCancel. Venues whose stop amend is a cancel then a new order (bitrue).
pub fn auto_stop_places_before_cancel(exchange_name: &str) -> bool {
    exchange_name == "bitrue"
}

/// TS: cannotAmendStops. The engine refuses every stop amend, size or price (TEAL-1074): the side's
/// own sized stops count as one, grown by one more stop and moved or shrunk by a replacement.
pub fn cannot_amend_stops(exchange_name: &str) -> bool {
    exchange_name == "coinbase"
}

/// TS: isCoinbaseDrbPerp. Coinbase enforces reduce-only on these, not on its US futures.
pub fn is_coinbase_drb_perp(exchange_name: &str, symbol: &str) -> bool {
    exchange_name == "coinbase"
        && (symbol.ends_with("-PERP-INTX") || symbol.ends_with("_USDC-PERPETUAL"))
}

/// Whether the venue keeps a reduce-only stop from opening a position, so a second one is harmless.
pub fn enforces_reduce_only(exchange_name: &str, symbol: &str) -> bool {
    !cannot_amend_stops(exchange_name) || is_coinbase_drb_perp(exchange_name, symbol)
}

/// TS: autoStopUnavailableMessage.
pub fn auto_stop_unavailable_message(
    venue_label: &str,
    support: &AutoStopVenueSupport,
) -> Option<String> {
    match support {
        AutoStopVenueSupport::Supported { .. } => None,
        AutoStopVenueSupport::Unsupported { why, .. } => Some(format!(
            "Auto stop loss isn't available on {venue_label} yet: {why}."
        )),
    }
}

/// TS: autoStopUnavailableMessageInfo. Custom support records without a reason keep the English.
pub fn auto_stop_unavailable_message_info(
    venue_label: &str,
    support: &AutoStopVenueSupport,
) -> Option<MessageInfo> {
    match support {
        AutoStopVenueSupport::Unsupported {
            reason: Some(reason),
            ..
        } => Some(MessageInfo::AutoStopUnavailable(
            AutoStopUnavailableParams {
                venue_label: venue_label.to_owned(),
                reason: *reason,
            },
        )),
        _ => None,
    }
}

/// TS: attachesStopOnResting. Venue and resting kind where the gate's named stop rides the entry,
/// measured live (TEAL-478); a trigger entry only on Bybit linear (TEAL-1286).
pub fn attaches_stop_on_resting(exchange_name: &str, conditional: bool) -> bool {
    let limit = matches!(
        exchange_name,
        "hyperliquid"
            | "bitunix"
            | "blofin"
            | "kucoin"
            | "mexc"
            | "lighter"
            | "bybit"
            | "bybitinverse"
    );
    if conditional {
        exchange_name == "bybit"
    } else {
        limit
    }
}

/// TS: AttachedStopHeld.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttachedStopHeld {
    /// The venue or its engine refuses to move a stop attached to a resting entry.
    AttachedStop,
    /// It would take the change, but the engine's rows give auto stop loss nothing to move.
    AttachedStopUnread,
}

/// TS: attachedStopHeldBy. Why auto stop loss cannot move a resting entry's attached stop on this
/// venue (TEAL-1004); `None` where it can. The reason for each venue is beside its TS entry.
pub fn attached_stop_held_by(exchange_name: &str) -> Option<AttachedStopHeld> {
    match exchange_name {
        "hyperliquid" | "bitrue" | "coinbase" | "lighter" => Some(AttachedStopHeld::AttachedStop),
        "mexc" | "bitunix" | "blofin" | "kucoin" => Some(AttachedStopHeld::AttachedStopUnread),
        _ => None,
    }
}

/// TS: leavesEntryStops. No pass moves a resting entry's stop here: the venue refuses it, or on KuCoin
/// the engine's amend cancels the entry and places it again untagged (TEAL-1076).
pub fn leaves_entry_stops(exchange_name: &str) -> bool {
    exchange_name == "kucoin"
        || attached_stop_held_by(exchange_name) == Some(AttachedStopHeld::AttachedStop)
}

/// TS: partialStopMinimum. Per position side, what a stop loss closing only part of the position must be worth at its
/// trigger price for the venue to carry it out; `None` where no such minimum is known (TEAL-1424).
pub fn partial_stop_minimum(exchange_name: &str) -> Option<PerSide> {
    let minimum = &safe_cex_engine::order_minimum::HYPERLIQUID_PARTIAL_STOP;
    (exchange_name == "hyperliquid").then(|| PerSide {
        long: Some(minimum.at_trigger(true)),
        short: Some(minimum.at_trigger(false)),
    })
}

/// TS: entryStopRefusedOn. Which entries the venue's engine refuses, before sending, when they carry a stop loss
/// (TEAL-1038); each venue's order builder is cited beside its TS entry. An unlisted venue refuses none.
pub fn entry_stop_refused_on(exchange_name: &str, symbol: &str) -> EntryStopRefused {
    let every = match exchange_name {
        "cryptocom" | "derive" | "txflow" | "polymarket" => true,
        "coinbase" => !is_coinbase_drb_perp(exchange_name, symbol),
        _ => false,
    };
    EntryStopRefused {
        resting: every,
        market: every || exchange_name == "kraken",
    }
}

/// TS: marketEntryStopLimit. The largest native size a market entry can carry its stop loss at: 0 where the venue takes
/// none, else no bound. ApeX splits an entry above its largest order, and refuses to split one that carries a stop.
pub fn market_entry_stop_limit(exchange_name: &str, symbol: &str, maximum_amount: f64) -> f64 {
    if entry_stop_refused_on(exchange_name, symbol).market {
        0.0
    } else if exchange_name == "apexomni" && maximum_amount > 0.0 {
        maximum_amount
    } else {
        f64::INFINITY
    }
}

/// TS: placesRealStopWhileFlat. No venue has met the bar yet (2026-12-12 probes).
pub fn places_real_stop_while_flat(exchange_name: &str) -> bool {
    let _ = exchange_name;
    false
}

/// `autoStopMoveAfterRefusal`'s input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopRefusalInput {
    pub is_long: bool,
    pub reference: f64,
    pub message: String,
    /// The stop price the venue refused, when known: required for a refusal that names no bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected_price: Option<f64>,
    /// The band the refused stop was priced in, when one was already learned (bps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_adverse_move_bps: Option<f64>,
}

/// A stated bound is the venue's base or reference: stay this share of the allowed move inside it.
const STATED_BOUND_SHARE: f64 = 0.9;
/// The nearest band a refusal that names no bound can teach: never nearer than a 25% adverse move.
const MIN_GUESSED_BPS: f64 = 2_500.0;

/// TS: autoStopMoveAfterRefusal. The farthest adverse move a venue's distance refusal teaches, in bps.
// JS `!(x > 0)` refuses NaN too
#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub fn auto_stop_move_after_refusal(input: &AutoStopRefusalInput) -> Option<f64> {
    let AutoStopRefusalInput {
        is_long,
        reference,
        rejected_price,
        ..
    } = *input;
    if !(reference > 0.0) {
        return None;
    }
    let current = match input.max_adverse_move_bps {
        Some(bps) if bps > 0.0 => math_min(bps, AUTO_STOP_MAX_ADVERSE_MOVE_BPS),
        _ => AUTO_STOP_MAX_ADVERSE_MOVE_BPS,
    };
    // a refused price nearer the market than the reference was not refused for being too far
    let refused = rejected_price.filter(|price| *price > 0.0).map(|price| {
        ((if is_long {
            reference - price
        } else {
            price - reference
        }) / reference)
            * 10_000.0
    });
    if let Some(refused) = refused
        && !(refused > 0.0)
    {
        return None;
    }
    let learned = learned_move(is_long, &input.message, refused)?;
    if !(learned > 0.0) || learned >= current {
        return None;
    }
    if let Some(refused) = refused
        && learned >= refused
    {
        return None;
    }
    Some(learned)
}

/// TS: autoStopRefusedForDistance. The refusal is about the stop's distance from the market.
pub fn auto_stop_refused_for_distance(message: &str) -> bool {
    let text: Vec<char> = message.chars().collect();
    bybit_bound(&text).is_some()
        || percent_away(&text).is_some()
        || (distance_refusal(&text) && !not_distance(&text))
}

fn learned_move(is_long: bool, message: &str, refused: Option<f64>) -> Option<f64> {
    let text: Vec<char> = message.chars().collect();
    if let Some((direction, share)) = bybit_bound(&text) {
        // a long's stop refused for sitting under the bound, a short's for sitting over it; anything else is not ours
        if direction != if is_long { '<' } else { '>' } {
            return None;
        }
        let share = number_from_string(&share) / 100.0;
        return within_stated_bound(
            (if is_long { 1.0 - share } else { share - 1.0 }) * 10_000.0,
            refused,
        );
    }
    if let Some(away) = percent_away(&text) {
        return within_stated_bound(number_from_string(&away) * 100.0, refused);
    }
    let refused = refused?;
    if !distance_refusal(&text) || not_distance(&text) {
        return None;
    }
    Some(math_max(refused / 2.0, MIN_GUESSED_BPS))
}

/// TS: withinStatedBound. Headroom inside a stated bound.
fn within_stated_bound(bound: f64, refused: Option<f64>) -> Option<f64> {
    (bound > 0.0 && refused.is_none_or(|refused| refused >= bound))
        .then_some(bound * STATED_BOUND_SHARE)
}

// Hand matchers for the TS regexes (no regex dependency). JS semantics without the `u` flag:
// `\w`, `\d` and `\b` are ASCII, `/i` folds ASCII only, `\s` is JS whitespace, `.` stops at line
// terminators. Every pattern here is deterministic past its alternations, so no backtracking is needed.

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// `\b` at `at`.
fn boundary(text: &[char], at: usize) -> bool {
    let before = at > 0 && is_word(text[at - 1]);
    let after = at < text.len() && is_word(text[at]);
    before != after
}

/// A case-insensitive ASCII literal at `at`; its end.
fn literal(text: &[char], at: usize, expected: &str) -> Option<usize> {
    let mut end = at;
    for want in expected.chars() {
        let got = *text.get(end)?;
        if !got.eq_ignore_ascii_case(&want) {
            return None;
        }
        end += 1;
    }
    Some(end)
}

/// A literal word with `\b` on both sides (`\bword\b`); its end.
fn word(text: &[char], at: usize, expected: &str) -> Option<usize> {
    if !boundary(text, at) {
        return None;
    }
    literal(text, at, expected).filter(|end| boundary(text, *end))
}

/// `\d+`; its end.
fn digits(text: &[char], at: usize) -> Option<usize> {
    let end = at
        + text[at.min(text.len())..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
    (end > at).then_some(end)
}

/// `\d+(?:\.\d+)?`, greedy; its end.
fn decimal(text: &[char], at: usize) -> Option<usize> {
    let whole = digits(text, at)?;
    if text.get(whole) == Some(&'.')
        && let Some(fraction) = digits(text, whole + 1)
    {
        return Some(fraction);
    }
    Some(whole)
}

/// `\s*`; its end.
fn spaces(text: &[char], at: usize) -> usize {
    at + text[at.min(text.len())..]
        .iter()
        .take_while(|c| is_js_space(**c))
        .count()
}

/// `StopLoss(\d+):\d+\s*([<>])\s*(\d+(?:\.\d+)?)_pcnt of base:\d+` from `at`: the two captures.
fn bybit_bound_tail(text: &[char], at: usize) -> Option<(char, String)> {
    let at = literal(text, at, "StopLoss(")?;
    let at = literal(text, digits(text, at)?, "):")?;
    let at = spaces(text, digits(text, at)?);
    let direction = *text.get(at).filter(|c| matches!(c, '<' | '>'))?;
    let share_start = spaces(text, at + 1);
    let share_end = decimal(text, share_start)?;
    let at = literal(text, share_end, "_pcnt of base:")?;
    digits(text, at)?;
    Some((direction, text[share_start..share_end].iter().collect()))
}

/// TS: BYBIT_BOUND's first match: the bound's direction and its percent of base.
fn bybit_bound(text: &[char]) -> Option<(char, String)> {
    (0..text.len())
        .filter(|at| boundary(text, *at))
        .find_map(|at| {
            literal(text, at, "Partial")
                .and_then(|after| bybit_bound_tail(text, after))
                .or_else(|| bybit_bound_tail(text, at))
        })
}

/// TS: PERCENT_AWAY's first match: the percent.
fn percent_away(text: &[char]) -> Option<String> {
    (0..text.len())
        .filter(|at| boundary(text, *at))
        .find_map(|at| {
            let start = literal(text, at, "more than ")?;
            let end = decimal(text, start)?;
            let after = literal(text, end, "% away from the ")?;
            let named = ["reference", "oracle", "mark"]
                .iter()
                .find_map(|name| literal(text, after, name))?;
            word_end(text, literal(text, named, " price")?)?;
            Some(text[start..end].iter().collect())
        })
}

/// `\b` after a match ending at `end`.
fn word_end(text: &[char], end: usize) -> Option<usize> {
    boundary(text, end).then_some(end)
}

/// `(?:the )?(?:\w+ )?range\b` from `at`.
fn ranged(text: &[char], at: usize) -> bool {
    let starts = [literal(text, at, "the "), Some(at)];
    starts.into_iter().flatten().any(|start| {
        let run = start + text[start..].iter().take_while(|c| is_word(**c)).count();
        let worded = (run > start && text.get(run) == Some(&' ')).then_some(run + 1);
        [worded, Some(start)]
            .into_iter()
            .flatten()
            .any(|at| literal(text, at, "range").is_some_and(|end| boundary(text, end)))
    })
}

/// One of DISTANCE_REFUSAL's distance phrases at `at`.
fn distance_phrase(text: &[char], at: usize) -> bool {
    if !boundary(text, at) {
        return false;
    }
    word(text, at, "away from").is_some()
        || word(text, at, "too far").is_some()
        || literal(text, at, "deviat").is_some()
        || literal(text, at, "out of ").is_some_and(|after| ranged(text, after))
        || literal(text, at, "outside ").is_some_and(|after| ranged(text, after))
        || literal(text, at, "price ").is_some_and(|after| {
            ["band", "limit"]
                .iter()
                .any(|name| word_end_of(text, after, name))
        })
}

fn word_end_of(text: &[char], at: usize, expected: &str) -> bool {
    literal(text, at, expected).is_some_and(|end| boundary(text, end))
}

/// TS: DISTANCE_REFUSAL.test: `\b(?:price|trigger)\b`, then on the same line a distance phrase.
fn distance_refusal(text: &[char]) -> bool {
    (0..text.len()).any(|at| {
        ["price", "trigger"]
            .iter()
            .filter_map(|name| word(text, at, name))
            .any(|end| {
                let line_end = end
                    + text[end..]
                        .iter()
                        .take_while(|c| !is_line_terminator(**c))
                        .count();
                (end..=line_end).any(|phrase| distance_phrase(text, phrase))
            })
    })
}

/// TS: NOT_DISTANCE.test.
fn not_distance(text: &[char]) -> bool {
    const WORDS: [&str; 8] = [
        "liquidation",
        "precision",
        "count",
        "quantity",
        "qty",
        "size",
        "tick",
        "decimal",
    ];
    (0..text.len()).any(|at| WORDS.iter().any(|name| word(text, at, name).is_some()))
}
