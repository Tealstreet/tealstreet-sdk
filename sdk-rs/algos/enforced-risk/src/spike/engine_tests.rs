//! The engine driven as a host drives it: scripted last prices, claims, outcomes and time.

use serde_json::{Value, json};

use super::engine::*;
use super::plan::fixtures::{btc_view, market, position};
use super::plan::{AccountView, PlannedExecution, SpikeAction};
use crate::types::{OrderSide, PositionSide};

const ARMED_AT: f64 = 1_765_000_000_000.0;

fn sams_rule() -> Value {
    json!({
        "id": "r1",
        "account": "Main",
        "accountKey": "key-main",
        "symbol": "BTCUSDT",
        "armed": true,
        "armedAt": ARMED_AT,
        "trigger": { "windowMs": 60_000, "threshold": { "kind": "absolute", "value": 300 }, "direction": "either" },
        "repeat": { "mode": "once" },
        "actions": [
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } },
            { "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "market" } },
            { "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "market" } }
        ],
        "updatedAt": ARMED_AT
    })
}

fn rule_with(actions: Value, repeat: Value) -> Value {
    let mut rule = sams_rule();
    rule["actions"] = actions;
    rule["repeat"] = repeat;
    rule
}

/// Sam's rule watching up-moves only, so a return to the start un-crosses it.
fn up_rule() -> Value {
    let mut rule = sams_rule();
    rule["trigger"]["direction"] = json!("up");
    rule
}

/// A host holding the account, with current settings and the rule configured.
struct Host {
    engine: SpikeEngine,
    view: AccountView,
    now: f64,
}

impl Host {
    fn new(rules: &[Value], long: f64) -> Self {
        let mut engine = SpikeEngine::new("web-1", "Main", Some("key-main"));
        let view = btc_view(long);
        engine.set_settings_current(true, 0, &view, 0.0);
        engine.set_standing(Standing::Holder, false, 0.0);
        let steps = engine.configure(rules, &Firings::new(), &view, 0.0);
        assert!(steps.is_empty(), "{steps:?}");
        Self {
            engine,
            view,
            now: 0.0,
        }
    }

    fn price(&mut self, at: f64, last: f64) -> Vec<Step> {
        self.now = at;
        self.engine.observe("BTCUSDT", Some(last), &self.view, at)
    }

    /// Rows every 500 ms from `from` to `to`, last moving linearly between the two prices.
    fn ramp(&mut self, from: (f64, f64), to: (f64, f64)) -> Vec<Step> {
        let mut steps = Vec::new();
        let n = ((to.0 - from.0) / 500.0) as usize;
        for i in 0..=n {
            let at = from.0 + i as f64 * 500.0;
            let price = from.1 + (to.1 - from.1) * i as f64 / n.max(1) as f64;
            steps.extend(self.price(at, (price * 10.0).round() / 10.0));
        }
        steps
    }

    fn land(&mut self, firing: &str) -> Vec<Step> {
        self.engine
            .record_result(firing, RecordResult::Landed, &self.view, self.now)
    }

    fn resolve(&mut self, id: u64, result: ActionResult) -> Vec<Step> {
        self.engine.resolve(id, result, &self.view, self.now)
    }

    fn placed(&mut self, id: u64, sent: f64) -> Vec<Step> {
        self.resolve(
            id,
            ActionResult::Placed {
                order_ids: vec![format!("o{id}")],
                sent,
                filled: Some(sent),
            },
        )
    }
}

fn records(steps: &[Step]) -> Vec<Firing> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Record(firing) => Some(firing.clone()),
            _ => None,
        })
        .collect()
}

fn sends(steps: &[Step]) -> Vec<(u64, SpikeAction)> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Send { id, action, .. } => Some((*id, action.clone())),
            _ => None,
        })
        .collect()
}

fn cancels(steps: &[Step]) -> Vec<(u64, Vec<String>)> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Cancel { id, target, .. } => Some((
                *id,
                match target {
                    CancelTarget::Placement { order_ids, .. } => order_ids.clone(),
                    CancelTarget::Chase { .. } => Vec::new(),
                },
            )),
            _ => None,
        })
        .collect()
}

fn kinds(steps: &[Step]) -> Vec<SpikeEventKind> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Event(event) => Some(event.kind),
            _ => None,
        })
        .collect()
}

fn not_fired(steps: &[Step]) -> Vec<NotFiredReason> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Event(event) => event.not_fired,
            _ => None,
        })
        .collect()
}

fn one_send(steps: &[Step]) -> (u64, SpikeAction) {
    let sends = sends(steps);
    assert_eq!(sends.len(), 1, "{steps:?}");
    sends.into_iter().next().unwrap()
}

fn sell(size: f64) -> (OrderSide, f64) {
    (OrderSide::Sell, size)
}

fn side_size(action: &SpikeAction) -> (OrderSide, f64) {
    match action {
        SpikeAction::Close { side, size, .. }
        | SpikeAction::ReduceOnly { side, size, .. }
        | SpikeAction::Open { side, size, .. } => (*side, *size),
    }
}

#[test]
fn a_disarmed_rule_sharing_a_window_never_records() {
    let mut disarmed = sams_rule();
    disarmed["id"] = json!("r2");
    disarmed["armed"] = json!(false);
    let mut host = Host::new(&[sams_rule(), disarmed], 1.0);
    host.price(0.0, 42_000.0);
    let claims = records(&host.price(1_000.0, 42_400.0));
    let ids: Vec<_> = claims.iter().map(|claim| claim.rule_id.as_str()).collect();
    assert_eq!(ids, vec!["r1"]);
}

#[test]
fn sams_rule_fires_once_on_a_scripted_btc_spike() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    // a quiet minute around 42,000, then +320 in 20 s
    let quiet = host.ramp((0.0, 42_000.0), (60_000.0, 42_050.0));
    assert!(records(&quiet).is_empty());
    let mut steps = host.ramp((60_500.0, 42_050.0), (80_000.0, 42_370.0));
    let claims = records(&steps);
    assert_eq!(claims.len(), 1, "fires once, on the crossing sample");
    let claim = &claims[0];
    assert_eq!(claim.rule_id, "r1");
    assert_eq!(claim.armed_at, ARMED_AT);
    assert_eq!(claim.crossing.direction, super::rules::Direction::Up);
    assert!(claim.crossing.moved >= 300.0);
    assert!(
        sends(&steps).is_empty(),
        "nothing is sent before the claim lands"
    );

    // the claim lands: the firing is reported and the first action sent
    steps = host.land(&claim.id);
    assert_eq!(kinds(&steps)[0], SpikeEventKind::Fired);
    let (close, action) = one_send(&steps);
    assert!(matches!(
        action,
        SpikeAction::Close {
            position_side: PositionSide::Long,
            ..
        }
    ));
    assert_eq!(side_size(&action), sell(0.5));

    // close accepted; the reduce-only is sized from the base size, so it goes at once
    let (reduce, action) = one_send(&host.placed(close, 0.5));
    assert!(matches!(action, SpikeAction::ReduceOnly { .. }));
    assert_eq!(side_size(&action), sell(0.5));
    let (open, action) = one_send(&host.placed(reduce, 0.5));
    assert!(matches!(action, SpikeAction::Open { .. }));
    assert_eq!(side_size(&action), (OrderSide::Buy, 0.5));
    let steps = host.placed(open, 0.5);
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Placed, SpikeEventKind::Done]
    );
    assert!(!host.engine.busy());

    // the move keeps going and a second spike comes later: a once rule is spent
    let later = host.ramp((80_500.0, 42_370.0), (200_000.0, 41_500.0));
    let again = host.ramp((200_500.0, 41_500.0), (210_000.0, 42_100.0));
    assert!(records(&later).is_empty() && records(&again).is_empty());
    assert!(host.engine.watched_symbols().is_empty());
}

#[test]
fn only_the_holder_fires_and_only_on_the_edge() {
    for (standing, reason) in [
        (Standing::Standby, NotFiredReason::Standby),
        (Standing::Pending, NotFiredReason::Pending),
        (Standing::Fallback, NotFiredReason::Fallback),
        (Standing::Off, NotFiredReason::NoElection),
    ] {
        let mut host = Host::new(&[up_rule()], 1.0);
        host.engine.set_standing(standing, false, 0.0);
        host.price(0.0, 42_000.0);
        let steps = host.price(1_000.0, 42_400.0);
        assert!(records(&steps).is_empty());
        assert_eq!(not_fired(&steps), vec![reason]);
        // granted the lease while the move still stands: no firing for that crossing
        host.engine.set_standing(Standing::Holder, false, 2_000.0);
        assert!(records(&host.price(2_000.0, 42_450.0)).is_empty());
        // it must fall back under the threshold, then cross again
        host.price(3_000.0, 42_000.0);
        assert_eq!(
            records(&host.price(4_000.0, 42_310.0)).len(),
            1,
            "{standing:?}"
        );
    }
}

/// A new holder at 10 s, whose rule crosses at 11 s: inside the settle, which ends at 12 s.
fn crossed_while_settling() -> Host {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.engine.set_standing(Standing::Holder, true, 10_000.0);
    host.price(10_000.0, 42_000.0);
    let steps = host.price(11_000.0, 42_400.0);
    assert!(steps.is_empty(), "kept, not reported yet: {steps:?}");
    assert_eq!(host.engine.next_wake(), Some(12_000.0));
    host
}

#[test]
fn a_crossing_while_a_takeover_settles_fires_when_it_ends() {
    let mut host = crossed_while_settling();
    // a current settings read, which every host call brings, does not end the wait early
    let steps = host
        .engine
        .set_settings_current(true, 0, &host.view, 11_500.0);
    assert!(steps.is_empty(), "{steps:?}");
    // the move grew meanwhile: the claim carries it as it stands
    assert!(host.price(11_800.0, 42_450.0).is_empty());
    let steps = host.engine.tick(&host.view, 12_000.0);
    let claims = records(&steps);
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].crossing.price, 42_450.0);
    assert!(sends(&steps).is_empty(), "nothing goes before the claim");
    // the same move fires nothing more
    host.land(&claims[0].id);
    assert!(records(&host.price(12_500.0, 42_500.0)).is_empty());
}

#[test]
fn a_crossing_that_fell_back_while_settling_is_told_to_the_trader() {
    let mut host = crossed_while_settling();
    assert!(host.price(11_500.0, 42_000.0).is_empty());
    let steps = host.engine.tick(&host.view, 12_000.0);
    assert!(records(&steps).is_empty());
    assert_eq!(not_fired(&steps), vec![NotFiredReason::Settling]);
    assert!(events(&steps)[0].feed);
    assert!(host.engine.tick(&host.view, 12_100.0).is_empty(), "once");
    // the next crossing is a fresh one
    assert_eq!(records(&host.price(13_000.0, 42_400.0)).len(), 1);
}

#[test]
fn a_second_crossing_while_settling_fires_once() {
    let mut host = crossed_while_settling();
    host.price(11_400.0, 42_000.0);
    let steps = host.price(11_800.0, 42_400.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::Settling]);
    assert!(!events(&steps)[0].feed, "the later one stands for it");
    // released by the price that arrives first after the settle
    assert_eq!(records(&host.price(12_100.0, 42_410.0)).len(), 1);
    assert!(records(&host.engine.tick(&host.view, 12_200.0)).is_empty());
}

#[test]
fn a_crossing_kept_while_settling_ends_with_the_lease() {
    let mut host = crossed_while_settling();
    let steps = host.engine.set_standing(Standing::Standby, false, 11_500.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::Standby]);
    host.engine.set_standing(Standing::Holder, false, 11_600.0);
    assert!(records(&host.engine.tick(&host.view, 12_000.0)).is_empty());

    // taken over again before the first settle ended: it waits out the later one
    let mut host = crossed_while_settling();
    host.engine.set_standing(Standing::Holder, true, 11_500.0);
    assert_eq!(host.engine.next_wake(), Some(13_500.0));
    assert!(host.engine.tick(&host.view, 12_000.0).is_empty());
    assert_eq!(records(&host.engine.tick(&host.view, 13_500.0)).len(), 1);
}

#[test]
fn a_crossing_kept_while_settling_ends_with_a_disarm_an_edit_or_a_removal() {
    let mut disarmed = up_rule();
    disarmed["armed"] = json!(false);
    let mut edited = up_rule();
    edited["trigger"]["threshold"]["value"] = json!(350.0);
    for rules in [vec![disarmed], vec![edited], vec![]] {
        let mut host = crossed_while_settling();
        let steps = host
            .engine
            .configure(&rules, &Firings::new(), &host.view, 11_500.0);
        assert_eq!(not_fired(&steps), vec![NotFiredReason::RuleChanged]);
        assert!(records(&steps).is_empty());
        assert!(host.engine.tick(&host.view, 12_000.0).is_empty());
        assert!(records(&host.price(12_500.0, 42_410.0)).is_empty());
    }
}

#[test]
fn a_crossing_kept_while_settling_ends_with_lost_prices_and_is_told() {
    let mut host = crossed_while_settling();
    let steps = host.engine.reset_symbol("BTCUSDT", 11_500.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::PricesLost]);
    assert!(events(&steps)[0].feed);
    assert!(host.engine.tick(&host.view, 12_000.0).is_empty());
    assert!(records(&host.price(12_500.0, 42_410.0)).is_empty());
}

#[test]
fn a_crossing_while_settling_is_refused_while_a_firing_is_still_out() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0))[0].clone();
    host.engine.set_standing(Standing::Holder, true, 1_100.0);
    host.price(1_200.0, 42_000.0);
    let steps = host.price(1_300.0, 42_400.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::Busy]);
    assert!(events(&steps)[0].feed, "the trader is told");
    host.engine
        .record_result(&claim.id, RecordResult::Failed, &host.view, 1_400.0);
    assert!(records(&host.engine.tick(&host.view, 3_100.0)).is_empty());
}

#[test]
fn a_repeat_rule_never_fires_later_from_a_crossing_seen_while_busy() {
    let mut rule = up_rule();
    rule["repeat"] = json!({ "mode": "repeat", "cooldownMs": 60_000 });
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0))[0].clone();
    host.engine.set_standing(Standing::Holder, true, 1_100.0);
    host.price(1_200.0, 42_000.0);
    let steps = host.price(1_300.0, 42_400.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::Busy]);
    // the failed claim left no cooldown, so only the dropped crossing keeps the rule quiet
    host.engine
        .record_result(&claim.id, RecordResult::Failed, &host.view, 1_400.0);
    assert!(records(&host.engine.tick(&host.view, 3_100.0)).is_empty());
    assert!(records(&host.price(3_200.0, 42_410.0)).is_empty());
    // a fresh edge fires as ever
    host.price(3_300.0, 42_000.0);
    assert_eq!(records(&host.price(3_400.0, 42_400.0)).len(), 1);
}

#[test]
fn a_crossing_held_for_settings_and_one_kept_from_the_settle_end_in_one_claim_or_one_notice() {
    for settings_arrive in [true, false] {
        let mut host = Host::new(&[up_rule()], 1.0);
        host.price(0.0, 42_000.0);
        host.engine
            .set_settings_current(false, 0, &host.view, 500.0);
        assert!(host.price(1_000.0, 42_400.0).is_empty(), "held");
        host.engine.set_standing(Standing::Holder, true, 1_100.0);
        host.price(1_200.0, 42_000.0);
        // the later crossing takes the held one's place, which is recorded
        let mut steps = host.price(1_300.0, 42_400.0);
        assert_eq!(not_fired(&steps), vec![NotFiredReason::Settling]);
        if settings_arrive {
            steps.extend(
                host.engine
                    .set_settings_current(true, 1, &host.view, 1_400.0),
            );
        }
        for now in [3_100.0, 4_000.0, 6_100.0, 9_000.0] {
            steps.extend(host.engine.tick(&host.view, now));
        }
        let told = events(&steps).iter().filter(|event| event.feed).count();
        assert_eq!(records(&steps).len(), usize::from(settings_arrive));
        // with the claim out, its own timeout is the one notice
        assert_eq!(told, 1);
    }
}

#[test]
fn a_crossing_kept_while_settling_never_fires_on_a_silent_feed() {
    let mut host = crossed_while_settling();
    // a throttled page wakes long after: its last price is no proof the move still stands
    let steps = host.engine.tick(&host.view, 50_000.0);
    assert!(records(&steps).is_empty());
    assert!(not_fired(&steps).contains(&NotFiredReason::Settling));
}

#[test]
fn a_crossing_kept_while_settling_still_waits_for_stale_settings() {
    let mut host = crossed_while_settling();
    host.engine
        .set_settings_current(false, 0, &host.view, 11_500.0);
    assert!(host.engine.tick(&host.view, 12_000.0).is_empty());
    assert_eq!(host.engine.next_wake(), Some(12_000.0 + SETTINGS_WAIT_MS));
    let steps = host
        .engine
        .set_settings_current(true, 1, &host.view, 13_000.0);
    assert_eq!(records(&steps).len(), 1);
}

#[test]
fn a_move_that_reversed_while_a_settled_crossing_waited_for_settings_never_fires() {
    let mut host = crossed_while_settling();
    host.engine
        .set_settings_current(false, 0, &host.view, 11_500.0);
    assert!(host.engine.tick(&host.view, 12_000.0).is_empty());
    assert!(host.price(12_500.0, 42_000.0).is_empty());
    let steps = host
        .engine
        .set_settings_current(true, 1, &host.view, 13_000.0);
    assert!(records(&steps).is_empty());
    assert_eq!(not_fired(&steps), vec![NotFiredReason::Settling]);
    assert!(events(&steps)[0].feed);
}

#[test]
fn a_second_settings_move_ends_a_crossing_that_waited_out_a_settle_between() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let first = records(&host.price(1_000.0, 42_400.0))[0].clone();
    host.engine
        .record_result(&first.id, RecordResult::SettingsMoved, &host.view, 1_100.0);
    host.engine.set_standing(Standing::Holder, true, 1_200.0);
    host.engine
        .set_settings_current(true, 1, &host.view, 1_300.0);
    host.engine
        .set_settings_current(false, 1, &host.view, 1_400.0);
    assert!(host.engine.tick(&host.view, 3_200.0).is_empty());
    let second = records(
        &host
            .engine
            .set_settings_current(true, 1, &host.view, 3_300.0),
    )[0]
    .clone();
    let steps =
        host.engine
            .record_result(&second.id, RecordResult::SettingsMoved, &host.view, 3_400.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::StaleSettings]);
    let steps = host
        .engine
        .set_settings_current(true, 2, &host.view, 3_500.0);
    assert!(records(&steps).is_empty(), "no third claim");
}

#[test]
fn a_crossing_kept_while_settling_is_not_claimed_once_the_rule_fired_elsewhere() {
    let mut host = crossed_while_settling();
    let mut firings = Firings::new();
    firings.insert(
        "r1".into(),
        vec![StoredFiring {
            id: "web-2:Main:r1:1:1".into(),
            armed_at: ARMED_AT,
            fired_at: None,
            host: None,
        }],
    );
    host.engine
        .configure(&[up_rule()], &firings, &host.view, 11_500.0);
    let steps = host.engine.tick(&host.view, 12_000.0);
    assert!(records(&steps).is_empty());
    assert_eq!(not_fired(&steps), vec![NotFiredReason::ClaimedElsewhere]);
}

#[test]
fn a_crossing_waits_briefly_for_stale_settings() {
    // the read lands in time: the held crossing fires then
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.engine.set_settings_current(false, 0, &host.view, 0.0);
    host.price(0.0, 42_000.0);
    let steps = host.price(1_000.0, 42_400.0);
    assert!(steps.is_empty(), "held, not reported yet: {steps:?}");
    assert_eq!(host.engine.next_wake(), Some(1_000.0 + SETTINGS_WAIT_MS));
    let steps = host
        .engine
        .set_settings_current(true, 0, &host.view, 2_000.0);
    assert_eq!(records(&steps).len(), 1);

    // it does not: the miss is reported at the deadline, and nothing fires later
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.engine.set_settings_current(false, 0, &host.view, 0.0);
    host.price(0.0, 42_000.0);
    host.price(1_000.0, 42_400.0);
    let steps = host.engine.tick(&host.view, 4_000.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::StaleSettings]);
    assert!(
        records(
            &host
                .engine
                .set_settings_current(true, 0, &host.view, 5_000.0)
        )
        .is_empty()
    );
}

#[test]
fn a_firing_waits_briefly_for_stale_settings_then_stops() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (close, _) = one_send(&host.land(&claim.id));
    host.engine
        .set_settings_current(false, 0, &host.view, 1_000.0);
    assert!(sends(&host.placed(close, 0.5)).is_empty());
    // current again in time: the next action goes
    let (_, action) = one_send(
        &host
            .engine
            .set_settings_current(true, 0, &host.view, 2_000.0),
    );
    assert!(matches!(action, SpikeAction::ReduceOnly { .. }));

    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (close, _) = one_send(&host.land(&claim.id));
    host.engine
        .set_settings_current(false, 0, &host.view, 1_000.0);
    host.placed(close, 0.5);
    let steps = host.engine.tick(&host.view, 1_000.0 + SETTINGS_WAIT_MS);
    assert_eq!(kinds(&steps), vec![SpikeEventKind::Stopped]);
    assert!(!host.engine.busy());
}

#[test]
fn a_claim_another_host_made_sends_nothing_and_spends_the_rule() {
    // up-only, so a fall back to the start un-crosses it and a new rise would be a fresh edge
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let steps = host.engine.record_result(
        &claim.id,
        RecordResult::ClaimedElsewhere,
        &host.view,
        1_100.0,
    );
    assert!(sends(&steps).is_empty());
    assert_eq!(not_fired(&steps), vec![NotFiredReason::ClaimedElsewhere]);
    assert!(host.engine.watched_symbols().is_empty(), "spent");
    host.price(2_000.0, 42_000.0);
    assert!(records(&host.price(3_000.0, 42_400.0)).is_empty());
    // a firing the record already holds for this arming spends the rule at configure too
    let mut engine = SpikeEngine::new("web-2", "Main", Some("key-main"));
    let mut firings = Firings::new();
    firings.insert(
        "r1".into(),
        vec![StoredFiring {
            id: "web-1:r1:1".into(),
            armed_at: ARMED_AT,
            fired_at: None,
            host: None,
        }],
    );
    engine.configure(&[sams_rule()], &firings, &btc_view(1.0), 0.0);
    assert!(engine.watched_symbols().is_empty());
}

#[test]
fn a_claim_that_fails_or_times_out_sends_nothing() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    assert_eq!(host.engine.next_wake(), Some(1_000.0 + CLAIM_TIMEOUT_MS));
    let steps = host.engine.tick(&host.view, 6_000.0);
    assert_eq!(kinds(&steps), vec![SpikeEventKind::RecordFailed]);
    // a late answer is ignored
    assert!(host.land(&claim.id).is_empty());
    // the rule is not spent: a fresh crossing fires
    host.price(7_000.0, 42_000.0);
    let claim = records(&host.price(8_000.0, 42_400.0)).remove(0);
    let steps = host
        .engine
        .record_result(&claim.id, RecordResult::Failed, &host.view, 8_100.0);
    assert_eq!(kinds(&steps), vec![SpikeEventKind::RecordFailed]);
    assert!(sends(&steps).is_empty());
}

#[test]
fn a_repeat_rule_waits_for_its_cooldown_and_an_uncross() {
    let rule = rule_with(
        json!([{ "kind": "open", "side": "sell", "size": 0.1, "execution": { "style": "market" } }]),
        json!({ "mode": "repeat", "cooldownMs": 120_000 }),
    );
    let mut rule = rule;
    rule["trigger"]["direction"] = json!("up");
    let mut host = Host::new(&[rule], 0.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (id, _) = one_send(&host.land(&claim.id));
    host.placed(id, 0.1);
    // un-crossed and crossed again inside the cooldown
    host.price(2_000.0, 42_000.0);
    assert_eq!(
        not_fired(&host.price(3_000.0, 42_400.0)),
        vec![NotFiredReason::CoolingDown]
    );
    // still crossed when the cooldown ends: no new edge, so nothing fires
    assert!(records(&host.price(125_000.0, 42_400.0)).is_empty());
    // after the cooldown, a fresh edge fires
    host.price(130_000.0, 42_000.0);
    assert_eq!(records(&host.price(131_000.0, 42_400.0)).len(), 1);
}

#[test]
fn a_limit_rests_for_the_window_then_reports_its_fill() {
    let rule = rule_with(
        json!([{ "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.price(0.0, 42_400.0);
    let claim = records(&host.price(1_000.0, 42_080.07)).remove(0);
    assert_eq!(claim.crossing.direction, super::rules::Direction::Down);
    assert_eq!(claim.crossing.price, 42_080.07);
    let (id, action) = one_send(&host.land(&claim.id));
    assert_eq!(
        action.execution(),
        PlannedExecution::Limit {
            price: 42_080.0,
            rest_ms: 60_000.0
        }
    );
    let steps = host.placed(id, 0.5);
    assert_eq!(kinds(&steps), vec![SpikeEventKind::Resting]);
    assert!(host.engine.busy());
    assert_eq!(host.engine.next_wake(), Some(61_000.0));
    assert!(host.engine.tick(&host.view, 60_999.0).is_empty());
    let steps = host.engine.tick(&host.view, 61_000.0);
    assert_eq!(steps.len(), 1);
    assert_eq!(cancels(&steps), vec![(id, vec![format!("o{id}")])]);
    let steps = host.resolve(
        id,
        ActionResult::Ended {
            filled: 0.2,
            reason: None,
            unprotected: None,
        },
    );
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Partial, SpikeEventKind::Done]
    );
}

#[test]
fn an_up_spike_limit_rests_at_the_last_price_not_the_low() {
    let rule = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.05)).remove(0);
    assert_eq!(claim.crossing.direction, super::rules::Direction::Up);
    assert_eq!(claim.crossing.price, 42_400.05);
    let (_, action) = one_send(&host.land(&claim.id));
    let PlannedExecution::Limit { price, rest_ms } = action.execution() else {
        panic!("{action:?}");
    };
    // a sell rounds up to the tick, so it rests above the market rather than crossing it
    assert!((price - 42_400.1).abs() < 1e-6, "{price}");
    assert_eq!(rest_ms, 60_000.0);
}

#[test]
fn a_duplicate_answer_for_a_resting_limit_cancels_it() {
    let rule = rule_with(
        json!([{ "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.price(0.0, 42_400.0);
    let claim = records(&host.price(1_000.0, 42_080.0)).remove(0);
    let (id, _) = one_send(&host.land(&claim.id));
    host.placed(id, 0.5);
    let steps = host.placed(id, 0.5);
    assert!(
        kinds(&steps).contains(&SpikeEventKind::Unknown),
        "{steps:?}"
    );
    assert_eq!(cancels(&steps), vec![(id, vec![format!("o{id}")])]);
    assert!(host.engine.busy());
    let steps = host.resolve(
        id,
        ActionResult::Ended {
            filled: 0.0,
            reason: None,
            unprotected: None,
        },
    );
    assert!(
        kinds(&steps).contains(&SpikeEventKind::Expired),
        "{steps:?}"
    );
    assert!(!host.engine.busy());
}

#[test]
fn an_unknown_answer_for_a_resting_limit_cancels_it() {
    let rule = rule_with(
        json!([{ "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.price(0.0, 42_400.0);
    let claim = records(&host.price(1_000.0, 42_080.0)).remove(0);
    let (id, _) = one_send(&host.land(&claim.id));
    host.placed(id, 0.5);
    let steps = host.resolve(
        id,
        ActionResult::Unknown {
            reason: Some("lost".into()),
        },
    );
    assert!(
        kinds(&steps).contains(&SpikeEventKind::Unknown),
        "{steps:?}"
    );
    assert_eq!(cancels(&steps), vec![(id, vec![format!("o{id}")])]);
    assert!(sends(&steps).is_empty());
    assert!(host.engine.busy());
    host.resolve(
        id,
        ActionResult::Ended {
            filled: 0.0,
            reason: None,
            unprotected: None,
        },
    );
    assert!(!host.engine.busy());
}

#[test]
fn an_unknown_answer_for_a_running_chase_stops_it() {
    let rule = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "chase" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (chase, _) = one_send(&host.land(&claim.id));
    host.resolve(
        chase,
        ActionResult::ChaseStarted {
            sent: None,
            job: "j".into(),
        },
    );
    let steps = host.resolve(
        chase,
        ActionResult::Unknown {
            reason: Some("lost".into()),
        },
    );
    assert!(
        kinds(&steps).contains(&SpikeEventKind::Unknown),
        "{steps:?}"
    );
    let jobs: Vec<_> = steps
        .iter()
        .filter_map(|step| match step {
            Step::Cancel {
                id,
                target: CancelTarget::Chase { job, .. },
                ..
            } => Some((*id, job.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(jobs, vec![(chase, "j".to_string())]);
    assert!(sends(&steps).is_empty());
    assert!(host.engine.busy());
    host.resolve(
        chase,
        ActionResult::Ended {
            filled: 0.0,
            reason: None,
            unprotected: None,
        },
    );
    assert!(!host.engine.busy());
}

#[test]
fn a_limit_that_fills_before_expiry_is_never_cancelled() {
    let rule = rule_with(
        json!([{ "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit", "restMs": 5_000 } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.price(0.0, 42_400.0);
    let claim = records(&host.price(1_000.0, 42_000.0)).remove(0);
    let (id, _) = one_send(&host.land(&claim.id));
    host.placed(id, 0.5);
    let steps = host.resolve(
        id,
        ActionResult::Ended {
            filled: 0.5,
            reason: None,
            unprotected: None,
        },
    );
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Filled, SpikeEventKind::Done]
    );
    assert!(host.engine.tick(&host.view, 100_000.0).is_empty());
}

#[test]
fn an_unknown_outcome_sends_nothing_more() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (close, _) = one_send(&host.land(&claim.id));
    let steps = host.resolve(close, ActionResult::Unknown { reason: None });
    assert!(sends(&steps).is_empty());
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Unknown, SpikeEventKind::Stopped]
    );
    assert!(!host.engine.busy());
}

#[test]
fn a_refusal_is_reported_and_the_next_action_runs() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (close, _) = one_send(&host.land(&claim.id));
    let steps = host.resolve(
        close,
        ActionResult::Refused {
            reason: "the position is locked".into(),
        },
    );
    assert_eq!(kinds(&steps), vec![SpikeEventKind::Refused]);
    let (_, action) = one_send(&steps);
    assert!(matches!(action, SpikeAction::ReduceOnly { .. }));
}

#[test]
fn a_sized_down_opening_says_so() {
    let rule = rule_with(
        json!([{ "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "market" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (id, _) = one_send(&host.land(&claim.id));
    let steps = host.placed(id, 0.31);
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::SizedDown, SpikeEventKind::Done]
    );
}

#[test]
fn a_second_close_waits_for_the_position_to_move() {
    let rule = rule_with(
        json!([
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } },
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(std::slice::from_ref(&rule), 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (first, _) = one_send(&host.land(&claim.id));
    // accepted, but the store still shows 1.0: nothing is sized from it
    assert!(sends(&host.placed(first, 0.5)).is_empty());
    assert!(sends(&host.engine.on_account(&host.view, 1_200.0)).is_empty());
    // the position frame arrives
    host.view = btc_view(0.5);
    let (_, action) = one_send(&host.engine.on_account(&host.view, 1_400.0));
    assert_eq!(side_size(&action), sell(0.25));

    // and if it never arrives, the firing stops instead of closing again from 1.0
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (first, _) = one_send(&host.land(&claim.id));
    host.placed(first, 0.5);
    assert_eq!(host.engine.next_wake(), Some(1_000.0 + POSITION_WAIT_MS));
    let steps = host.engine.tick(&host.view, 6_000.0);
    assert!(sends(&steps).is_empty());
    assert_eq!(kinds(&steps), vec![SpikeEventKind::Stopped]);
}

#[test]
fn disarming_mid_firing_stops_it_and_cancels_resting_limits() {
    let mut rule = rule_with(
        json!([
            { "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit" } },
            { "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule.clone()], 0.0);
    host.price(0.0, 42_400.0);
    let claim = records(&host.price(1_000.0, 42_000.0)).remove(0);
    let (limit, _) = one_send(&host.land(&claim.id));
    let (market, _) = one_send(&host.placed(limit, 0.5));
    rule["armed"] = json!(false);
    let steps = host
        .engine
        .configure(&[rule], &Firings::new(), &host.view, 2_000.0);
    assert_eq!(kinds(&steps), vec![SpikeEventKind::Stopped]);
    assert!(cancels(&steps).contains(&(limit, vec![format!("o{limit}")])));
    // the market order already out still reports, and nothing new is sent
    let steps = host.placed(market, 0.5);
    assert!(sends(&steps).is_empty());
    host.resolve(
        limit,
        ActionResult::Ended {
            filled: 0.0,
            reason: None,
            unprotected: None,
        },
    );
    assert!(!host.engine.busy());
}

#[test]
fn a_move_across_a_silent_feed_does_not_fire() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    host.price(1_000.0, 42_010.0);
    // no rows for 15 s (gap 10 s), then the first row is 400 higher
    assert!(records(&host.price(16_000.0, 42_410.0)).is_empty());
    // measured again on live data, the next 300 fires
    assert_eq!(records(&host.price(17_000.0, 42_720.0)).len(), 1);
}

#[test]
fn a_quiet_market_keeps_its_window() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    // rows keep arriving with no new trade for 40 s
    for t in 1..=40 {
        host.engine
            .observe("BTCUSDT", None, &host.view, t as f64 * 1_000.0);
    }
    assert_eq!(records(&host.price(41_000.0, 42_300.0)).len(), 1);
}

#[test]
fn arming_during_a_move_needs_it_to_fall_back_first() {
    let mut rule = sams_rule();
    rule["armed"] = json!(false);
    let mut host = Host::new(&[rule.clone()], 1.0);
    // a disarmed rule keeps no window; arm it mid-move
    rule["armed"] = json!(true);
    host.engine
        .configure(&[rule], &Firings::new(), &host.view, 0.0);
    host.price(0.0, 42_000.0);
    assert_eq!(records(&host.price(1_000.0, 42_300.0)).len(), 1);

    // an edited rule takes the window's crossing state: a move already past it does not fire
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    host.price(1_000.0, 42_100.0);
    let mut edited = sams_rule();
    edited["trigger"]["threshold"]["value"] = json!(50);
    host.engine
        .configure(&[edited], &Firings::new(), &host.view, 1_500.0);
    assert!(records(&host.price(2_000.0, 42_110.0)).is_empty());
}

#[test]
fn a_chase_starts_and_the_next_action_proceeds() {
    let rule = rule_with(
        json!([
            { "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "chase" } },
            { "kind": "open", "side": "sell", "size": 0.1, "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (chase, action) = one_send(&host.land(&claim.id));
    assert_eq!(action.execution(), PlannedExecution::Chase);
    let steps = host.resolve(
        chase,
        ActionResult::ChaseStarted {
            sent: Some(0.5),
            job: "j1".into(),
        },
    );
    assert_eq!(kinds(&steps), vec![SpikeEventKind::Chasing]);
    let (open, _) = one_send(&steps);
    host.placed(open, 0.1);
    assert!(host.engine.busy(), "the chase is still running");
    let steps = host.resolve(
        chase,
        ActionResult::Ended {
            filled: 0.5,
            reason: None,
            unprotected: None,
        },
    );
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::ChaseEnded, SpikeEventKind::Done]
    );
}

#[test]
fn a_skipped_action_is_reported_and_the_rest_run() {
    let mut host = Host::new(&[sams_rule()], 0.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let steps = host.land(&claim.id);
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Fired, SpikeEventKind::Skipped]
    );
    let (_, action) = one_send(&steps);
    assert!(matches!(action, SpikeAction::ReduceOnly { .. }));
}

#[test]
fn percent_rules_and_direction() {
    let mut rule = sams_rule();
    rule["trigger"] = json!({ "windowMs": 30_000, "threshold": { "kind": "percent", "value": 1 }, "direction": "down" });
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    // +2% is the wrong way
    assert!(records(&host.price(1_000.0, 42_840.0)).is_empty());
    // 1% down from the 42,840 high
    let claims = records(&host.price(2_000.0, 42_411.0));
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].crossing.from_price, 42_840.0);
}

#[test]
fn invalid_rules_are_reported_once_and_other_accounts_ignored() {
    let mut bad = sams_rule();
    bad["id"] = json!("r2");
    bad["trigger"]["windowMs"] = json!(1);
    // another venue account's rules, valid or not, are not this engine's
    let mut other = sams_rule();
    other["id"] = json!("r3");
    other["account"] = json!("Other");
    other["accountKey"] = json!("key-other");
    let mut other_bad = other.clone();
    other_bad["id"] = json!("r5");
    other_bad["trigger"]["windowMs"] = json!(1);
    let mut wrong_symbol = sams_rule();
    wrong_symbol["id"] = json!("r4");
    wrong_symbol["symbol"] = json!("DOGEUSDT");
    let rules = [sams_rule(), bad, other, other_bad, wrong_symbol];
    let mut engine = SpikeEngine::new("web-1", "Main", Some("key-main"));
    let steps = engine.configure(&rules, &Firings::new(), &btc_view(1.0), 0.0);
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::RuleRefused, SpikeEventKind::RuleRefused]
    );
    assert!(
        engine
            .configure(&rules, &Firings::new(), &btc_view(1.0), 1.0)
            .is_empty()
    );
    assert_eq!(engine.watched_symbols(), vec!["BTCUSDT".to_owned()]);
}

#[test]
fn a_hedged_close_any_sends_one_order_per_leg_in_turn() {
    let rule = rule_with(
        json!([{ "kind": "close", "percent": 100, "side": "any", "execution": { "style": "market" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.view = AccountView {
        venue: "binance".into(),
        markets: vec![market("BTCUSDT", 0.001, 0.1, None)],
        positions: vec![
            position("BTCUSDT", PositionSide::Long, 2.0),
            position("BTCUSDT", PositionSide::Short, 1.0),
        ],
        locked: vec![],
        hedged: true,
        auto_stop_labels: vec!["Main".into()],
    };
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (long, action) = one_send(&host.land(&claim.id));
    assert_eq!(side_size(&action), sell(2.0));
    let (short, action) = one_send(&host.placed(long, 2.0));
    assert_eq!(side_size(&action), (OrderSide::Buy, 1.0));
    assert_eq!(
        kinds(&host.placed(short, 1.0)),
        vec![SpikeEventKind::Placed, SpikeEventKind::Done]
    );
}

#[test]
fn steps_serialize_for_the_javascript_hosts() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let steps = host.price(1_000.0, 42_400.0);
    let value = serde_json::to_value(&steps).unwrap();
    assert_eq!(value[0]["step"], "record");
    assert_eq!(value[0]["ruleId"], "r1");
    assert_eq!(value[0]["crossing"]["direction"], "up");
    let result: ActionResult =
        serde_json::from_value(json!({ "kind": "placed", "orderIds": ["1"], "sent": 0.5 }))
            .unwrap();
    assert_eq!(
        result,
        ActionResult::Placed {
            order_ids: vec!["1".into()],
            sent: 0.5,
            filled: None,
        }
    );
}

#[test]
fn a_claim_refused_for_a_changed_rule_holds_it_until_a_new_copy_arrives() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    assert_eq!(claim.rule_updated_at, ARMED_AT);
    let steps =
        host.engine
            .record_result(&claim.id, RecordResult::RuleChanged, &host.view, 1_100.0);
    assert!(sends(&steps).is_empty());
    assert_eq!(not_fired(&steps), vec![NotFiredReason::RuleChanged]);
    // the same copy fires nothing on a fresh edge
    host.price(2_000.0, 42_000.0);
    assert!(records(&host.price(3_000.0, 42_400.0)).is_empty());
    // a re-read with the new updatedAt runs again
    let mut fresh = up_rule();
    fresh["updatedAt"] = json!(ARMED_AT + 1.0);
    host.engine
        .configure(&[fresh], &Firings::new(), &host.view, 3_500.0);
    host.price(4_000.0, 42_000.0);
    assert_eq!(records(&host.price(5_000.0, 42_400.0)).len(), 1);
}

#[test]
fn a_venue_account_key_runs_the_rule_under_any_label() {
    let mut rule = sams_rule();
    rule["accountKey"] = json!("lease-key-1");
    let view = btc_view(1.0);
    let mut other_label = SpikeEngine::new("web-1", "Main (2)", Some("lease-key-1"));
    other_label.configure(std::slice::from_ref(&rule), &Firings::new(), &view, 0.0);
    assert_eq!(other_label.watched_symbols(), vec!["BTCUSDT".to_owned()]);
    let mut other_venue = SpikeEngine::new("web-1", "Main", Some("lease-key-2"));
    other_venue.configure(std::slice::from_ref(&rule), &Firings::new(), &view, 0.0);
    assert!(other_venue.watched_symbols().is_empty());
}

#[test]
fn a_partial_position_frame_does_not_size_the_next_close() {
    let rule = rule_with(
        json!([
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } },
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (first, _) = one_send(&host.land(&claim.id));
    host.placed(first, 0.5);
    // the fill arrives in two frames: 0.8, then 0.5
    host.view = btc_view(0.8);
    assert!(sends(&host.engine.on_account(&host.view, 1_200.0)).is_empty());
    host.view = btc_view(0.5);
    let (_, action) = one_send(&host.engine.on_account(&host.view, 1_300.0));
    assert_eq!(side_size(&action), sell(0.25));
}

#[test]
fn a_chase_before_a_close_does_not_hold_it() {
    let rule = rule_with(
        json!([
            { "kind": "reduceOnly", "side": "sell", "size": 0.1, "execution": { "style": "chase" } },
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (chase, _) = one_send(&host.land(&claim.id));
    let steps = host.resolve(
        chase,
        ActionResult::ChaseStarted {
            sent: Some(0.1),
            job: "j".into(),
        },
    );
    let (_, action) = one_send(&steps);
    assert_eq!(side_size(&action), sell(0.5));
}

#[test]
fn deadlines_are_met_from_frames_when_timers_are_throttled() {
    let rule = rule_with(
        json!([{ "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit", "restMs": 5_000 } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.price(0.0, 42_400.0);
    let claim = records(&host.price(1_000.0, 42_000.0)).remove(0);
    let (id, _) = one_send(&host.land(&claim.id));
    host.placed(id, 0.5);
    // no tick ever runs; the next ticker row past the rest time cancels the remainder
    let steps = host.engine.observe("BTCUSDT", None, &host.view, 6_000.0);
    assert_eq!(steps.len(), 1);
    assert_eq!(cancels(&steps), vec![(id, vec![format!("o{id}")])]);
}

#[test]
fn a_claim_answered_after_its_deadline_sends_nothing() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let steps = host
        .engine
        .record_result(&claim.id, RecordResult::Landed, &host.view, 6_100.0);
    assert!(sends(&steps).is_empty());
    assert_eq!(kinds(&steps), vec![SpikeEventKind::RecordFailed]);
}

fn hedged_view() -> AccountView {
    let mut long = position("BTCUSDT", PositionSide::Long, 2.0);
    let mut short = position("BTCUSDT", PositionSide::Short, 1.0);
    long.position_mode = Some(crate::types::PositionMode::Hedged);
    short.position_mode = Some(crate::types::PositionMode::Hedged);
    AccountView {
        venue: "binance".into(),
        markets: vec![market("BTCUSDT", 0.001, 0.1, None)],
        positions: vec![long, short],
        locked: vec![],
        hedged: false,
        auto_stop_labels: vec!["Main".into()],
    }
}

#[test]
fn a_queued_leg_is_checked_like_a_new_action() {
    let rule = rule_with(
        json!([{ "kind": "close", "percent": 100, "side": "any", "execution": { "style": "market" } }]),
        json!({ "mode": "once" }),
    );
    // settings went stale between the legs
    let mut host = Host::new(std::slice::from_ref(&rule), 0.0);
    host.view = hedged_view();
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (long, _) = one_send(&host.land(&claim.id));
    host.engine
        .set_settings_current(false, 0, &host.view, 1_000.0);
    let steps = host.placed(long, 2.0);
    assert!(sends(&steps).is_empty());
    let steps = host.engine.tick(&host.view, 1_000.0 + SETTINGS_WAIT_MS);
    assert!(kinds(&steps).contains(&SpikeEventKind::Stopped));

    // the short leg was locked between the legs
    let mut host = Host::new(&[rule], 0.0);
    host.view = hedged_view();
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (long, _) = one_send(&host.land(&claim.id));
    host.view.locked = vec![super::plan::LockedLeg {
        symbol: "BTCUSDT".into(),
        side: PositionSide::Short,
    }];
    let steps = host.placed(long, 2.0);
    assert!(sends(&steps).is_empty());
    assert_eq!(
        kinds(&steps),
        vec![
            SpikeEventKind::Placed,
            SpikeEventKind::Skipped,
            SpikeEventKind::Done
        ]
    );
}

#[test]
fn losing_the_lease_stops_the_firing() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine.set_standing(Standing::Standby, false, 1_050.0);
    let steps = host.land(&claim.id);
    assert!(sends(&steps).is_empty());
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Fired, SpikeEventKind::Stopped]
    );
}

#[test]
fn back_to_back_market_orders_chain_the_expected_position() {
    // hedged close-any: two legs, then a second close of the remainder
    let rule = rule_with(
        json!([
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } },
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.view = hedged_view();
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (long, _) = one_send(&host.land(&claim.id));
    let (short, _) = one_send(&host.placed(long, 1.0));
    assert!(sends(&host.placed(short, 0.5)).is_empty());
    // both fills show
    host.view.positions[0].contracts = 1.0;
    host.view.positions[1].contracts = 0.5;
    let steps = host.engine.on_account(&host.view, 1_500.0);
    let sizes: Vec<(OrderSide, f64)> = sends(&steps).iter().map(|(_, a)| side_size(a)).collect();
    assert_eq!(sizes, vec![sell(0.5)]);

    // one-way: open, reduce-only, then a close of what both leave
    let rule = rule_with(
        json!([
            { "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "market" } },
            { "kind": "reduceOnly", "side": "sell", "size": 0.2, "execution": { "style": "market" } },
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (open, _) = one_send(&host.land(&claim.id));
    let (reduce, _) = one_send(&host.placed(open, 0.5));
    assert!(sends(&host.placed(reduce, 0.2)).is_empty());
    host.view = btc_view(1.3);
    let (_, action) = one_send(&host.engine.on_account(&host.view, 1_500.0));
    assert_eq!(side_size(&action), sell(0.65));
}

#[test]
fn no_past_deadline_is_reported_while_a_later_order_runs() {
    let rule = rule_with(
        json!([
            { "kind": "open", "side": "buy", "size": 0.1, "execution": { "style": "market" } },
            { "kind": "reduceOnly", "side": "sell", "size": 0.1, "execution": { "style": "chase" } }
        ]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (open, _) = one_send(&host.land(&claim.id));
    assert!(sends(&host.placed(open, 0.1)).is_empty());
    host.view.positions[0].contracts = 1.1;
    let (chase, _) = one_send(&host.engine.on_account(&host.view, 1_200.0));
    host.resolve(
        chase,
        ActionResult::ChaseStarted {
            sent: None,
            job: "j".into(),
        },
    );
    let steps = host.engine.tick(&host.view, 100_000.0);
    assert!(steps.is_empty(), "{steps:?}");
    assert_eq!(host.engine.next_wake(), None);
}

#[test]
fn an_answer_that_fits_nothing_is_reported_and_stops_the_chase() {
    let rule = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "chase" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (chase, _) = one_send(&host.land(&claim.id));
    host.resolve(
        chase,
        ActionResult::ChaseStarted {
            sent: None,
            job: "j".into(),
        },
    );
    let steps = host.resolve(chase, ActionResult::Refused { reason: "x".into() });
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Unknown, SpikeEventKind::Stopped]
    );
    // the chase may still be working, so it is stopped rather than forgotten
    assert_eq!(cancels(&steps), vec![(chase, Vec::new())]);
    assert!(host.engine.busy());
    host.resolve(
        chase,
        ActionResult::Ended {
            filled: 0.0,
            reason: None,
            unprotected: None,
        },
    );
    assert!(!host.engine.busy());
}

#[test]
fn disarming_while_the_claim_is_out_reports_it() {
    let mut rule = sams_rule();
    let mut host = Host::new(&[rule.clone()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    rule["armed"] = json!(false);
    let steps = host
        .engine
        .configure(&[rule], &Firings::new(), &host.view, 1_100.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::RuleChanged]);
    assert!(host.land(&claim.id).is_empty());
}

#[test]
fn a_market_order_that_fills_short_says_so_and_sizes_the_next_close_from_its_fill() {
    let rule = rule_with(
        json!([
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } },
            { "kind": "close", "percent": 100, "side": "any", "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (close, _) = one_send(&host.land(&claim.id));
    let steps = host.resolve(
        close,
        ActionResult::Placed {
            order_ids: vec!["o1".into()],
            sent: 0.5,
            filled: Some(0.2),
        },
    );
    assert_eq!(kinds(&steps), vec![SpikeEventKind::Partial]);
    assert!(sends(&steps).is_empty(), "the second close waits for 0.8");
    // the position frame still says 0.5 filled: not the expected 0.8, so nothing goes
    host.view.positions[0].contracts = 0.5;
    assert!(sends(&host.engine.on_account(&host.view, 1_200.0)).is_empty());
    host.view.positions[0].contracts = 0.8;
    let (_, action) = one_send(&host.engine.on_account(&host.view, 1_300.0));
    assert_eq!(side_size(&action), sell(0.8));
}

#[test]
fn a_send_the_host_never_answers_becomes_unknown_at_its_deadline() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (close, _) = one_send(&host.land(&claim.id));
    assert_eq!(host.engine.next_wake(), Some(1_000.0 + ORDER_ANSWER_MS));
    assert!(host.engine.tick(&host.view, 30_999.0).is_empty());
    let steps = host.engine.tick(&host.view, 31_000.0);
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Unknown, SpikeEventKind::Stopped]
    );
    assert!(sends(&steps).is_empty());
    assert!(!host.engine.busy());
    // a late answer finds nothing
    assert!(host.placed(close, 0.5).is_empty());
}

#[test]
fn a_cancel_the_host_never_answers_becomes_unknown() {
    let rule = rule_with(
        json!([{ "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.price(0.0, 42_400.0);
    let claim = records(&host.price(1_000.0, 42_000.0)).remove(0);
    let (limit, _) = one_send(&host.land(&claim.id));
    host.placed(limit, 0.5);
    // rests for the 60 s window, then the cancel goes out and is never answered
    let steps = host.engine.tick(&host.view, 61_000.0);
    assert!(matches!(steps[0], Step::Cancel { .. }));
    assert_eq!(host.engine.next_wake(), Some(61_000.0 + ORDER_ANSWER_MS));
    let steps = host.engine.tick(&host.view, 91_000.0);
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Unknown, SpikeEventKind::Stopped]
    );
    assert!(!host.engine.busy());
}

#[test]
fn disarming_stops_a_running_chase_and_waits_for_its_fill() {
    let mut rule = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "chase" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule.clone()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (chase, _) = one_send(&host.land(&claim.id));
    host.resolve(
        chase,
        ActionResult::ChaseStarted {
            sent: Some(0.5),
            job: "j1".into(),
        },
    );
    assert_eq!(
        host.engine.next_wake(),
        None,
        "a running chase has no deadline"
    );
    rule["armed"] = json!(false);
    let steps = host
        .engine
        .configure(&[rule], &Firings::new(), &host.view, 2_000.0);
    assert!(cancels(&steps).contains(&(chase, Vec::new())));
    assert!(host.engine.busy(), "the chase reports what it filled");
    let steps = host.resolve(
        chase,
        ActionResult::Ended {
            filled: 0.3,
            reason: Some("stopped".into()),
            unprotected: None,
        },
    );
    assert_eq!(kinds(&steps), vec![SpikeEventKind::ChaseEnded]);
    assert!(!host.engine.busy());
}

#[test]
fn an_edit_that_keeps_the_arming_keeps_a_once_rule_spent() {
    let mut rule = up_rule();
    let mut host = Host::new(&[rule.clone()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.land(&claim.id);
    // the threshold changes but the arming does not, and the firings read has not caught up
    rule["trigger"]["threshold"]["value"] = json!(200);
    rule["updatedAt"] = json!(ARMED_AT + 1.0);
    host.engine
        .configure(&[rule], &Firings::new(), &host.view, 2_000.0);
    host.price(70_000.0, 42_000.0);
    assert!(records(&host.price(71_000.0, 42_400.0)).is_empty());
}

#[test]
fn firing_ids_carry_the_arming() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    assert_eq!(claim.id, format!("web-1:Main:r1:{ARMED_AT}:1"));
}

fn stop_reasons(steps: &[Step]) -> Vec<StopReason> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Event(event) => event.stop,
            _ => None,
        })
        .collect()
}

fn fired_host(rule: Value, long: f64) -> (Host, u64, SpikeAction) {
    let mut host = Host::new(&[rule], long);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (id, action) = one_send(&host.land(&claim.id));
    (host, id, action)
}

fn disarm(host: &mut Host, rule: &Value, now: f64) -> Vec<Step> {
    let mut rule = rule.clone();
    rule["armed"] = json!(false);
    host.now = now;
    host.engine
        .configure(&[rule], &Firings::new(), &host.view, now)
}

#[test]
fn an_order_stopped_while_being_placed_is_cancelled_when_its_answer_arrives() {
    let limit = rule_with(
        json!([{ "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let (mut host, id, _) = fired_host(limit.clone(), 1.0);
    assert_eq!(
        stop_reasons(&disarm(&mut host, &limit, 1_500.0)),
        vec![StopReason::RuleDisarmed]
    );
    let steps = host.placed(id, 0.5);
    assert!(cancels(&steps).contains(&(id, vec![format!("o{id}")])));
    host.resolve(
        id,
        ActionResult::Ended {
            filled: 0.0,
            reason: None,
            unprotected: None,
        },
    );
    assert!(!host.engine.busy());

    let chase = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "chase" } }]),
        json!({ "mode": "once" }),
    );
    let (mut host, id, _) = fired_host(chase.clone(), 1.0);
    disarm(&mut host, &chase, 1_500.0);
    let steps = host.resolve(
        id,
        ActionResult::ChaseStarted {
            sent: Some(0.5),
            job: "j1".into(),
        },
    );
    assert!(cancels(&steps).contains(&(id, Vec::new())));
    host.resolve(
        id,
        ActionResult::Ended {
            filled: 0.1,
            reason: None,
            unprotected: None,
        },
    );
    assert!(!host.engine.busy());
}

#[test]
fn a_refused_order_between_market_orders_keeps_the_close_waiting() {
    let rule = rule_with(
        json!([
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } },
            { "kind": "reduceOnly", "side": "sell", "size": 0.1, "execution": { "style": "market" } },
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let (mut host, close, _) = fired_host(rule, 1.0);
    let (reduce, _) = one_send(&host.placed(close, 0.5));
    let steps = host.resolve(
        reduce,
        ActionResult::Refused {
            reason: "no".into(),
        },
    );
    assert!(
        sends(&steps).is_empty(),
        "the close waits for the first close's 0.5"
    );
    host.view.positions[0].contracts = 0.5;
    let (_, action) = one_send(&host.engine.on_account(&host.view, 1_200.0));
    assert_eq!(side_size(&action), sell(0.25));
}

#[test]
fn a_chase_or_limit_after_a_market_order_waits_for_it_to_show() {
    for style in ["chase", "limit"] {
        let rule = rule_with(
            json!([
                { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } },
                { "kind": "reduceOnly", "side": "sell", "size": 0.1, "execution": { "style": style } },
                { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } }
            ]),
            json!({ "mode": "once" }),
        );
        let (mut host, close, _) = fired_host(rule, 1.0);
        assert!(sends(&host.placed(close, 0.5)).is_empty(), "{style}");
        host.view.positions[0].contracts = 0.5;
        let (middle, _) = one_send(&host.engine.on_account(&host.view, 1_200.0));
        let answer = if style == "chase" {
            ActionResult::ChaseStarted {
                sent: Some(0.1),
                job: "j".into(),
            }
        } else {
            ActionResult::Placed {
                order_ids: vec!["l".into()],
                sent: 0.1,
                filled: None,
            }
        };
        // the close after a limit or chase sizes from the position as it stands, fills included
        host.view.positions[0].contracts = 0.45;
        let (_, action) = one_send(&host.resolve(middle, answer));
        assert_eq!(side_size(&action), sell(0.225), "{style}");
    }
}

#[test]
fn a_view_seen_while_a_later_order_is_answered_counts() {
    let rule = rule_with(
        json!([
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } },
            { "kind": "reduceOnly", "side": "sell", "size": 0.1, "execution": { "style": "market" } },
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let (mut host, close, _) = fired_host(rule, 1.0);
    let (reduce, _) = one_send(&host.placed(close, 0.5));
    // the first close shows while the reduce-only is out; its answer comes after the 5 s wait
    host.view.positions[0].contracts = 0.5;
    assert!(sends(&host.engine.on_account(&host.view, 1_300.0)).is_empty());
    host.now = 5_500.0;
    let steps = host.resolve(
        reduce,
        ActionResult::Refused {
            reason: "no".into(),
        },
    );
    assert!(stop_reasons(&steps).is_empty(), "{steps:?}");
    let (_, action) = one_send(&steps);
    assert_eq!(side_size(&action), sell(0.25));
}

#[test]
fn the_position_wait_is_met_from_ticker_frames_and_a_late_view_sends_nothing() {
    let rule = rule_with(
        json!([
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } },
            { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let (mut host, close, _) = fired_host(rule, 1.0);
    host.placed(close, 0.5);
    let steps = host.price(20_000.0, 42_300.0);
    assert_eq!(stop_reasons(&steps), vec![StopReason::PositionLate]);
    host.view.positions[0].contracts = 0.5;
    assert!(sends(&host.engine.on_account(&host.view, 25_000.0)).is_empty());
    assert!(!host.engine.busy());
}

#[test]
fn a_position_wait_with_no_close_left_does_not_stop_the_firing() {
    let rule = rule_with(
        json!([
            { "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "market" } },
            { "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit" } }
        ]),
        json!({ "mode": "once" }),
    );
    let (mut host, open, _) = fired_host(rule, 1.0);
    assert!(sends(&host.placed(open, 0.5)).is_empty());
    // the view never shows it; with no close to size, the wait lapses and the limit goes
    let steps = host.engine.tick(&host.view, 1_000.0 + POSITION_WAIT_MS);
    assert!(stop_reasons(&steps).is_empty(), "{steps:?}");
    let (limit, _) = one_send(&steps);
    host.placed(limit, 0.5);
    assert!(host.engine.busy(), "the limit still rests");
}

#[test]
fn a_rule_changed_answer_for_an_older_copy_does_not_hold_the_new_one() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    // renamed elsewhere while the claim was out; the new copy arrives first
    let mut renamed = up_rule();
    renamed["name"] = json!("spike");
    renamed["updatedAt"] = json!(ARMED_AT + 1.0);
    host.engine
        .configure(&[renamed], &Firings::new(), &host.view, 1_100.0);
    host.engine
        .record_result(&claim.id, RecordResult::RuleChanged, &host.view, 1_200.0);
    host.price(2_000.0, 42_000.0);
    host.price(70_000.0, 42_000.0);
    assert_eq!(records(&host.price(71_000.0, 42_400.0)).len(), 1);
}

#[test]
fn a_crossing_of_a_held_rule_is_reported() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine
        .record_result(&claim.id, RecordResult::RuleChanged, &host.view, 1_200.0);
    host.price(2_000.0, 42_000.0);
    host.price(70_000.0, 42_000.0);
    assert_eq!(
        not_fired(&host.price(71_000.0, 42_400.0)),
        vec![NotFiredReason::AwaitingRule]
    );
}

#[test]
fn an_answer_of_the_wrong_kind_is_unknown() {
    let (mut host, id, _) = fired_host(sams_rule(), 1.0);
    let steps = host.resolve(
        id,
        ActionResult::ChaseStarted {
            sent: None,
            job: "j".into(),
        },
    );
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Unknown, SpikeEventKind::Stopped]
    );
    assert!(!host.engine.busy());
}

#[test]
fn a_hedged_close_counts_as_one_action() {
    let rule = rule_with(
        json!([{ "kind": "close", "percent": 100, "side": "any", "execution": { "style": "market" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.view = hedged_view();
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (long, _) = one_send(&host.land(&claim.id));
    let (short, _) = one_send(&host.placed(long, 2.0));
    let steps = host.placed(short, 1.0);
    let done = steps
        .iter()
        .find_map(|step| match step {
            Step::Event(event) if event.kind == SpikeEventKind::Done => {
                Some(event.message.to_string())
            }
            _ => None,
        })
        .expect("done");
    assert!(done.contains("1 of 1"), "{done}");
}

#[test]
fn a_flat_hedged_account_expects_both_legs() {
    let rule = rule_with(
        json!([
            { "kind": "open", "side": "buy", "size": 1, "execution": { "style": "market" } },
            { "kind": "open", "side": "sell", "size": 1, "execution": { "style": "market" } },
            { "kind": "close", "percent": 50, "side": "long", "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.view.hedged = true;
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (buy, _) = one_send(&host.land(&claim.id));
    let (sell_id, _) = one_send(&host.placed(buy, 1.0));
    assert!(sends(&host.placed(sell_id, 1.0)).is_empty());
    host.view = hedged_view();
    host.view.positions[0].contracts = 1.0;
    let (_, action) = one_send(&host.engine.on_account(&host.view, 1_200.0));
    assert_eq!(side_size(&action), sell(0.5));
}

#[test]
fn a_refusal_is_reported_again_after_the_rule_was_fixed_and_broken() {
    let mut bad = sams_rule();
    bad["trigger"]["windowMs"] = json!(1);
    let mut engine = SpikeEngine::new("web-1", "Main", Some("key-main"));
    let view = btc_view(1.0);
    assert_eq!(
        kinds(&engine.configure(std::slice::from_ref(&bad), &Firings::new(), &view, 0.0)).len(),
        1
    );
    assert!(
        engine
            .configure(std::slice::from_ref(&bad), &Firings::new(), &view, 1.0)
            .is_empty()
    );
    engine.configure(&[sams_rule()], &Firings::new(), &view, 2.0);
    assert_eq!(
        kinds(&engine.configure(&[bad], &Firings::new(), &view, 3.0)).len(),
        1
    );
}

#[test]
fn another_venue_accounts_invalid_rule_is_not_reported_here() {
    let mut bad = sams_rule();
    bad["accountKey"] = json!("key-other");
    bad["trigger"]["windowMs"] = json!(1);
    let mut engine = SpikeEngine::new("web-1", "Main", Some("key-main"));
    assert!(
        engine
            .configure(&[bad], &Firings::new(), &btc_view(1.0), 0.0)
            .is_empty()
    );
}

#[test]
fn the_holder_reports_a_silent_ticker_once() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    assert_eq!(host.engine.next_wake(), Some(10_000.0));
    assert!(host.engine.tick(&host.view, 9_999.0).is_empty());
    // a host that wakes exactly at next_wake meets it
    let steps = host.engine.tick(&host.view, 10_000.0);
    assert_eq!(kinds(&steps), vec![SpikeEventKind::PricesStalled]);
    assert_eq!(
        host.engine.stalled_symbols(10_000.0),
        vec!["BTCUSDT".to_owned()]
    );
    assert!(host.engine.tick(&host.view, 12_000.0).is_empty());
    // rows return, then stop again
    host.price(13_000.0, 42_000.0);
    assert!(host.engine.stalled_symbols(13_000.0).is_empty());
    assert_eq!(
        kinds(&host.engine.tick(&host.view, 23_000.0)),
        vec![SpikeEventKind::PricesStalled]
    );

    // a symbol that never gets a row is reported after the first-price wait
    let mut host = Host::new(&[sams_rule()], 1.0);
    assert!(host.engine.tick(&host.view, 29_000.0).is_empty());
    assert_eq!(
        kinds(&host.engine.tick(&host.view, FIRST_PRICE_WAIT_MS)),
        vec![SpikeEventKind::PricesStalled]
    );
    // a standby host reports nothing
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.engine.set_standing(Standing::Standby, false, 0.0);
    assert!(host.engine.tick(&host.view, 60_000.0).is_empty());
}

fn events(steps: &[Step]) -> Vec<&SpikeEvent> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Event(event) => Some(event),
            _ => None,
        })
        .collect()
}

#[test]
fn sends_cancels_and_events_serialize_in_the_hosts_shape() {
    let limit = rule_with(
        json!([{ "kind": "close", "percent": 50, "side": "any", "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[limit], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let steps = host.land(&claim.id);
    let value = serde_json::to_value(&steps).unwrap();
    assert_eq!(value[0]["step"], "event");
    assert_eq!(value[0]["kind"], "fired");
    assert_eq!(value[0]["feed"], true);
    assert_eq!(value[0]["message"]["key"], "trade.spike-trigger-fired");
    let send = &value[1];
    assert_eq!(send["step"], "send");
    assert_eq!(send["ruleId"], "r1");
    assert_eq!(send["firingId"], claim.id);
    assert_eq!(send["account"], "Main");
    assert_eq!(send["action"]["kind"], "close");
    assert_eq!(send["action"]["positionSide"], "long");
    assert_eq!(send["action"]["execution"]["style"], "limit");
    assert_eq!(send["action"]["execution"]["restMs"], 60_000.0);
    let id = send["id"].as_u64().unwrap();
    host.placed(id, 0.5);
    let steps = host.engine.tick(&host.view, 61_000.0);
    let cancel = &serde_json::to_value(&steps).unwrap()[0];
    assert_eq!(cancel["step"], "cancel");
    assert_eq!(cancel["ruleId"], "r1");
    assert_eq!(cancel["target"]["kind"], "placement");
    assert_eq!(cancel["target"]["orderIds"], json!([format!("o{id}")]));
    assert_eq!(cancel["target"]["clientOrderIds"], json!([]));
}

#[test]
fn the_hosts_inputs_deserialize() {
    let view: AccountView = serde_json::from_value(json!({
        "venue": "binance",
        "markets": [],
        "positions": [],
        "locked": [{ "symbol": "BTCUSDT", "side": "long" }],
        "hedged": true
    }))
    .unwrap();
    assert!(view.hedged);
    assert_eq!(view.locked[0].side, PositionSide::Long);
    let standing: Standing = serde_json::from_value(json!("fallback")).unwrap();
    assert_eq!(standing, Standing::Fallback);
    let record: RecordResult = serde_json::from_value(json!("claimedElsewhere")).unwrap();
    assert_eq!(record, RecordResult::ClaimedElsewhere);
    let unknown: ActionResult =
        serde_json::from_value(json!({ "kind": "unknown", "reason": "timeout" })).unwrap();
    assert_eq!(
        unknown,
        ActionResult::Unknown {
            reason: Some("timeout".into())
        }
    );
}

#[test]
fn a_repeat_rule_another_host_fired_cools_down_and_stays_watched() {
    let rule = rule_with(
        sams_rule()["actions"].clone(),
        json!({ "mode": "repeat", "cooldownMs": 60_000 }),
    );
    let mut rule = rule;
    rule["trigger"]["direction"] = json!("up");
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine.record_result(
        &claim.id,
        RecordResult::ClaimedElsewhere,
        &host.view,
        1_100.0,
    );
    assert_eq!(host.engine.watched_symbols(), vec!["BTCUSDT".to_owned()]);
    host.price(2_000.0, 42_000.0);
    assert_eq!(
        not_fired(&host.price(3_000.0, 42_400.0)),
        vec![NotFiredReason::CoolingDown]
    );
}

#[test]
fn a_rule_changed_answer_leaves_no_cooldown() {
    let mut rule = rule_with(
        sams_rule()["actions"].clone(),
        json!({ "mode": "repeat", "cooldownMs": 300_000 }),
    );
    rule["trigger"]["direction"] = json!("up");
    let mut host = Host::new(std::slice::from_ref(&rule), 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine
        .record_result(&claim.id, RecordResult::RuleChanged, &host.view, 1_100.0);
    let mut edited = rule;
    edited["trigger"]["threshold"]["value"] = json!(200);
    edited["updatedAt"] = json!(ARMED_AT + 1.0);
    host.engine
        .configure(&[edited], &Firings::new(), &host.view, 1_200.0);
    host.price(2_000.0, 42_000.0);
    host.price(70_000.0, 42_000.0);
    assert_eq!(records(&host.price(71_000.0, 42_300.0)).len(), 1);
}

#[test]
fn a_placed_answer_for_a_chase_is_unknown() {
    let rule = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "chase" } }]),
        json!({ "mode": "once" }),
    );
    let (mut host, id, _) = fired_host(rule, 1.0);
    let steps = host.placed(id, 0.5);
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Unknown, SpikeEventKind::Stopped]
    );
}

#[test]
fn a_sized_down_chase_says_so() {
    let rule = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "chase" } }]),
        json!({ "mode": "once" }),
    );
    let (mut host, id, _) = fired_host(rule, 1.0);
    let steps = host.resolve(
        id,
        ActionResult::ChaseStarted {
            sent: Some(0.3),
            job: "j".into(),
        },
    );
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::SizedDown, SpikeEventKind::Chasing]
    );
}

#[test]
fn an_unknown_symbol_is_refused_at_configure() {
    let mut doge = sams_rule();
    doge["symbol"] = json!("DOGEUSDT");
    let mut engine = SpikeEngine::new("web-1", "Main", Some("key-main"));
    let steps = engine.configure(&[doge], &Firings::new(), &btc_view(1.0), 0.0);
    assert_eq!(kinds(&steps), vec![SpikeEventKind::RuleRefused]);
    assert!(engine.watched_symbols().is_empty());
}

#[test]
fn a_rule_whose_account_key_changed_is_reported_under_its_label() {
    let mut engine = SpikeEngine::new("web-1", "Main", Some("key-rotated"));
    let steps = engine.configure(&[sams_rule()], &Firings::new(), &btc_view(1.0), 0.0);
    assert_eq!(kinds(&steps), vec![SpikeEventKind::RuleRefused]);
    // another label's rule for another venue account is not this engine's to report
    let mut other = SpikeEngine::new("web-1", "Other", Some("key-other"));
    assert!(
        other
            .configure(&[sams_rule()], &Firings::new(), &btc_view(1.0), 0.0)
            .is_empty()
    );
}

#[test]
fn losing_the_lease_mid_firing_stops_it_and_cancels_its_orders_at_once() {
    let rule = rule_with(
        json!([
            { "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit" } },
            { "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "market" } }
        ]),
        json!({ "mode": "once" }),
    );
    let (mut host, limit, _) = fired_host(rule, 1.0);
    let (market, _) = one_send(&host.placed(limit, 0.5));
    let steps = host.engine.set_standing(Standing::Standby, false, 1_500.0);
    assert_eq!(stop_reasons(&steps), vec![StopReason::LostLease]);
    assert_eq!(cancels(&steps), vec![(limit, vec![format!("o{limit}")])]);
    assert!(sends(&host.placed(market, 0.5)).is_empty());
}

#[test]
fn only_the_holder_and_a_leaderless_account_reach_the_feed() {
    // the holder says why it did not act
    let rule = rule_with(
        sams_rule()["actions"].clone(),
        json!({ "mode": "repeat", "cooldownMs": 120_000 }),
    );
    let mut rule = rule;
    rule["trigger"]["direction"] = json!("up");
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine.record_result(
        &claim.id,
        RecordResult::ClaimedElsewhere,
        &host.view,
        1_100.0,
    );
    host.price(2_000.0, 42_000.0);
    let cooling = host.price(3_000.0, 42_400.0);
    assert_eq!(not_fired(&cooling), vec![NotFiredReason::CoolingDown]);
    assert!(events(&cooling)[0].feed);

    let mut host = Host::new(&[up_rule()], 1.0);
    host.engine.set_standing(Standing::Standby, false, 0.0);
    host.price(0.0, 42_000.0);
    let steps = host.price(1_000.0, 42_400.0);
    assert!(events(&steps).iter().all(|event| !event.feed));

    let mut host = Host::new(&[up_rule()], 1.0);
    host.engine.set_standing(Standing::Fallback, false, 0.0);
    host.price(0.0, 42_000.0);
    let first = host.price(1_000.0, 42_400.0);
    assert!(
        events(&first)[0].feed,
        "the first miss with no holder is shown"
    );
    host.price(2_000.0, 42_000.0);
    let second = host.price(3_000.0, 42_400.0);
    assert!(
        !events(&second)[0].feed,
        "then telemetry until the standing changes"
    );
}

#[test]
fn the_row_that_ends_a_stall_reports_it_to_telemetry_only() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let steps = host.price(20_000.0, 42_000.0);
    let stalls: Vec<_> = events(&steps)
        .into_iter()
        .filter(|event| event.kind == SpikeEventKind::PricesStalled)
        .collect();
    assert_eq!(stalls.len(), 1, "{steps:?}");
    assert!(
        !stalls[0].feed,
        "no \"not running\" in the feed as prices return"
    );
}

#[test]
fn a_move_that_aged_out_before_the_next_row_lets_that_row_fire() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine
        .record_result(&claim.id, RecordResult::Failed, &host.view, 1_100.0);
    // rows every 8 s keep the feed alive at 42,400 while the 42,000 low is still in the window
    for t in (9_000..=57_000).step_by(8_000) {
        assert!(records(&host.price(t as f64, 42_400.0)).is_empty());
    }
    // by 65 s the low has aged out, with no call in between: the row's own +300 is a new edge
    assert_eq!(records(&host.price(65_000.0, 42_700.0)).len(), 1);
}

#[test]
fn re_arming_a_rule_starts_its_window_over() {
    let mut rule = sams_rule();
    let mut host = Host::new(std::slice::from_ref(&rule), 1.0);
    host.price(0.0, 42_000.0);
    rule["armed"] = json!(false);
    host.engine.configure(
        std::slice::from_ref(&rule),
        &Firings::new(),
        &host.view,
        1_000.0,
    );
    rule["armed"] = json!(true);
    rule["armedAt"] = json!(ARMED_AT + 1.0);
    host.engine
        .configure(&[rule], &Firings::new(), &host.view, 100_000.0);
    // no rows were asked for while it was disarmed: a fresh first-price wait, not a stall
    assert!(host.engine.tick(&host.view, 100_001.0).is_empty());
    assert_eq!(
        host.engine.next_wake(),
        Some(100_000.0 + FIRST_PRICE_WAIT_MS)
    );
}

#[test]
fn an_unanswered_cancel_says_the_order_may_still_work() {
    let rule = rule_with(
        json!([{ "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let (mut host, id, _) = fired_host(rule, 1.0);
    host.placed(id, 0.5);
    host.engine.tick(&host.view, 61_000.0);
    let steps = host.engine.tick(&host.view, 91_000.0);
    assert_eq!(
        events(&steps)[0].message.key,
        "trade.spike-trigger-cancel-unknown"
    );
}

#[test]
fn an_open_runs_only_where_the_rules_auto_sl_is_maintained() {
    // the holder maintains Auto SL under another label: the open is skipped, the closes run
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.view.auto_stop_labels = vec!["Main (2)".into()];
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (close, _) = one_send(&host.land(&claim.id));
    let (reduce, _) = one_send(&host.placed(close, 0.5));
    host.view.positions[0].contracts = 0.5;
    host.engine.on_account(&host.view, 1_100.0);
    let steps = host.placed(reduce, 0.5);
    let skipped: Vec<_> = events(&steps)
        .into_iter()
        .filter_map(|event| event.skip)
        .collect();
    assert_eq!(skipped, vec![super::plan::PlanSkip::NoAutoStop]);
    assert!(sends(&steps).is_empty());
}

#[test]
fn a_spot_symbol_is_refused_at_configure() {
    let mut view = btc_view(1.0);
    view.markets[0].is_spot = Some(true);
    let mut engine = SpikeEngine::new("web-1", "Main", Some("key-main"));
    let steps = engine.configure(&[sams_rule()], &Firings::new(), &view, 0.0);
    assert_eq!(kinds(&steps), vec![SpikeEventKind::RuleRefused]);
    assert!(engine.watched_symbols().is_empty());
}

#[test]
fn settings_that_moved_at_the_claim_spend_nothing_and_claim_again() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let steps =
        host.engine
            .record_result(&claim.id, RecordResult::SettingsMoved, &host.view, 1_100.0);
    assert!(sends(&steps).is_empty() && records(&steps).is_empty());
    // the re-read lands: the same crossing is claimed once more
    let steps = host
        .engine
        .set_settings_current(true, 1, &host.view, 1_500.0);
    let again = records(&steps);
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].crossing, claim.crossing);
    assert_ne!(again[0].id, claim.id);
    // and the rule was never spent: the second claim lands and fires
    let steps = host.land(&again[0].id);
    assert_eq!(kinds(&steps)[0], SpikeEventKind::Fired);

    // no re-read in time: reported, and nothing fires
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine
        .record_result(&claim.id, RecordResult::SettingsMoved, &host.view, 1_100.0);
    let steps = host.engine.tick(&host.view, 1_100.0 + SETTINGS_WAIT_MS);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::StaleSettings]);
}

#[test]
fn a_lost_trade_provenance_starts_the_window_over() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    host.price(1_000.0, 42_200.0);
    host.engine.reset_symbol("BTCUSDT", 1_500.0);
    // 42,400 is measured from the first trade after the reset, not from 42,000
    host.price(2_000.0, 42_250.0);
    assert!(records(&host.price(3_000.0, 42_400.0)).is_empty());
    assert_eq!(records(&host.price(4_000.0, 42_600.0)).len(), 1);
}

#[test]
fn a_market_order_without_a_proven_fill_is_unknown() {
    let (mut host, id, _) = fired_host(sams_rule(), 1.0);
    let steps = host.resolve(
        id,
        ActionResult::Placed {
            order_ids: vec!["o".into()],
            sent: 0.5,
            filled: None,
        },
    );
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Unknown, SpikeEventKind::Stopped]
    );
    assert!(sends(&steps).is_empty());
}

#[test]
fn a_chase_stop_names_its_job() {
    let mut rule = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "chase" } }]),
        json!({ "mode": "once" }),
    );
    let (mut host, id, _) = fired_host(rule.clone(), 1.0);
    host.resolve(
        id,
        ActionResult::ChaseStarted {
            sent: Some(0.5),
            job: "job-7".into(),
        },
    );
    rule["armed"] = json!(false);
    let steps = host
        .engine
        .configure(&[rule], &Firings::new(), &host.view, 2_000.0);
    let target = steps
        .iter()
        .find_map(|step| match step {
            Step::Cancel { target, .. } => Some(target.clone()),
            _ => None,
        })
        .expect("cancel");
    assert_eq!(
        target,
        CancelTarget::Chase {
            action: id,
            job: "job-7".into()
        }
    );
}

#[test]
fn a_claim_out_when_the_lease_was_lost_stops_when_it_lands_even_after_the_lease_returns() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine.set_standing(Standing::Standby, false, 1_100.0);
    host.engine.set_standing(Standing::Holder, true, 1_200.0);
    host.now = 1_300.0;
    let steps = host.land(&claim.id);
    assert!(sends(&steps).is_empty(), "{steps:?}");
    assert_eq!(stop_reasons(&steps), vec![StopReason::LostLease]);
}

#[test]
fn a_parked_action_is_checked_again_when_it_goes() {
    for (second, change) in [
        (
            json!({ "kind": "reduceOnly", "side": "sell", "size": 0.1, "execution": { "style": "limit" } }),
            "lock",
        ),
        (
            json!({ "kind": "open", "side": "buy", "size": 0.1, "execution": { "style": "limit" } }),
            "autoStop",
        ),
    ] {
        let rule = rule_with(
            json!([
                { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } },
                second
            ]),
            json!({ "mode": "once" }),
        );
        let (mut host, close, _) = fired_host(rule, 1.0);
        assert!(sends(&host.placed(close, 0.5)).is_empty(), "{change}");
        if change == "lock" {
            host.view.locked = vec![super::plan::LockedLeg {
                symbol: "BTCUSDT".into(),
                side: PositionSide::Long,
            }];
        } else {
            host.view.auto_stop_labels.clear();
        }
        host.view.positions[0].contracts = 0.5;
        let steps = host.engine.on_account(&host.view, 1_200.0);
        assert!(sends(&steps).is_empty(), "{change}: {steps:?}");
        assert_eq!(
            kinds(&steps),
            vec![SpikeEventKind::Skipped, SpikeEventKind::Done]
        );
    }
}

#[test]
fn a_second_settings_move_gives_the_crossing_up() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine
        .record_result(&claim.id, RecordResult::SettingsMoved, &host.view, 1_100.0);
    let again = records(
        &host
            .engine
            .set_settings_current(true, 1, &host.view, 1_200.0),
    )
    .remove(0);
    let steps =
        host.engine
            .record_result(&again.id, RecordResult::SettingsMoved, &host.view, 1_300.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::StaleSettings]);
    assert!(
        records(
            &host
                .engine
                .set_settings_current(true, 2, &host.view, 1_400.0)
        )
        .is_empty()
    );
}

#[test]
fn moving_a_rule_to_another_label_stops_its_firing() {
    let mut rule = sams_rule();
    let (mut host, close, _) = fired_host(rule.clone(), 1.0);
    rule["account"] = json!("Main (2)");
    rule["updatedAt"] = json!(ARMED_AT + 1.0);
    let steps = host
        .engine
        .configure(&[rule], &Firings::new(), &host.view, 1_500.0);
    assert_eq!(stop_reasons(&steps), vec![StopReason::RuleChanged]);
    assert!(sends(&host.placed(close, 0.5)).is_empty());
}

#[test]
fn a_lapsed_position_wait_moves_on_from_a_ticker_row() {
    let rule = rule_with(
        json!([
            { "kind": "reduceOnly", "side": "sell", "size": 0.1, "execution": { "style": "market" } },
            { "kind": "reduceOnly", "side": "sell", "size": 0.1, "execution": { "style": "limit" } }
        ]),
        json!({ "mode": "once" }),
    );
    let (mut host, first, _) = fired_host(rule, 1.0);
    assert!(sends(&host.placed(first, 0.1)).is_empty());
    // the view never shows it; the first call after the wait is a ticker row, not a tick
    let steps = host.price(1_000.0 + POSITION_WAIT_MS + 1.0, 42_400.0);
    let (_, action) = one_send(&steps);
    assert!(matches!(action.execution(), PlannedExecution::Limit { .. }));
}

#[test]
fn a_market_order_that_ends_short_at_placement_is_partial() {
    let (mut host, id, _) = fired_host(sams_rule(), 1.0);
    let steps = host.resolve(
        id,
        ActionResult::Ended {
            filled: 0.2,
            reason: None,
            unprotected: None,
        },
    );
    assert_eq!(kinds(&steps)[0], SpikeEventKind::Partial);
}

#[test]
fn a_limit_that_ends_before_its_placement_is_reported_is_partial() {
    let rule = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let (mut host, id, _) = fired_host(rule, 1.0);
    let steps = host.resolve(
        id,
        ActionResult::Ended {
            filled: 0.2,
            reason: None,
            unprotected: None,
        },
    );
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Partial, SpikeEventKind::Done]
    );
}

#[test]
fn a_refused_cancel_says_the_order_may_still_work() {
    let rule = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let (mut host, id, _) = fired_host(rule, 1.0);
    host.placed(id, 0.5);
    host.engine.tick(&host.view, 61_000.0);
    let steps = host.resolve(
        id,
        ActionResult::Refused {
            reason: "no".into(),
        },
    );
    assert_eq!(
        events(&steps)[0].message.key,
        "trade.spike-trigger-cancel-unknown"
    );
}

#[test]
fn the_planner_refuses_spot_when_markets_arrive_after_configure() {
    let mut engine = SpikeEngine::new("web-1", "Main", Some("key-main"));
    engine.set_settings_current(true, 0, &AccountView::default(), 0.0);
    engine.set_standing(Standing::Holder, false, 0.0);
    // no markets yet: the rule is taken
    assert!(
        engine
            .configure(
                &[sams_rule()],
                &Firings::new(),
                &AccountView::default(),
                0.0
            )
            .is_empty()
    );
    let mut view = btc_view(1.0);
    view.markets[0].is_spot = Some(true);
    engine.observe("BTCUSDT", Some(42_000.0), &view, 0.0);
    let claim = records(&engine.observe("BTCUSDT", Some(42_400.0), &view, 1_000.0)).remove(0);
    let steps = engine.record_result(&claim.id, RecordResult::Landed, &view, 1_100.0);
    assert!(sends(&steps).is_empty(), "{steps:?}");
    assert!(
        events(&steps)
            .iter()
            .any(|event| event.skip == Some(super::plan::PlanSkip::Spot))
    );
}

#[test]
fn a_held_crossing_dropped_by_a_lost_lease_is_recorded() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.engine.set_settings_current(false, 0, &host.view, 0.0);
    host.price(0.0, 42_000.0);
    host.price(1_000.0, 42_400.0);
    let steps = host.engine.set_standing(Standing::Standby, false, 1_500.0);
    let dropped = events(&steps);
    assert_eq!(dropped.len(), 1);
    assert!(!dropped[0].feed);
    assert_eq!(dropped[0].not_fired, Some(NotFiredReason::Standby));
}

#[test]
fn a_settings_move_waits_for_a_newer_revision_not_a_fresh_clock() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.engine.set_settings_current(true, 7, &host.view, 0.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    assert_eq!(claim.critical_revision, 7);
    host.engine
        .record_result(&claim.id, RecordResult::SettingsMoved, &host.view, 1_100.0);
    // the host's freshness clock still says current, at the same revision: no claim yet
    assert!(
        records(
            &host
                .engine
                .set_settings_current(true, 7, &host.view, 1_300.0)
        )
        .is_empty()
    );
    // the re-read lands with the newer revision
    let again = records(
        &host
            .engine
            .set_settings_current(true, 8, &host.view, 1_600.0),
    );
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].critical_revision, 8);
}

#[test]
fn a_settings_move_after_a_lost_lease_gives_the_crossing_up() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine.set_standing(Standing::Standby, false, 1_100.0);
    host.engine
        .record_result(&claim.id, RecordResult::SettingsMoved, &host.view, 1_200.0);
    host.engine.set_standing(Standing::Holder, true, 1_300.0);
    assert!(
        records(
            &host
                .engine
                .set_settings_current(true, 1, &host.view, 3_400.0)
        )
        .is_empty()
    );
}

#[test]
fn stale_settings_after_a_lapsed_wait_still_leave_a_wake() {
    let rule = rule_with(
        json!([
            { "kind": "reduceOnly", "side": "sell", "size": 0.1, "execution": { "style": "market" } },
            { "kind": "reduceOnly", "side": "sell", "size": 0.1, "execution": { "style": "limit" } }
        ]),
        json!({ "mode": "once" }),
    );
    let (mut host, first, _) = fired_host(rule, 1.0);
    host.placed(first, 0.1);
    host.engine
        .set_settings_current(false, 0, &host.view, 7_000.0);
    assert!(host.engine.busy());
    let wake = host.engine.next_wake().expect("a wake while busy");
    // the settings pause ends the firing at its deadline instead of a stale send later
    let steps = host.engine.tick(&host.view, wake);
    assert!(sends(&steps).is_empty(), "{steps:?}");
    assert!(stop_reasons(&steps).contains(&StopReason::StaleSettings));
}

#[test]
fn removing_a_rule_mid_firing_stops_it_and_cancels_its_limit() {
    let rule = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let (mut host, id, _) = fired_host(rule, 1.0);
    host.placed(id, 0.5);
    let steps = host
        .engine
        .configure(&[], &Firings::new(), &host.view, 2_000.0);
    assert_eq!(stop_reasons(&steps), vec![StopReason::RuleRemoved]);
    assert_eq!(cancels(&steps), vec![(id, vec![format!("o{id}")])]);
    assert!(host.engine.busy(), "kept until its cancel is answered");
    host.resolve(
        id,
        ActionResult::Ended {
            filled: 0.0,
            reason: None,
            unprotected: None,
        },
    );
    assert!(!host.engine.busy());
}

#[test]
fn an_unknown_cancel_says_the_order_may_still_work() {
    let rule = rule_with(
        json!([{ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    );
    let (mut host, id, _) = fired_host(rule, 1.0);
    host.placed(id, 0.5);
    host.engine.tick(&host.view, 61_000.0);
    let steps = host.resolve(id, ActionResult::Unknown { reason: None });
    assert_eq!(
        events(&steps)[0].message.key,
        "trade.spike-trigger-cancel-unknown"
    );
}

#[test]
fn a_hedged_close_any_with_one_leg_locked_says_so() {
    let rule = rule_with(
        json!([{ "kind": "close", "percent": 100, "side": "any", "execution": { "style": "market" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.view = hedged_view();
    host.view.locked = vec![super::plan::LockedLeg {
        symbol: "BTCUSDT".into(),
        side: PositionSide::Short,
    }];
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let steps = host.land(&claim.id);
    assert!(
        events(&steps)
            .iter()
            .any(|event| event.skip == Some(super::plan::PlanSkip::Locked))
    );
    let (_, action) = one_send(&steps);
    assert!(matches!(
        action,
        SpikeAction::Close {
            position_side: PositionSide::Long,
            ..
        }
    ));
}

#[test]
fn a_leaderless_miss_reaches_the_feed_once_per_standing() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.engine.set_standing(Standing::Off, false, 0.0);
    host.price(0.0, 42_000.0);
    assert!(events(&host.price(1_000.0, 42_400.0))[0].feed);
    host.price(2_000.0, 42_000.0);
    assert!(!events(&host.price(3_000.0, 42_400.0))[0].feed);
    // a new standing resets it
    host.engine.set_standing(Standing::Fallback, false, 3_500.0);
    host.price(4_000.0, 42_000.0);
    assert!(events(&host.price(5_000.0, 42_400.0))[0].feed);
}

#[test]
fn a_percent_rule_says_percent() {
    let mut rule = up_rule();
    rule["trigger"]["threshold"] = json!({ "kind": "percent", "value": 0.5 });
    let mut host = Host::new(&[rule], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_300.0)).remove(0);
    let fired = host.land(&claim.id);
    let message = &events(&fired)[0].message;
    assert_eq!(message.key, "trade.spike-trigger-fired-percent");
    assert!(message.to_string().contains("0.71%"), "{message}");
}

#[test]
fn waking_at_next_wake_meets_a_fractional_stall() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.price(61_657.380_667_243_8, 42_000.0);
    let wake = host.engine.next_wake().unwrap();
    assert_eq!(
        kinds(&host.engine.tick(&host.view, wake)),
        vec![SpikeEventKind::PricesStalled]
    );
}

#[test]
fn a_hedged_close_sizes_its_second_leg_when_it_goes() {
    let rule = rule_with(
        json!([{ "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } }]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.view = hedged_view();
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (long, action) = one_send(&host.land(&claim.id));
    assert_eq!(side_size(&action), sell(1.0));
    // the short shrank to 0.5 while the long leg was out
    host.view.positions[1].contracts = 0.5;
    let (_, action) = one_send(&host.placed(long, 1.0));
    assert_eq!(side_size(&action), (OrderSide::Buy, 0.25));
}

#[test]
fn an_older_settings_move_never_releases_a_newer_latch() {
    let mut second = up_rule();
    second["id"] = json!("r2");
    let mut host = Host::new(&[up_rule(), second], 1.0);
    host.engine.set_settings_current(true, 5, &host.view, 0.0);
    host.price(0.0, 42_000.0);
    let claims = records(&host.price(1_000.0, 42_400.0));
    assert_eq!(claims.len(), 2);
    host.engine.record_result(
        &claims[1].id,
        RecordResult::SettingsMoved,
        &host.view,
        1_100.0,
    );
    host.engine.record_result(
        &claims[0].id,
        RecordResult::SettingsMoved,
        &host.view,
        1_200.0,
    );
    // both moved at revision 5: still stale at 5, current again at 6
    assert!(
        records(
            &host
                .engine
                .set_settings_current(true, 5, &host.view, 1_300.0)
        )
        .is_empty()
    );
    assert_eq!(
        records(
            &host
                .engine
                .set_settings_current(true, 6, &host.view, 1_400.0)
        )
        .len(),
        2
    );

    // a latch at 6 is not released by an answer for a claim made at 5
    let mut host = Host::new(&[up_rule()], 1.0);
    host.engine.set_settings_current(true, 6, &host.view, 0.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine
        .record_result(&claim.id, RecordResult::SettingsMoved, &host.view, 1_100.0);
    assert!(
        records(
            &host
                .engine
                .set_settings_current(true, 6, &host.view, 1_200.0)
        )
        .is_empty()
    );
}

#[test]
fn a_newer_crossing_while_one_is_held_records_the_first() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.engine.set_settings_current(false, 0, &host.view, 0.0);
    host.price(0.0, 42_000.0);
    host.price(1_000.0, 42_400.0);
    host.price(1_500.0, 42_000.0);
    let steps = host.price(2_000.0, 42_400.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::StaleSettings]);
    assert!(!events(&steps)[0].feed);
}

#[test]
fn a_held_crossing_of_a_rule_spent_meanwhile_is_recorded() {
    let rule = up_rule();
    let mut host = Host::new(std::slice::from_ref(&rule), 1.0);
    host.engine.set_settings_current(false, 0, &host.view, 0.0);
    host.price(0.0, 42_000.0);
    host.price(1_000.0, 42_400.0);
    let mut firings = Firings::new();
    firings.insert(
        "r1".into(),
        vec![StoredFiring {
            id: "web-2:Main:r1:1:1".into(),
            armed_at: ARMED_AT,
            fired_at: None,
            host: None,
        }],
    );
    host.engine
        .configure(&[rule], &firings, &host.view, 1_200.0);
    let steps = host
        .engine
        .set_settings_current(true, 1, &host.view, 1_300.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::ClaimedElsewhere]);
    assert!(records(&steps).is_empty());
}

#[test]
fn a_held_rule_reports_to_the_feed_only_on_the_holder() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine
        .record_result(&claim.id, RecordResult::RuleChanged, &host.view, 1_100.0);
    host.engine.set_standing(Standing::Standby, false, 1_200.0);
    host.price(2_000.0, 42_000.0);
    let steps = host.price(3_000.0, 42_400.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::Standby]);
    assert!(!events(&steps)[0].feed);
}

#[test]
fn an_engine_with_no_key_does_not_ask_for_a_save() {
    let mut engine = SpikeEngine::new("web-1", "Main", None);
    assert!(
        engine
            .configure(&[sams_rule()], &Firings::new(), &btc_view(1.0), 0.0)
            .is_empty()
    );
}

#[test]
fn a_stall_due_when_the_lease_arrives_is_reported() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    host.engine.set_standing(Standing::Standby, false, 0.0);
    host.price(0.0, 42_000.0);
    let steps = host.engine.set_standing(Standing::Holder, false, 20_000.0);
    assert_eq!(kinds(&steps), vec![SpikeEventKind::PricesStalled]);
}

#[test]
fn a_held_crossing_never_fires_after_prices_were_lost() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.engine.set_settings_current(false, 0, &host.view, 0.0);
    host.price(0.0, 42_000.0);
    host.price(1_000.0, 42_400.0);
    let steps = host.engine.reset_symbol("BTCUSDT", 1_500.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::PricesLost]);
    assert!(events(&steps)[0].feed);
    let steps = host
        .engine
        .set_settings_current(true, 1, &host.view, 2_000.0);
    assert!(steps.is_empty(), "{steps:?}");
}

#[test]
fn a_claim_out_when_prices_were_lost_is_not_claimed_again() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.engine.set_settings_current(true, 7, &host.view, 0.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine.reset_symbol("BTCUSDT", 1_100.0);
    let steps =
        host.engine
            .record_result(&claim.id, RecordResult::SettingsMoved, &host.view, 1_200.0);
    assert_eq!(not_fired(&steps), vec![NotFiredReason::PricesLost]);
    let steps = host
        .engine
        .set_settings_current(true, 8, &host.view, 1_300.0);
    assert!(steps.is_empty(), "{steps:?}");
    // nothing was spent: a spike measured after the break fires
    host.price(2_000.0, 42_400.0);
    assert_eq!(records(&host.price(3_000.0, 42_800.0)).len(), 1);
}

#[test]
fn a_claim_that_lands_after_prices_were_lost_sends_nothing() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine.reset_symbol("BTCUSDT", 1_100.0);
    let steps = host.land(&claim.id);
    assert!(sends(&steps).is_empty());
    assert_eq!(stop_reasons(&steps), vec![StopReason::PricesLost]);
    assert!(!host.engine.busy());
}

fn partly_sent(steps: &[Step]) -> Vec<String> {
    events(steps)
        .into_iter()
        .filter(|event| event.kind == SpikeEventKind::PartlySent)
        .map(|event| event.message.text.clone())
        .collect()
}

fn market_step(kind: &str, side: &str, size: f64) -> Value {
    json!({ "kind": kind, "side": side, "size": size, "execution": { "style": "market" } })
}

#[test]
fn prices_lost_mid_firing_withhold_the_opening_and_still_reduce() {
    let (mut host, close, _) = fired_host(up_rule(), 1.0);
    assert!(host.engine.reset_symbol("BTCUSDT", 1_500.0).is_empty());
    // the reduce-only comes before the opening, so it goes in full
    let (reduce, action) = one_send(&host.placed(close, 0.5));
    assert!(matches!(action, SpikeAction::ReduceOnly { .. }));
    assert_eq!(side_size(&action), sell(0.5));
    let steps = host.placed(reduce, 0.5);
    assert!(sends(&steps).is_empty());
    assert_eq!(
        partly_sent(&steps),
        vec![
            "Live prices for BTCUSDT were interrupted while a spike rule was running. Sent: close 50%, reduce-only sell 0.5. Not sent: buy 0.5"
        ]
    );
    let done = events(&steps)
        .into_iter()
        .find(|event| event.kind == SpikeEventKind::Done)
        .unwrap();
    assert!(!done.feed, "one visible notice, not two");
    assert!(!host.engine.busy());
}

#[test]
fn prices_lost_mid_firing_never_reduce_for_an_opening_that_did_not_go() {
    let rule = |first: Value| {
        let mut rule = rule_with(
            json!([
                first,
                market_step("open", "buy", 0.3),
                market_step("reduceOnly", "sell", 0.6)
            ]),
            json!({ "mode": "once" }),
        );
        rule["trigger"]["direction"] = json!("up");
        rule
    };
    // nothing opened: the position the trader already had is left alone
    let (mut host, first, _) = fired_host(rule(market_step("reduceOnly", "sell", 0.1)), 1.0);
    host.engine.reset_symbol("BTCUSDT", 1_500.0);
    let steps = host.placed(first, 0.1);
    assert!(sends(&steps).is_empty());
    assert_eq!(
        partly_sent(&steps),
        vec![
            "Live prices for BTCUSDT were interrupted while a spike rule was running. Sent: reduce-only sell 0.1. Not sent: buy 0.3, reduce-only sell 0.6"
        ]
    );

    // one opening went out and filled 0.2 of 0.3: only that is reduced
    let (mut host, first, _) = fired_host(rule(market_step("open", "buy", 0.3)), 1.0);
    host.engine.reset_symbol("BTCUSDT", 1_500.0);
    let (reduce, action) = one_send(&host.resolve(
        first,
        ActionResult::Placed {
            order_ids: vec!["o1".into()],
            sent: 0.3,
            filled: Some(0.2),
        },
    ));
    assert_eq!(side_size(&action), sell(0.2));
    assert_eq!(
        partly_sent(&host.placed(reduce, 0.2)),
        vec![
            "Live prices for BTCUSDT were interrupted while a spike rule was running. Sent: buy 0.3, part of reduce-only sell 0.6. Not sent: buy 0.3"
        ]
    );
}

#[test]
fn a_close_after_a_withheld_opening_is_sized_from_the_position_held() {
    let close = json!({ "kind": "close", "percent": 100, "side": "long", "execution": { "style": "market" } });
    let rule = rule_with(
        json!([
            market_step("reduceOnly", "sell", 0.1),
            market_step("open", "buy", 0.5),
            close
        ]),
        json!({ "mode": "once" }),
    );
    let (mut host, first, _) = fired_host(rule.clone(), 1.0);
    host.engine.reset_symbol("BTCUSDT", 1_500.0);
    assert!(sends(&host.placed(first, 0.1)).is_empty());
    host.view = btc_view(0.9);
    let (_, action) = one_send(&host.engine.on_account(&host.view, 1_600.0));
    assert_eq!(side_size(&action), sell(0.9));

    // flat, and nothing opened: nothing is sent
    let (mut host, first, _) = fired_host(rule, 0.0);
    host.engine.reset_symbol("BTCUSDT", 1_500.0);
    let refused = ActionResult::Refused {
        reason: "no position".into(),
    };
    let steps = host.resolve(first, refused);
    assert!(sends(&steps).is_empty());
    assert_eq!(partly_sent(&steps).len(), 1);
    assert!(!host.engine.busy());
}

#[test]
fn an_unknown_order_when_prices_were_lost_is_never_resent_or_called_unsent() {
    let (mut host, close, _) = fired_host(up_rule(), 1.0);
    host.engine.reset_symbol("BTCUSDT", 1_500.0);
    let steps = host.resolve(close, ActionResult::Unknown { reason: None });
    assert!(sends(&steps).is_empty());
    assert_eq!(stop_reasons(&steps), vec![StopReason::Unconfirmed]);
    assert_eq!(
        partly_sent(&steps),
        vec![
            "Live prices for BTCUSDT were interrupted while a spike rule was running. Sent: nothing. Not confirmed: close 50%. Not sent: reduce-only sell 0.5, buy 0.5"
        ]
    );
    assert!(!host.engine.busy());
}

#[test]
fn a_firing_with_no_opening_left_runs_on_when_prices_are_lost() {
    let limit = json!({ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "limit" } });
    let rule = rule_with(
        json!([limit, market_step("reduceOnly", "sell", 0.1)]),
        json!({ "mode": "once" }),
    );
    let (mut host, id, _) = fired_host(rule, 1.0);
    host.engine.reset_symbol("BTCUSDT", 1_500.0);
    host.now = 1_600.0;
    let steps = host.placed(id, 0.5);
    let (reduce, action) = one_send(&steps);
    assert_eq!(side_size(&action), sell(0.1));
    assert!(cancels(&steps).is_empty());
    assert!(partly_sent(&host.placed(reduce, 0.1)).is_empty());
    let steps = host.engine.tick(&host.view, 61_600.0);
    assert_eq!(cancels(&steps).len(), 1, "cancelled at its own deadline");
}

#[test]
fn a_mexc_position_that_has_not_moved_does_not_size_the_next_close() {
    let half = json!({ "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } });
    let mut rule = rule_with(json!([half, half]), json!({ "mode": "once" }));
    rule["symbol"] = json!("DOGE_USDT");
    rule["trigger"]["threshold"]["value"] = json!(0.01);
    let view = AccountView {
        venue: "mexc".into(),
        markets: vec![market("DOGE_USDT", 100.0, 0.00001, Some(100.0))],
        positions: vec![position("DOGE_USDT", PositionSide::Long, 9_000.0)],
        ..Default::default()
    };
    let mut engine = SpikeEngine::new("web-1", "Main", Some("key-main"));
    engine.set_settings_current(true, 0, &view, 0.0);
    engine.set_standing(Standing::Holder, false, 0.0);
    engine.configure(&[rule], &Firings::new(), &view, 0.0);
    let mut host = Host {
        engine,
        view,
        now: 1_000.0,
    };
    host.engine.observe("DOGE_USDT", Some(0.2), &host.view, 0.0);
    let claim = records(
        &host
            .engine
            .observe("DOGE_USDT", Some(0.22), &host.view, 1_000.0),
    )
    .remove(0);
    let (close, action) = one_send(&host.land(&claim.id));
    assert_eq!(side_size(&action), sell(45.0));
    // the view still shows 90 contracts (9,000 DOGE): 45 lots away, not within half a lot
    assert!(sends(&host.placed(close, 45.0)).is_empty());
    host.view.positions[0] = position("DOGE_USDT", PositionSide::Long, 4_500.0);
    let (_, action) = one_send(&host.engine.on_account(&host.view, 1_100.0));
    assert_eq!(side_size(&action), sell(23.0));
}

#[test]
fn an_older_settings_revision_never_releases_the_latch() {
    let mut host = Host::new(&[up_rule()], 1.0);
    host.engine.set_settings_current(true, 7, &host.view, 0.0);
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    host.engine
        .record_result(&claim.id, RecordResult::SettingsMoved, &host.view, 1_100.0);
    for (revision, claims) in [(6, 0), (7, 0), (8, 1)] {
        let steps = host
            .engine
            .set_settings_current(true, revision, &host.view, 1_200.0);
        assert_eq!(records(&steps).len(), claims, "revision {revision}");
    }
}

#[test]
fn a_move_of_exactly_the_threshold_fires_and_one_tick_less_does_not() {
    // (kind, threshold, from, to, fires); the first of each pair is under the threshold in floats
    for (kind, value, from, to, fires) in [
        ("absolute", 0.3, 3.0, 3.3, true),
        ("absolute", 0.3, 3.0, 3.299_999, false),
        ("absolute", 0.3, 3.3, 3.0, true),
        ("absolute", 0.3, 64_000.1, 64_000.4, true),
        ("absolute", 0.3, 64_000.1, 64_000.399_999, false),
        ("percent", 10.0, 3.0, 3.3, true),
        ("percent", 10.0, 3.0, 3.299_999, false),
    ] {
        let mut rule = sams_rule();
        rule["trigger"]["threshold"] = json!({ "kind": kind, "value": value });
        let mut host = Host::new(&[rule], 1.0);
        host.price(0.0, from);
        assert_eq!(
            records(&host.price(1_000.0, to)).len(),
            usize::from(fires),
            "{kind} {value}: {from} to {to}"
        );
    }
}

#[test]
fn a_claim_timeout_does_not_say_the_firing_went_unrecorded() {
    // the claim times out here but lands on the server, which spends the rule with nothing sent
    let mut host = Host::new(&[up_rule()], 1.0);
    host.price(0.0, 42_000.0);
    host.price(1_000.0, 42_400.0);
    let steps = host.engine.tick(&host.view, 1_000.0 + CLAIM_TIMEOUT_MS);
    assert_eq!(kinds(&steps), vec![SpikeEventKind::RecordFailed]);
    assert_eq!(
        events(&steps)[0].message.text,
        "A spike rule crossed, but we couldn't confirm the trigger was recorded. It may count as used, and no order was sent"
    );
    // the next spike is refused for that same claim of ours: no other device is named
    host.price(6_500.0, 42_000.0);
    let claim = records(&host.price(7_000.0, 42_400.0)).remove(0);
    let steps = host.engine.record_result(
        &claim.id,
        RecordResult::ClaimedElsewhere,
        &host.view,
        7_100.0,
    );
    assert_eq!(
        events(&steps)[0].message.text,
        "BTCUSDT crossed a spike rule, but this device did not act (the trigger was already claimed, and no order is confirmed)"
    );
}

#[test]
fn a_new_lease_holder_does_not_say_another_device_acted() {
    // the old holder's claim lands after it lost the lease, so it sends nothing
    let mut old = Host::new(&[up_rule()], 1.0);
    old.price(0.0, 42_000.0);
    let claim = records(&old.price(1_000.0, 42_400.0)).remove(0);
    old.engine.set_standing(Standing::Standby, false, 1_100.0);
    assert!(sends(&old.land(&claim.id)).is_empty());

    let mut new = Host::new(&[up_rule()], 1.0);
    new.engine.set_standing(Standing::Holder, true, 0.0);
    new.price(3_000.0, 42_000.0);
    let claim = records(&new.price(4_000.0, 42_400.0)).remove(0);
    let steps = new.engine.record_result(
        &claim.id,
        RecordResult::ClaimedElsewhere,
        &new.view,
        4_100.0,
    );
    let event = events(&steps)[0];
    assert!(event.feed);
    assert_eq!(
        event.message.text,
        "BTCUSDT crossed a spike rule, but this device did not act (the trigger was already claimed, and no order is confirmed)"
    );
}

fn limit_rule() -> Value {
    rule_with(
        json!([{ "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit" } }]),
        json!({ "mode": "once" }),
    )
}

/// A 0.5 buy limit of one firing, its time up and its cancel asked for.
fn cancelling_limit() -> (Host, u64) {
    let mut host = Host::new(&[limit_rule()], 0.0);
    host.price(0.0, 42_400.0);
    let claim = records(&host.price(1_000.0, 42_000.0)).remove(0);
    let (limit, _) = one_send(&host.land(&claim.id));
    host.placed(limit, 0.5);
    let steps = host.engine.tick(&host.view, 61_000.0);
    assert_eq!(cancels(&steps), vec![(limit, vec![format!("o{limit}")])]);
    (host, limit)
}

fn message_of(steps: &[Step], kind: SpikeEventKind) -> crate::host::messages::RuntimeMessage {
    steps
        .iter()
        .find_map(|step| match step {
            Step::Event(event) if event.kind == kind => Some(event.message.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no {kind:?} in {steps:?}"))
}

#[test]
fn a_limit_kept_for_its_stop_is_reported_and_ends_the_firing() {
    let (mut host, limit) = cancelling_limit();
    let steps = host.resolve(
        limit,
        ActionResult::Kept {
            filled: 0.2,
            reason: Some("Stop price is too close".into()),
        },
    );
    assert_eq!(
        kinds(&steps),
        vec![SpikeEventKind::Kept, SpikeEventKind::Done]
    );
    let message = message_of(&steps, SpikeEventKind::Kept);
    assert_eq!(message.key, "trade.spike-trigger-kept");
    assert!(
        message.text.contains("filled 0.2 and stays open")
            && message.text.contains("Stop price is too close"),
        "{}",
        message.text
    );
    assert!(!host.engine.busy());
}

#[test]
fn a_fill_left_without_a_stop_is_reported_beside_the_partial() {
    let (mut host, limit) = cancelling_limit();
    let steps = host.resolve(
        limit,
        ActionResult::Ended {
            filled: 0.3,
            reason: None,
            unprotected: Some(0.1),
        },
    );
    assert_eq!(
        kinds(&steps),
        vec![
            SpikeEventKind::Partial,
            SpikeEventKind::Unprotected,
            SpikeEventKind::Done
        ]
    );
    let text = message_of(&steps, SpikeEventKind::Unprotected).text;
    assert!(
        text.contains("0.1 of") && text.contains("has no stop"),
        "{text}"
    );
}

fn unfinished(host: &Host) -> Unfinished {
    let mut rows = host.engine.unfinished();
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows.remove(0)
}

/// The page-closed notice's `sent`, `unconfirmed` and `unsent` lists, as the trader reads them.
fn closed_lists(host: &Host) -> [String; 3] {
    let message = unfinished(host).message.expect("a notice");
    assert_eq!(message.key, "trade.spike-trigger-page-closed");
    let params = serde_json::to_value(&message).unwrap()["params"].clone();
    ["sent", "unconfirmed", "unsent"].map(|name| params[name]["text"].as_str().unwrap().to_owned())
}

#[test]
fn a_page_closing_names_the_steps_not_sent_and_not_confirmed() {
    let mut host = Host::new(&[sams_rule()], 1.0);
    assert!(host.engine.unfinished().is_empty());
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let claiming = unfinished(&host);
    assert_eq!(
        (claiming.firing_id.as_str(), claiming.claimed),
        (claim.id.as_str(), false)
    );
    assert!(claiming.resting.is_empty());
    assert_eq!(
        closed_lists(&host),
        [
            "nothing",
            "nothing",
            "close 50%, reduce-only sell 0.5, buy 0.5"
        ]
    );
    host.land(&claim.id);
    assert!(unfinished(&host).claimed);
    assert_eq!(
        closed_lists(&host),
        ["nothing", "close 50%", "reduce-only sell 0.5, buy 0.5"]
    );
}

#[test]
fn a_page_closing_with_only_a_limit_resting_names_the_limit() {
    let mut host = Host::new(&[limit_rule()], 0.0);
    host.price(0.0, 42_400.0);
    let claim = records(&host.price(1_000.0, 42_000.0)).remove(0);
    let (limit, _) = one_send(&host.land(&claim.id));
    host.placed(limit, 0.5);
    let resting = |host: &Host| {
        let row = unfinished(host);
        assert_eq!(row.message, None, "every step went");
        row.resting[0].order_ids.clone()
    };
    assert_eq!(resting(&host), [format!("o{limit}")]);
    host.engine.tick(&host.view, 61_000.0);
    assert_eq!(
        resting(&host),
        [format!("o{limit}")],
        "a cancel may not land"
    );
    host.resolve(
        limit,
        ActionResult::Ended {
            filled: 0.0,
            reason: None,
            unprotected: None,
        },
    );
    assert!(host.engine.unfinished().is_empty());
}

#[test]
fn a_page_closing_after_a_stop_names_only_the_order_still_out() {
    let mut rule = rule_with(
        json!([
            { "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "limit" } },
            market_step("open", "buy", 0.3),
            market_step("reduceOnly", "sell", 0.1)
        ]),
        json!({ "mode": "once" }),
    );
    let (mut host, limit, _) = fired_host(rule.clone(), 1.0);
    let (market, _) = one_send(&host.placed(limit, 0.5));
    rule["armed"] = json!(false);
    let steps = disarm(&mut host, &rule, 2_000.0);
    assert_eq!(
        message_of(&steps, SpikeEventKind::Stopped).text,
        "Spike rule stopped after 1 of 3 actions (the rule was disarmed)"
    );
    let message = unfinished(&host).message.expect("the market order is out");
    assert_eq!(message.key, "trade.spike-trigger-page-closed-unconfirmed");
    assert_eq!(
        serde_json::to_value(&message).unwrap()["params"]["orders"]["text"],
        "market buy 0.3 BTCUSDT"
    );
    // answered, it has been reported like any other
    host.placed(market, 0.3);
    let left = unfinished(&host);
    assert_eq!(left.message, None);
    assert_eq!(left.resting[0].order_ids, [format!("o{limit}")]);
}

fn hedged_close_any() -> (Host, u64) {
    let rule = rule_with(
        json!([
            { "kind": "close", "percent": 100, "side": "any", "execution": { "style": "market" } },
            market_step("reduceOnly", "sell", 0.1)
        ]),
        json!({ "mode": "once" }),
    );
    let mut host = Host::new(&[rule], 0.0);
    host.view = hedged_view();
    host.price(0.0, 42_000.0);
    let claim = records(&host.price(1_000.0, 42_400.0)).remove(0);
    let (long, _) = one_send(&host.land(&claim.id));
    (host, long)
}

#[test]
fn a_page_closing_between_the_legs_of_a_hedged_close_says_which_part_went() {
    let (mut host, long) = hedged_close_any();
    assert_eq!(
        closed_lists(&host),
        [
            "nothing",
            "part of close 100%",
            "part of close 100%, reduce-only sell 0.1"
        ]
    );
    // the second leg waits for settings, with the first confirmed
    host.engine
        .set_settings_current(false, 1, &host.view, 1_000.0);
    assert!(sends(&host.placed(long, 2.0)).is_empty());
    assert_eq!(
        closed_lists(&host),
        [
            "part of close 100%",
            "nothing",
            "part of close 100%, reduce-only sell 0.1"
        ]
    );
    one_send(
        &host
            .engine
            .set_settings_current(true, 2, &host.view, 1_100.0),
    );
    assert_eq!(
        closed_lists(&host),
        [
            "part of close 100%",
            "part of close 100%",
            "reduce-only sell 0.1"
        ]
    );
}

#[test]
fn a_page_closing_after_prices_were_lost_names_the_withheld_and_trimmed_steps() {
    let rule = |first: Value| {
        let mut rule = rule_with(
            json!([
                first,
                market_step("open", "buy", 0.3),
                market_step("reduceOnly", "sell", 0.6),
                market_step("reduceOnly", "buy", 0.1)
            ]),
            json!({ "mode": "once" }),
        );
        rule["trigger"]["direction"] = json!("up");
        rule
    };
    // one opening filled 0.2: the second is withheld and the reduce-only sent for 0.2 of 0.6
    let (mut host, first, _) = fired_host(rule(market_step("open", "buy", 0.3)), 1.0);
    host.engine.reset_symbol("BTCUSDT", 1_500.0);
    let steps = host.resolve(
        first,
        ActionResult::Placed {
            order_ids: vec!["o1".into()],
            sent: 0.3,
            filled: Some(0.2),
        },
    );
    assert_eq!(side_size(&one_send(&steps).1), sell(0.2));
    assert_eq!(
        closed_lists(&host),
        [
            "buy 0.3",
            "part of reduce-only sell 0.6",
            "buy 0.3, part of reduce-only sell 0.6, reduce-only buy 0.1"
        ]
    );
    // nothing opened: the reduce-only written for it goes out not at all
    let (mut host, first, _) = fired_host(rule(market_step("reduceOnly", "sell", 0.1)), 1.0);
    host.engine.reset_symbol("BTCUSDT", 1_500.0);
    one_send(&host.placed(first, 0.1));
    assert_eq!(
        closed_lists(&host),
        [
            "reduce-only sell 0.1",
            "reduce-only buy 0.1",
            "buy 0.3, reduce-only sell 0.6"
        ]
    );
}

#[test]
fn a_kept_limit_stays_among_what_a_closing_page_leaves() {
    let (mut host, limit) = cancelling_limit();
    host.resolve(
        limit,
        ActionResult::Kept {
            filled: 0.2,
            reason: None,
        },
    );
    assert!(!host.engine.busy());
    let left = unfinished(&host);
    assert_eq!((left.claimed, &left.message), (true, &None));
    assert_eq!(left.resting.len(), 1);
    assert_eq!(left.resting[0].order_ids, [format!("o{limit}")]);
}

#[test]
fn a_fill_left_without_a_stop_is_reported_however_the_order_ended() {
    let ended = |unprotected| ActionResult::Ended {
        filled: 0.3,
        reason: None,
        unprotected: Some(unprotected),
    };
    let chase = json!({ "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "chase" } });
    for (size, expected) in [(0.1, 1), (0.0, 0)] {
        let count = |steps: &[Step]| {
            kinds(steps)
                .iter()
                .filter(|kind| **kind == SpikeEventKind::Unprotected)
                .count()
        };
        let (mut host, limit, _) = fired_host(limit_rule(), 0.0);
        assert_eq!(count(&host.resolve(limit, ended(size))), expected);
        let (mut host, limit) = cancelling_limit();
        assert_eq!(count(&host.resolve(limit, ended(size))), expected);
        let rule = rule_with(json!([chase]), json!({ "mode": "once" }));
        let (mut host, id, _) = fired_host(rule, 1.0);
        host.resolve(
            id,
            ActionResult::ChaseStarted {
                sent: None,
                job: "j".into(),
            },
        );
        assert_eq!(count(&host.resolve(id, ended(size))), expected);
    }
}

/// What the engine says, and sends, on a market whose orders count contracts.
fn contract_host(contract_size: f64, inverse: bool, actions: Value) -> (Host, Vec<Step>) {
    let mut host = Host::new(&[], 0.0);
    host.view.markets[0].contract_size = Some(contract_size);
    host.view.markets[0].is_inverse = Some(inverse);
    host.view.markets[0].precision.amount = 1.0;
    let mut rule = rule_with(actions, json!({ "mode": "once" }));
    rule["trigger"]["direction"] = json!("up");
    let view = host.view.clone();
    host.engine.configure(&[rule], &Firings::new(), &view, 0.0);
    let steps = host.ramp((0.0, 40_000.0), (10_000.0, 40_400.0));
    let steps = host.land(&records(&steps)[0].id);
    (host, steps)
}

#[test]
fn lines_read_in_coins_where_orders_count_contracts() {
    let (mut host, steps) = contract_host(
        1_000.0,
        false,
        json!([{ "kind": "open", "side": "buy", "size": 20_000, "execution": { "style": "market" } }]),
    );
    let (id, action) = sends(&steps)[0].clone();
    // the host still gets the size the venue takes
    assert_eq!(action.size(), 20.0);
    let steps = host.resolve(
        id,
        ActionResult::Placed {
            order_ids: vec!["o1".into()],
            sent: 15.0,
            filled: Some(3.0),
        },
    );
    assert_eq!(
        message_of(&steps, SpikeEventKind::SizedDown).text,
        "Spike rule: market buy 20000 BTCUSDT placed for 15000 instead of 20000"
    );
    assert_eq!(
        message_of(&steps, SpikeEventKind::Partial).text,
        "Spike rule: market buy 20000 BTCUSDT filled 3000 of 15000; the rest did not fill"
    );
}

#[test]
fn a_limits_lines_read_in_coins_to_its_end() {
    let (mut host, steps) = contract_host(
        1_000.0,
        false,
        json!([{ "kind": "open", "side": "buy", "size": 20_000, "execution": { "style": "limit", "restMs": 5_000 } }]),
    );
    let id = sends(&steps)[0].0;
    let steps = host.placed(id, 20.0);
    let resting = message_of(&steps, SpikeEventKind::Resting).text;
    assert!(resting.contains("buy 20000 BTCUSDT resting"), "{resting}");
    let steps = host.resolve(
        id,
        ActionResult::Ended {
            filled: 3.0,
            reason: None,
            unprotected: Some(2.0),
        },
    );
    let partial = message_of(&steps, SpikeEventKind::Partial).text;
    assert!(partial.contains("filled 3000,"), "{partial}");
    let unprotected = message_of(&steps, SpikeEventKind::Unprotected).text;
    assert!(
        unprotected.starts_with("Spike rule: 2000 of "),
        "{unprotected}"
    );
}

#[test]
fn an_inverse_orders_lines_are_valued_at_the_price_it_was_sized_at() {
    let (mut host, steps) = contract_host(
        100.0,
        true,
        json!([{ "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "market" } }]),
    );
    let (id, action) = sends(&steps)[0].clone();
    // about 200 contracts of 100 USD at a little over 40,000
    assert!((190.0..=210.0).contains(&action.size()), "{action:?}");
    let steps = host.placed(id, action.size());
    let line = serde_json::to_value(message_of(&steps, SpikeEventKind::Placed)).unwrap();
    let coins = line["params"]["order"]["params"]["size"].as_f64().unwrap();
    assert!((coins - 0.5).abs() < 0.002, "{coins}");
}
