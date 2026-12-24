//! A frame the page engine refuses may still have applied sections past its failing
//! one (TEAL-290). A setting the engine itself confirmed and holds must survive that,
//! as it survives a frame it accepts.
use crate::book::Book;
use crate::engine::{Command, Cx, Engine, Venue};
use crate::setting_holds::SettingKey;
use crate::wire::{FrameWriter, section};
use crate::{Response, SocketId, Store, TimerId};

struct Page;

impl Venue for Page {
    type Pending = ();
    fn start(&mut self, _: &mut Cx<'_, ()>) {}
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
    fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

fn frame(source: &Store, malformed_first: bool) -> Vec<u8> {
    let mut writer = FrameWriter::new(Vec::new(), 0.0);
    if malformed_first {
        writer.begin(section::TICKER_OBSERVATIONS);
        writer.u32(1);
        writer.end();
    }
    source.write(&source.account_snapshot(), &mut writer);
    writer.finish()
}

fn hold_hedged(engine: &mut Engine<Page>) {
    let mut cx = Cx {
        now: 0.,
        store: &mut engine.store,
        io: &mut engine.io,
    };
    cx.hold_setting(SettingKey::Hedged);
}

#[test]
fn a_refused_frame_keeps_a_held_setting_it_contradicts() {
    let mut engine = crate::test_support::seeded_engine(Page);
    engine.set_frame_fed().unwrap();
    let mut source = Store::default();
    source.set_markets(vec![crate::ingest::tests::market("BTCUSDT")]);
    source.set_hedged(true);
    engine
        .apply_frame(0., &frame(&source, false), true)
        .unwrap();
    assert!(engine.store().hedged());
    hold_hedged(&mut engine);
    // A stale STATUS behind a malformed section: refused, but STATUS still applied.
    source.set_hedged(false);
    assert!(
        engine
            .apply_frame(1., &frame(&source, true), false)
            .is_err()
    );
    assert!(engine.store().hedged(), "the held hedge flag stands");
    assert!(
        engine.io.core.setting_holds.held(&SettingKey::Hedged),
        "the hold is not released"
    );
}

#[test]
fn completeness_review_malformed_frames_need_a_new_position_table() {
    let mut engine = crate::test_support::seeded_engine(Page);
    engine.set_frame_fed().unwrap();
    let mut source = Store::default();
    source.set_markets(vec![crate::ingest::tests::market("BTCUSDT")]);
    source.set_positions(vec![]);
    source.set_loaded(|loaded| loaded.positions = true);
    source.reconcile_positions(true);
    let mut bad_markets = FrameWriter::new(Vec::new(), 0.);
    bad_markets.begin(section::MARKETS);
    bad_markets.u32(1);
    bad_markets.end();
    for malformed in [vec![0], bad_markets.finish()] {
        engine
            .apply_frame(0., &frame(&source, false), true)
            .unwrap();
        assert!(engine.store().positions_complete());
        assert!(engine.apply_frame(1., &malformed, false).is_err());
        assert!(!engine.store().positions_complete());
        let mut status = FrameWriter::new(Vec::new(), 2.);
        status.begin(section::STATUS);
        status.u32(
            crate::wire::loaded_flag::POSITIONS | crate::wire::loaded_flag::POSITIONS_COMPLETE,
        );
        status.u32(0);
        status.f64(0.);
        status.end();
        engine.apply_frame(2., &status.finish(), false).unwrap();
        assert!(!engine.store().positions_complete());
        engine
            .apply_frame(3., &frame(&source, false), true)
            .unwrap();
        assert!(engine.store().positions_complete());
    }
}

fn open_order(id: String) -> crate::model::Order {
    use crate::model::{Order, OrderSide, OrderStatus, OrderType};
    Order {
        id,
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 90.0,
        amount: 1.0,
        filled: 0.0,
        remaining: 1.0,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 1.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

#[test]
fn a_large_successful_snapshot_keeps_an_earlier_lost_order() {
    for count in [64, 65] {
        let mut engine = crate::test_support::seeded_engine(Page);
        engine.set_frame_fed().unwrap();
        let mut source = Store::default();
        source.set_markets(vec![crate::ingest::tests::market("BTCUSDT")]);
        source.set_orders(vec![open_order("omitted".into())]);
        engine
            .apply_frame(0., &frame(&source, false), true)
            .unwrap();
        source.set_orders(
            (0..count)
                .map(|i| open_order(format!("open-{i}")))
                .collect(),
        );
        engine
            .apply_frame(1., &frame(&source, false), true)
            .unwrap();
        assert!(engine.store().lost_order("omitted").is_some());

        for now in [2., 3.] {
            engine
                .apply_frame(now, &frame(&source, false), true)
                .unwrap();
            assert!(engine.store().loaded().orders);
            assert_eq!(engine.store().orders().len(), count);
            assert_eq!(
                engine
                    .store()
                    .lost_order("omitted")
                    .map(|order| order.symbol.as_str()),
                Some("BTCUSDT"),
                "{count} relisted open rows must not evict the cancel routing copy"
            );
            assert!(engine.store().lost_order("open-0").is_none());
        }
    }
}

#[test]
fn an_unreadable_orders_section_does_not_cost_a_lost_copy_on_recovery() {
    let mut engine = crate::test_support::seeded_engine(Page);
    engine.set_frame_fed().unwrap();
    let mut source = Store::default();
    source.set_markets(vec![crate::ingest::tests::market("BTCUSDT")]);
    source.set_orders(vec![open_order("omitted".into())]);
    engine
        .apply_frame(0., &frame(&source, false), true)
        .unwrap();
    source.set_orders((0..64).map(|i| open_order(format!("open-{i}"))).collect());
    engine
        .apply_frame(1., &frame(&source, false), true)
        .unwrap();
    for now in [2., 3.] {
        let mut writer = FrameWriter::new(Vec::new(), now);
        writer.begin(section::ORDERS);
        writer.u32(1);
        writer.end();
        assert!(engine.apply_frame(now, &writer.finish(), true).is_err());
        assert!(!engine.store().loaded().orders);
        assert!(engine.store().lost_order("omitted").is_some());
        assert!(engine.store().lost_order("open-0").is_some());
    }
    engine
        .apply_frame(4., &frame(&source, false), true)
        .unwrap();
    assert_eq!(engine.store().orders().len(), 64);
    assert!(engine.store().lost_order("omitted").is_some());
    assert!(engine.store().lost_order("open-0").is_none());
}

#[test]
fn an_unreadable_snapshot_unloads_the_orders_and_keeps_everything_else() {
    let mut engine = crate::test_support::seeded_engine(Page);
    engine.set_frame_fed().unwrap();
    let mut source = Store::default();
    source.set_markets(vec![crate::ingest::tests::market("BTCUSDT")]);
    source.set_hedged(true);
    source.set_orders(vec![open_order("omitted".into())]);
    engine
        .apply_frame(0., &frame(&source, false), true)
        .unwrap();
    // A snapshot that omits a live order keeps a copy for routing its cancel.
    source.set_orders((0..64).map(|i| open_order(format!("open-{i}"))).collect());
    engine
        .apply_frame(1., &frame(&source, false), true)
        .unwrap();
    assert!(engine.store().lost_order("omitted").is_some());
    hold_hedged(&mut engine);
    // A snapshot cut short says nothing about any order: the old ones are no longer
    // current, but neither they nor the kept copy are pushed out.
    let whole = frame(&source, false);
    assert!(engine.apply_frame(2., &whole[..12], true).is_err());
    assert!(
        !engine.store().loaded().orders,
        "the old orders are not current"
    );
    assert_eq!(engine.store().orders().len(), 64);
    assert!(
        engine.store().lost_order("omitted").is_some(),
        "the kept copy stands"
    );
    assert!(engine.store().hedged(), "the held hedge flag stands");
}

#[test]
fn a_snapshot_with_unreadable_markets_unloads_the_orders_and_keeps_kept_copies() {
    let mut engine = crate::test_support::seeded_engine(Page);
    engine.set_frame_fed().unwrap();
    let mut source = Store::default();
    source.set_markets(vec![crate::ingest::tests::market("BTCUSDT")]);
    source.set_orders(vec![open_order("omitted".into())]);
    engine
        .apply_frame(0., &frame(&source, false), true)
        .unwrap();
    source.set_orders((0..64).map(|i| open_order(format!("open-{i}"))).collect());
    engine
        .apply_frame(1., &frame(&source, false), true)
        .unwrap();
    assert!(engine.store().lost_order("omitted").is_some());
    let mut writer = FrameWriter::new(Vec::new(), 0.0);
    writer.begin(section::MARKETS);
    writer.u32(1);
    writer.end();
    source.write(&source.account_snapshot(), &mut writer);
    assert!(engine.apply_frame(2., &writer.finish(), true).is_err());
    assert!(
        !engine.store().loaded().orders,
        "the old orders are not current"
    );
    assert_eq!(engine.store().orders().len(), 64);
    assert!(
        engine.store().lost_order("omitted").is_some(),
        "the kept copy stands"
    );
}
