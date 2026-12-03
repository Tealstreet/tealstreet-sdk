//! TEAL-206: a roll notice reaches every opted-in device, not only the first to connect.
mod support;
use safe_cex_exchange_server::{
    accounts::{now_ms, testing},
    auth::{Verifier, unsigned_token},
    envelope::InitPayload,
    interruption,
};
use serde_json::{Value, json};
use std::time::Duration;

fn init_json(per_device: bool) -> Value {
    let mut init = json!({"accountName":"acct","exchangeName":"bybit","key":"k"});
    if per_device {
        init["serverNoticesPerDevice"] = json!(true);
    }
    init
}

fn roll_notices(page: &support::Page) -> Vec<Value> {
    page.ops("error")
        .into_iter()
        .filter(|d| d["data"][1]["noticeCode"] == "server_owner_released")
        .cloned()
        .collect()
}

/// Opens a page for `per_device` and returns the roll notices it heard within a short read.
async fn connect(address: &str, now: u64, per_device: bool) -> Vec<Value> {
    let mut page =
        support::Page::open(address, &unsigned_token("target", now / 1000 + 3600), None).await;
    // Raw JSON, as the web sends it: the connection-local field is never serialized back.
    page.send(json!({"t": "init", "d": init_json(per_device)}))
        .await;
    page.until("frame", |d| d["snapshot"] == true).await;
    page.ending(Duration::from_millis(300)).await;
    let notices = roll_notices(&page);
    page.close().await;
    notices
}

async fn heard_in_order(per_device: [bool; 3]) -> Vec<usize> {
    let app = support::app(
        support::config(Duration::from_secs(60)),
        Verifier::unsigned(),
    );
    let now = now_ms();
    app.registry
        .interruptions
        .record(
            "target",
            interruption::Marker {
                reason: interruption::Reason::LeaseExpired,
                from_box: "01".into(),
                at: now,
            },
        )
        .unwrap();
    let init: InitPayload = serde_json::from_value(init_json(false)).unwrap();
    let _account = testing::trading_account(&app.registry, "target", &init);
    let address = support::serve(app).await;
    let mut heard = Vec::new();
    for opted in per_device {
        let notices = connect(&address, now, opted).await;
        for notice in &notices {
            assert_eq!(notice["data"][1]["noticeId"], now.to_string());
        }
        heard.push(notices.len());
    }
    heard
}

#[tokio::test]
async fn a_fresh_browser_first_does_not_use_up_the_device_with_the_algos() {
    tokio::task::LocalSet::new()
        .run_until(async {
            // Fresh browser, then the device that ran the algos, then an older client.
            assert_eq!(heard_in_order([true, true, false]).await, vec![1, 1, 0]);
        })
        .await;
}

#[tokio::test]
async fn an_older_client_first_keeps_its_one_shot_and_leaves_it_for_opted_in_devices() {
    tokio::task::LocalSet::new()
        .run_until(async {
            assert_eq!(heard_in_order([false, false, true]).await, vec![1, 0, 1]);
        })
        .await;
}

#[tokio::test]
async fn a_re_init_on_the_same_socket_hears_it_again_when_opted_in() {
    // A resumed socket, or an NX reload on a shared socket, re-inits a joined account
    // as a snapshot only: a notice lost with the old socket must still reach the device.
    tokio::task::LocalSet::new()
        .run_until(async {
            let app = support::app(
                support::config(Duration::from_secs(60)),
                Verifier::unsigned(),
            );
            let now = now_ms();
            app.registry
                .interruptions
                .record(
                    "target",
                    interruption::Marker {
                        reason: interruption::Reason::LeaseExpired,
                        from_box: "01".into(),
                        at: now,
                    },
                )
                .unwrap();
            let init: InitPayload = serde_json::from_value(init_json(false)).unwrap();
            let _account = testing::trading_account(&app.registry, "target", &init);
            let address = support::serve(app).await;
            let mut page =
                support::Page::open(&address, &unsigned_token("target", now / 1000 + 3600), None)
                    .await;
            for per_device in [true, true, false] {
                page.send(json!({"t": "init", "d": init_json(per_device)}))
                    .await;
                page.until("frame", |d| d["snapshot"] == true).await;
                page.ending(Duration::from_millis(300)).await;
            }
            assert_eq!(
                roll_notices(&page).len(),
                2,
                "the legacy re-init stays once per user"
            );
            page.close().await;
        })
        .await;
}
