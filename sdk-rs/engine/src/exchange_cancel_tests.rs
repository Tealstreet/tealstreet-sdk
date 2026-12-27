use super::*;
use crate::model::OrderIdentityKind;

fn event(id: &str, client: &str, kind: &str) -> LogEvent {
    LogEvent {
        level: Level::Error,
        code: code::ORDER_REJECTED,
        message: "cancelled".into(),
        fields: vec![
            (EXCHANGE_CANCEL, "postOnly".into()),
            ("orderId", id.into()),
            ("clientOrderId", client.into()),
            ("orderType", kind.into()),
        ],
    }
}

fn place(command: CommandId) -> Command {
    Command::PlaceOrders {
        command,
        orders: vec![],
    }
}

fn shown(orders: &ManagedOrders, mut event: LogEvent) -> bool {
    orders.quiet(&mut event);
    event.level == Level::Error
}

#[test]
fn a_managed_order_is_quiet_from_its_dispatch_on() {
    let mut orders = ManagedOrders::default();
    orders.manage(1, &place(7));
    // The cancel can beat the placement's answer, so the client id sent with it is enough.
    let receipt = OrderIdentityReceipt {
        symbol: "BTCUSDT".into(),
        kind: OrderIdentityKind::ClientOrderId,
        identity: "chase-1".into(),
    };
    orders.progress(1, 7, std::slice::from_ref(&receipt));
    assert!(!shown(&orders, event("9", "chase-1", "limit")));
    assert!(shown(&orders, event("9", "other", "limit")));
    orders.settled(1, 7, || result_ids(r#"["9"]"#));
    assert!(!shown(&orders, event("9", "", "limit")));
}

#[test]
fn a_managed_stop_and_someone_elses_command_are_still_told() {
    let mut orders = ManagedOrders::default();
    orders.manage(1, &place(7));
    // Client 2 reuses the same command id for an order of its own.
    orders.settled(2, 7, || vec!["8".into()]);
    assert!(shown(&orders, event("8", "", "limit")));
    orders.settled(1, 7, || vec!["9".into()]);
    assert!(shown(&orders, event("9", "", "stop_market")));
    let mut plain = event("9", "", "limit");
    plain.fields.remove(0);
    assert!(shown(&orders, plain));
}

#[test]
fn completions_name_their_orders() {
    assert_eq!(result_ids(r#"["1","2"]"#), ["1", "2"]);
    assert_eq!(result_ids(r#""3""#), ["3"]);
    assert_eq!(
        result_ids(r#"{"orderIds":["4"],"clientOrderId":"0xa"}"#),
        ["4", "0xa"]
    );
    assert!(result_ids("null").is_empty());
}

#[test]
fn an_unsettled_command_makes_room_for_a_newer_one() {
    let mut orders = ManagedOrders::default();
    for command in 0..=MANAGED_COMMANDS as u32 {
        orders.manage(1, &place(command));
    }
    orders.settled(1, 0, || vec!["old".into()]);
    orders.settled(1, MANAGED_COMMANDS as u32, || vec!["new".into()]);
    assert!(shown(&orders, event("old", "", "limit")));
    assert!(!shown(&orders, event("new", "", "limit")));
}
