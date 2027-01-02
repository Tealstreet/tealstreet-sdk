//! BloFin keeps USDC in an account of its own (TEAL-1380): both are read and followed, and
//! neither's frame touches the other's part.
#[allow(dead_code)] // This suite scripts its own startup.
mod support;
use safe_cex_engine::Event;
use safe_cex_engine::model::Balance;
use support::*;

const FUTURES: &str = "accountType=futures";
const NORMAL: &str = r#"{"code":"0","data":{"accountLevel":"0"}}"#;
const UNIFIED: &str = r#"{"code":"0","data":{"accountLevel":"3"}}"#;
const FAILED: &str = r#"{"code":"103013","msg":"Internal error"}"#;
const WALLET_USDC: &str =
    r#"{"code":"0","data":[{"currency":"USDC","balance":"500","available":"480","frozen":"0"}]}"#;

fn balance(used: f64, free: f64, total: f64, upnl: f64) -> Balance {
    Balance {
        used,
        free,
        total,
        upnl,
    }
}

fn instruments() -> String {
    let usdc = INSTRUMENT
        .replace("BTC-USDT", "BTC-USDC")
        .replace(r#""quoteCurrency":"USDT""#, r#""quoteCurrency":"USDC""#);
    let row = |text: &str| {
        let start = text.find('[').unwrap() + 1;
        text[start..text.rfind(']').unwrap()].to_owned()
    };
    format!(
        r#"{{"code":"0","data":[{},{}]}}"#,
        row(INSTRUMENT),
        row(&usdc)
    )
}

/// 3 of margin and 20 of PnL in the USDC account.
fn usdc_position() -> String {
    POSITION
        .replace("BTC-USDT", "BTC-USDC")
        .replace(
            r#""maintenanceMargin":"0.72""#,
            r#""maintenanceMargin":"3""#,
        )
        .replace(r#""unrealizedPnl":"0.5""#, r#""unrealizedPnl":"20""#)
}

fn both_positions() -> String {
    format!(r#"{{"code":"0","data":[{POSITION},{}]}}"#, usdc_position())
}

/// Settings and positions answered; the level and both wallet reads are the test's.
fn started() -> Harness {
    let mut h = Harness::with_instruments(&instruments());
    h.scripts_usdc = true;
    h.open_private();
    h.modes();
    h.reply("account/positions", &both_positions());
    h
}

fn wallet(usdt: &str) -> String {
    format!(r#"{{"code":"0","data":[{{"currency":"USDT","balance":"{usdt}"}}]}}"#)
}

fn loaded() -> Harness {
    let mut h = started();
    h.reply(LEVEL, NORMAL);
    h.reply(FUTURES, &wallet("1000"));
    h.reply(USDC, WALLET_USDC);
    h
}

fn currency(h: &Harness, name: &str) -> Balance {
    let rows = h.e.store().currency_balances().expect("currency rows");
    rows.iter()
        .find(|row| row.currency == name)
        .unwrap_or_else(|| panic!("no {name} in {rows:?}"))
        .balance
        .clone()
}

fn total(h: &Harness) -> Balance {
    assert!(h.e.store().loaded().balance);
    h.e.store().balance().clone()
}

/// The next account poll, `after` ms on.
fn poll(h: &mut Harness, after: f64) {
    let at = h.now + after;
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|action| match action {
            safe_cex_engine::Action::SetTimer { timer, at_ms } if *at_ms == at => Some(*timer),
            _ => None,
        })
        .unwrap_or(h.tick);
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    h.pending.retain(|r| !r.url.contains("-pending"));
}

#[test]
fn an_account_holding_only_usdc_shows_it() {
    let mut h = Harness::with_instruments(&instruments());
    h.scripts_usdc = true;
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(FUTURES, r#"{"code":"0","data":[]}"#);
    h.reply(LEVEL, NORMAL);
    h.reply(USDC, WALLET_USDC);
    assert_eq!(total(&h), balance(0.0, 500.0, 500.0, 0.0));
    assert_eq!(currency(&h, "USDC").free, 500.0);
    assert_eq!(currency(&h, "USDT").free, 0.0);
}

#[test]
fn both_accounts_add_up_and_each_currency_keeps_its_own_part() {
    let h = loaded();
    assert_eq!(currency(&h, "USDT"), balance(0.72, 999.78, 1000.0, 0.5));
    assert_eq!(currency(&h, "USDC"), balance(3.0, 517.0, 500.0, 20.0));
    assert_eq!(total(&h), balance(3.72, 1516.78, 1500.0, 20.5));
}

#[test]
fn the_balance_waits_for_the_usdc_account_whichever_read_lands_last() {
    let mut h = started();
    h.reply(FUTURES, &wallet("1000"));
    assert!(
        !h.e.store().loaded().balance,
        "the account level is unknown"
    );
    h.reply(LEVEL, NORMAL);
    assert!(!h.e.store().loaded().balance, "USDC is unread, not zero");
    h.reply(USDC, WALLET_USDC);
    assert_eq!(total(&h), balance(3.72, 1516.78, 1500.0, 20.5));
}

#[test]
fn each_stream_replaces_only_its_own_part() {
    let mut h = loaded();
    h.ws(r#"{"arg":{"channel":"account"},"data":{"totalEquity":"900.5"}}"#);
    assert_eq!(currency(&h, "USDT"), balance(0.72, 899.78, 900.0, 0.5));
    assert_eq!(currency(&h, "USDC").total, 500.0);
    assert_eq!(total(&h).total, 1400.0);
    h.ws(r#"{"arg":{"channel":"usdc-account"},"data":{"totalEquity":"620"}}"#);
    assert_eq!(currency(&h, "USDC"), balance(3.0, 617.0, 600.0, 20.0));
    assert_eq!(currency(&h, "USDT").total, 900.0);
    assert_eq!(total(&h), balance(3.72, 1516.78, 1500.0, 20.5));
    // The USDC position alone is left: its margin and PnL stay in its own part.
    h.ws(&format!(
        r#"{{"arg":{{"channel":"positions"}},"data":[{}]}}"#,
        usdc_position()
    ));
    let (usdt, usdc) = (currency(&h, "USDT"), currency(&h, "USDC"));
    assert_eq!((usdt.used, usdt.upnl), (0.0, 0.0));
    assert_eq!((usdc.used, usdc.upnl), (3.0, 20.0));
    assert_eq!((total(&h).used, total(&h).upnl), (3.0, 20.0));
}

#[test]
fn a_usdc_read_older_than_its_push_does_not_replace_it() {
    let mut h = loaded();
    // In steps, or the stream reads as idle.
    for _ in 0..3 {
        h.ws("pong");
        poll(&mut h, 10_000.0);
    }
    h.reply(LEVEL, NORMAL);
    h.ws(r#"{"arg":{"channel":"usdc-account"},"data":{"totalEquity":"620"}}"#);
    h.reply(USDC, WALLET_USDC);
    assert_eq!(currency(&h, "USDC").total, 600.0);
}

#[test]
fn a_unified_account_is_counted_once_and_has_no_usdc_read() {
    for level_first in [true, false] {
        let mut h = started();
        if level_first {
            h.reply(LEVEL, UNIFIED);
        }
        h.reply(FUTURES, &wallet("1000"));
        if !level_first {
            assert!(!h.e.store().loaded().balance);
            h.reply(LEVEL, UNIFIED);
        }
        assert!(!h.pending.iter().any(|r| r.url.contains(USDC)));
        // One account carries the margin and PnL of every position.
        let expected = balance(3.72, 1016.78, 1000.0, 20.5);
        assert_eq!(total(&h), expected);
        assert!(h.e.store().currency_balances().is_none_or(<[_]>::is_empty));
        h.ws(r#"{"arg":{"channel":"usdc-account"},"data":{"totalEquity":"620"}}"#);
        assert_eq!(total(&h), expected);
        h.ws(r#"{"arg":{"channel":"account"},"data":{"totalEquity":"1120.5"}}"#);
        assert_eq!(total(&h), balance(3.72, 1116.78, 1100.0, 20.5));
    }
}

#[test]
fn an_account_that_turns_unified_drops_its_usdc_part() {
    let mut h = loaded();
    poll(&mut h, 30_000.0);
    h.reply(LEVEL, UNIFIED);
    assert_eq!(total(&h).total, 1000.0);
    assert!(h.e.store().currency_balances().unwrap().is_empty());
}

#[test]
fn an_unread_account_level_is_never_guessed() {
    for answer in [
        FAILED,
        r#"{"code":"0","data":{"accountLevel":"9"}}"#,
        r#"{"code":"0","data":{}}"#,
    ] {
        let mut h = started();
        h.reply(FUTURES, &wallet("1000"));
        for miss in 1..=3 {
            assert!(!h.e.store().loaded().balance, "{answer} before {miss}");
            assert!(h.e.store().loaded().positions, "{answer}");
            h.reply(LEVEL, answer);
            assert!(!h.pending.iter().any(|r| r.url.contains(USDC)), "{answer}");
            if miss < 3 {
                poll(&mut h, 10_000.0);
            }
        }
        futures_alone(&h, answer);
        // Once known, a failed check keeps the last balance.
        let mut h = loaded();
        let before = total(&h);
        poll(&mut h, 30_000.0);
        h.reply(LEVEL, answer);
        assert_eq!(total(&h), before, "{answer}");
        assert_eq!(currency(&h, "USDC").total, 500.0, "{answer}");
    }
}

/// The futures account by itself: USDC is neither added nor shown as 0.
fn futures_alone(h: &Harness, case: &str) {
    assert_eq!(total(h), balance(0.72, 999.78, 1000.0, 0.5), "{case}");
    assert_eq!(currency(h, "USDT"), total(h), "{case}");
    assert!(currency(h, "USDC").free.is_nan(), "{case}");
}

#[test]
fn a_refused_account_level_shows_the_futures_account_at_once() {
    for code in ["152404", "152406", "152401"] {
        for level_first in [true, false] {
            let mut h = started();
            let refusal = format!(r#"{{"code":"{code}","msg":"refused"}}"#);
            if level_first {
                h.reply(LEVEL, &refusal);
                h.reply(FUTURES, &wallet("1000"));
            } else {
                h.reply(FUTURES, &wallet("1000"));
                h.reply(LEVEL, &refusal);
            }
            futures_alone(&h, code);
            assert!(!h.pending.iter().any(|r| r.url.contains(USDC)), "{code}");
            // Its own stream still moves it; the other account's changes nothing.
            h.ws(r#"{"arg":{"channel":"usdc-account"},"data":{"totalEquity":"620"}}"#);
            futures_alone(&h, code);
            h.ws(r#"{"arg":{"channel":"account"},"data":{"totalEquity":"900.5"}}"#);
            assert_eq!(total(&h), balance(0.72, 899.78, 900.0, 0.5), "{code}");
        }
    }
}

#[test]
fn a_later_account_level_corrects_the_futures_account_shown_alone() {
    let refused = || {
        let mut h = started();
        h.reply(FUTURES, &wallet("1000"));
        h.reply(LEVEL, r#"{"code":"152404","msg":"refused"}"#);
        poll(&mut h, 10_000.0);
        h
    };
    let mut h = refused();
    h.reply(LEVEL, NORMAL);
    futures_alone(&h, "USDC is still unread");
    h.reply(USDC, WALLET_USDC);
    assert_eq!(total(&h), balance(3.72, 1516.78, 1500.0, 20.5));
    assert_eq!(currency(&h, "USDC"), balance(3.0, 517.0, 500.0, 20.0));

    let mut h = refused();
    h.reply(LEVEL, UNIFIED);
    assert_eq!(total(&h), balance(3.72, 1016.78, 1000.0, 20.5));
    assert!(h.e.store().currency_balances().unwrap().is_empty());
}

#[test]
fn a_usdc_push_before_the_first_futures_read_does_not_drop_its_margin() {
    let mut h = started();
    h.reply(LEVEL, NORMAL);
    h.reply(USDC, WALLET_USDC);
    h.ws(r#"{"arg":{"channel":"usdc-account"},"data":{"totalEquity":"520"}}"#);
    h.reply(FUTURES, &wallet("1000"));
    assert_eq!(currency(&h, "USDC"), balance(3.0, 517.0, 500.0, 20.0));
}

#[test]
fn the_usdc_account_holds_through_a_reconnect_and_is_read_again() {
    let mut h = loaded();
    let before = (total(&h), currency(&h, "USDC"));
    h.reconnect_private();
    assert_eq!((total(&h), currency(&h, "USDC")), before);
    h.ws(r#"{"event":"login","code":"0","msg":""}"#);
    assert_eq!((total(&h), currency(&h, "USDC")), before);
    // At once, not at the next 30 s poll: pushes were missed.
    h.reply(LEVEL, NORMAL);
    h.reply(USDC, &WALLET_USDC.replace("500", "700"));
    assert_eq!(currency(&h, "USDC").total, 700.0);
    h.ws(r#"{"arg":{"channel":"usdc-account"},"data":{"totalEquity":"620"}}"#);
    assert_eq!(currency(&h, "USDC").total, 600.0);
    assert_eq!(currency(&h, "USDT").total, 1000.0);
}

#[test]
fn a_failed_usdc_read_keeps_the_last_value_and_is_retried_at_the_next_poll() {
    let mut h = loaded();
    let before = (total(&h), currency(&h, "USDC"));
    poll(&mut h, 30_000.0);
    h.reply(LEVEL, NORMAL);
    h.reply(USDC, FAILED);
    assert_eq!((total(&h), currency(&h, "USDC")), before);
    poll(&mut h, 10_000.0);
    h.reply(LEVEL, NORMAL);
    h.reply(USDC, &WALLET_USDC.replace("500", "700"));
    assert_eq!(currency(&h, "USDC").total, 700.0);
}

#[test]
fn a_usdc_account_never_read_stops_holding_back_usdt_after_three_misses() {
    let mut h = started();
    h.reply(FUTURES, &wallet("1000"));
    for miss in 1..=3 {
        assert!(!h.e.store().loaded().balance, "before miss {miss}");
        h.reply(LEVEL, NORMAL);
        h.reply(USDC, FAILED);
        if miss < 3 {
            poll(&mut h, 10_000.0);
        }
    }
    assert_eq!(total(&h), balance(0.72, 999.78, 1000.0, 0.5));
    assert!(currency(&h, "USDC").total.is_nan(), "no reading, not 0");
    poll(&mut h, 10_000.0);
    h.reply(LEVEL, NORMAL);
    h.reply(USDC, WALLET_USDC);
    assert_eq!(total(&h).total, 1500.0);
}

#[test]
fn a_key_that_may_not_read_usdc_works_on_usdt_at_once() {
    for code in ["152404", "150010"] {
        let mut h = started();
        h.reply(FUTURES, &wallet("1000"));
        h.reply(LEVEL, NORMAL);
        h.reply(USDC, &format!(r#"{{"code":"{code}","msg":"refused"}}"#));
        assert_eq!(total(&h).total, 1000.0, "{code}");
        assert!(currency(&h, "USDC").free.is_nan(), "{code}");
    }
}

#[test]
fn a_usdc_account_read_once_is_polled_every_thirty_seconds() {
    let mut h = loaded();
    for (after, reads) in [(10_000.0, 0), (10_000.0, 0), (10_000.0, 1)] {
        poll(&mut h, after);
        let asked = h.pending.iter().filter(|r| r.url.contains(LEVEL)).count();
        assert_eq!(asked, reads, "at {}", h.now);
        h.pending
            .retain(|r| r.url.contains(LEVEL) || r.url.contains("account/positions"));
        if h.pending
            .iter()
            .any(|r| r.url.contains("account/positions"))
        {
            h.reply("account/positions", &both_positions());
            h.reply(FUTURES, &wallet("1000"));
        }
    }
}
