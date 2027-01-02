use safe_cex_exchange_server::accounts::Registry;
use safe_cex_exchange_server::accounts::partner_accounts::{PartnerAccounts, hyperliquid_roles};
use safe_cex_exchange_server::auth::{PROXY_PUBLIC_KEY, Verifier};
use safe_cex_exchange_server::config::{Config, FlowstackLimits, ResidentLimits};
use safe_cex_exchange_server::http::{App, drain, router};
use safe_cex_exchange_server::state::{Log, Metrics};
use safe_cex_exchange_server::threads::EngineThreads;
use std::net::SocketAddr;
use std::sync::Arc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Before anything can panic or fail; held until exit so pending events flush.
    let _sentry = safe_cex_exchange_server::telemetry::init_from_env();
    let config = Config::from_env()?;
    let resident_limits = ResidentLimits::from_env()?;
    let flowstack_limits = FlowstackLimits::from_env()?;
    let hyperliquid_streams = safe_cex_exchange_server::config::hyperliquid_streams_from_env()?;
    let flowstack_jwks = std::env::var("FLOWSTACK_JWKS").ok();
    let verifier = Verifier::new(PROXY_PUBLIC_KEY)?.with_flowstack(flowstack_jwks.as_deref())?;
    if flowstack_jwks.is_some_and(|jwks| !jwks.trim().is_empty()) {
        Log::info(&format!("Flowstack tokens accepted: {flowstack_limits:?}"));
    }
    let delegated_sleep = safe_cex_exchange_server::config::delegated_sleep_from_env()?;
    let host_notify = safe_cex_exchange_server::host_notify::Config::from_env()?;
    let event_link = safe_cex_exchange_server::event_link::Config::from_env(host_notify.as_ref())?;
    let policy_reads = safe_cex_exchange_server::risk_policy_read::PolicyReads::from_env();
    // A malformed proxy or tunnel override refuses here, not on the first account.
    let bases = safe_cex_native::resolve::route_bases()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let threads = EngineThreads::start(config.engine_threads)?;
        // Transitions travel only on the event link; without it the box sends none.
        let outbox = event_link.as_ref().map(|event_link| {
            Log::info(&format!("event link on: {event_link:?}"));
            safe_cex_exchange_server::event_link::Outbox::new(event_link.box_id())
        });
        let registry = Arc::new(
            Registry::new(threads, config.account_flush, config.resume_grace)
                .with_resident_limits(resident_limits)
                .with_flowstack_limits(flowstack_limits)
                .with_sleep(delegated_sleep)
                .with_hyperliquid_streams(hyperliquid_streams)
                .with_shared_feeds(safe_cex_exchange_server::shared_feeds::SharedFeeds::from_env())
                .with_router_lease(config.router_lease.clone())
                .with_partner_accounts(PartnerAccounts::new(hyperliquid_roles()?))
                .with_policy_reads(policy_reads)
                .with_events(outbox.clone()),
        );
        let _event_link = event_link.zip(outbox).map(|(event_link, outbox)| {
            safe_cex_exchange_server::event_link::EventLink::start(
                event_link,
                registry.clone(),
                outbox,
            )
        });
        let app = Arc::new(App {
            registry,
            metrics: Arc::new(Metrics::default()),
            verifier: Arc::new(verifier),
            config: config.clone(),
            started: std::time::Instant::now(),
            public_per_ip: Default::default(),
            closing: tokio::sync::watch::channel(false).0,
        });
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", config.port)).await?;
        Log::info(&format!("route bases: {bases}"));
        Log::info(&format!("listening on {}", config.port));
        let public_topics_log =
            tokio::spawn(safe_cex_exchange_server::public_topics::log_periodically(
                app.registry.public_topics.clone(),
                app.closing.subscribe(),
            ));
        let draining = app.clone();
        axum::serve(
            listener,
            router(app.clone()).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("SIGTERM handler");
            tokio::select! {
                _ = terminate.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            Log::info("draining");
            drain(&draining).await;
        })
        .await?;
        public_topics_log.abort();
        Ok(())
    })
}
