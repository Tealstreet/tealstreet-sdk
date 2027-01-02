//! `/admin/exchange-load`: on-box, counts only, and counted by the engines themselves.
mod support;

use safe_cex_exchange_server::auth::Verifier;
use serde_json::Value;
use std::time::Duration;

#[tokio::test]
async fn the_route_is_local_takes_no_input_and_answers_counts_only() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let app = support::app(
        support::config(Duration::from_secs(60)),
        Verifier::unsigned(),
    );
    // What an account on each side would count itself in.
    let _account = app.registry.exchange_load.of("bybit", false);
    let socket = app.registry.user_drains.socket("private-user-sentinel");
    let address = support::serve(app.clone()).await;
    let url = format!("http://{address}/admin/exchange-load");
    let client = reqwest::Client::new();
    for body in ["", "{}"] {
        let response = client.post(&url).body(body).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let text = response.text().await.unwrap();
        assert!(!text.contains("private-user-sentinel"));
        let value: Value = serde_json::from_str(&text).unwrap();
        let mut fields: Vec<_> = value.as_object().unwrap().keys().collect();
        fields.sort();
        assert_eq!(fields, ["checkedAt", "residentBytes", "venues"]);
        let bybit = &value["venues"]["bybit"];
        for side in ["accounts", "publicOnly"] {
            assert_eq!(bybit[side]["engines"], 0);
            assert_eq!(bybit[side]["sockets"].as_object().unwrap().len(), 4);
            assert_eq!(bybit[side]["receivedBytes"]["public"], 0);
        }
    }
    let forwarded = client.post(&url).header("cf-connecting-ip", "127.0.0.1");
    assert_eq!(forwarded.send().await.unwrap().status(), 403);
    for body in ["[]", r#"{"venue":"bybit"}"#] {
        let refused = client.post(&url).body(body).send().await.unwrap();
        assert_eq!(refused.status(), 400);
    }
    assert_eq!(client.get(&url).send().await.unwrap().status(), 405);
    drop(socket);
}
