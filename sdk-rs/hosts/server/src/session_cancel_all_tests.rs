//! A hosted cancel-all after more symbols were placed on than the account records (TEAL-1426).
use super::{answer, call, joined_without_runtime_opt_in, reply};
use crate::accounts::{MAX_PLACED_SYMBOLS, testing};
use safe_cex_engine::capabilities::{CancelAll, Capabilities};
use safe_cex_engine::{Command, Cx, HttpRequest, Method, Response, SocketId, TimerId, Venue};
use safe_cex_native::{Events, Transport};
use serde_json::{Value, json};
use std::sync::Arc;

/// Cancels each placed symbol and then the account, whose whole order list it can or cannot read.
struct ByPlacedSymbol {
    inner: testing::HeldLoad,
    /// What it answers once it has loaded. Before that it says that it can, as Coinbase does.
    lists: bool,
    loaded: bool,
}

/// Answers each read at once.
struct Answers;
impl Transport for Answers {
    fn connect(
        &self,
        _: SocketId,
        _: String,
        _: Events,
    ) -> tokio::sync::mpsc::UnboundedSender<String> {
        tokio::sync::mpsc::unbounded_channel().0
    }
    fn request(&self, request: HttpRequest, events: Events) {
        answer(&events, request.id, "[]".into());
    }
}

impl Venue for ByPlacedSymbol {
    type Pending = ();
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            cancel_all: CancelAll::EachPlacedSymbol,
            nuke_account_cancel: true,
            ..Capabilities::BASE
        }
    }
    fn lists_whole_account(&self) -> bool {
        self.lists || !self.loaded
    }
    fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, ()>, _: Option<&[String]>) {
        let url = "https://venue.test/orders".into();
        cx.request(Method::Get, url, Vec::new(), None, ());
    }
    fn start(&mut self, cx: &mut Cx<'_, ()>) {
        self.inner.start(cx)
    }
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_response(&mut self, cx: &mut Cx<'_, ()>, _: (), _: Response<'_>) {
        cx.orders_reconciled(None);
    }
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
        self.inner.on_command(cx, command)
    }
    fn on_timer(&mut self, cx: &mut Cx<'_, ()>, timer: TimerId) {
        self.loaded = true;
        self.inner.on_timer(cx, timer)
    }
    fn book(&self, _: &str) -> Option<&safe_cex_engine::book::Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &safe_cex_engine::book::Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

/// How a cancel-all ends where the whole order list can be read (`lists`) or not, and where the
/// account was placed on more symbols than it records (`left_out`) or not.
async fn cancel_all(lists: bool, left_out: bool) -> Value {
    let venue = ByPlacedSymbol {
        inner: testing::HeldLoad {
            placed: Arc::default(),
            load_after_ms: Some(0.),
            ticker: true,
        },
        lists,
        loaded: false,
    };
    let (account, _inbox) = testing::account_over(
        Answers,
        venue,
        ("u", "synthetic-main", "bitget"),
        Some(safe_cex_remote_signer::SignerLink::new(
            7,
            Arc::new(|_| true),
        )),
        String::new(),
        Arc::default(),
        "synthetic-main".into(),
    );
    let placed = if left_out { MAX_PLACED_SYMBOLS + 1 } else { 3 };
    let symbols: Vec<String> = (0..placed).map(|index| format!("M{index}")).collect();
    account.placed.sync_markets(symbols.iter());
    account.placed.record(symbols.iter().map(String::as_str));
    // Fewer markets leave few cancels to send, and the account still knows that it left one out.
    account.placed.sync_markets(symbols[..3].iter());
    assert_eq!(account.placed.symbols().len(), 3);
    assert_eq!(account.placed.incomplete(), left_out);
    let loaded = async || account.handle.read(|store| store.loaded().orders).await;
    while loaded().await != Some(true) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let registry = crate::accounts::tests::registry();
    let (mut session, mut sent) = joined_without_runtime_opt_in(registry, "u", account).await;
    call(&mut session, "all", "cancelAllOrders", json!([])).await;
    reply(&mut sent, "all").await
}

#[tokio::test]
async fn a_cancel_all_that_cannot_reach_every_symbol_is_not_confirmed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let told = cancel_all(false, true).await;
            assert_eq!(told["success"], false, "{told}");
            let text = told.to_string();
            assert!(
                text.contains(safe_cex_engine::error::UNCERTAIN_AFTER_CANCEL_ALL),
                "{text}"
            );
            assert!(text.contains(r#""outcome":"unknown""#), "{text}");
        })
        .await;
}

#[tokio::test]
async fn a_cancel_all_that_reaches_every_symbol_gives_no_warning() {
    tokio::task::LocalSet::new()
        .run_until(async {
            // Each symbol is known, or the account's own list shows what the symbols leave out.
            for (lists, left_out) in [(false, false), (true, false), (true, true)] {
                let told = cancel_all(lists, left_out).await;
                assert_eq!(told["success"], true, "{lists} {left_out}: {told}");
            }
        })
        .await;
}
