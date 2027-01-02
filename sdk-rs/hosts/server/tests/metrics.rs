//! `GET /metrics`: for the agent on this box alone.
mod support;

use safe_cex_exchange_server::auth::Verifier;
use std::time::Duration;

#[tokio::test]
async fn the_metrics_are_plain_counts_and_local() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let app = support::app(
        support::config(Duration::from_secs(60)),
        Verifier::unsigned(),
    );
    let address = support::serve(app).await;
    let url = format!("http://{address}/metrics");
    let client = reqwest::Client::new();
    let response = client.get(&url).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; version=0.0.4"
    );
    let text = response.text().await.unwrap();
    for line in [
        "exchange_server_risk_policy_read_state{state=\"off\"} 1",
        "exchange_server_risk_policy_reads_total{result=\"failed\"} 0",
        "exchange_server_risk_policy_unread_accounts 0",
    ] {
        assert!(text.lines().any(|shown| shown == line), "{line}: {text}");
    }
    let forwarded = client.get(&url).header("cf-connecting-ip", "127.0.0.1");
    assert_eq!(forwarded.send().await.unwrap().status(), 403);
}
