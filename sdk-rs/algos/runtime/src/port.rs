use std::cell::Ref;
use std::future::Future;
use std::pin::Pin;

use safe_cex_engine::Capabilities;
use safe_cex_engine::engine::{Command, CommandId, Fill};
use safe_cex_engine::error::VenueError;
use safe_cex_engine::model::CancelOrderRef;
use tokio::sync::mpsc;

use crate::AlgoStore;

/// The engine's `CommandAuthority` (TEAL-872), named in the port's own vocabulary so the algos
/// never reach into the engine; `tests/port_boundary.rs` pins it to the engine's type.
#[cfg(not(target_arch = "wasm32"))]
pub type CommandAuthority = std::sync::Arc<dyn Fn() -> Option<AuthorityGuard> + Send + Sync>;

/// Called when a command's write leaves ([`AccountPort::cancel_own_orders`]).
#[cfg(not(target_arch = "wasm32"))]
pub type Sent = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Keeps a [`CommandAuthority`] in force while it lives (the engine's `AuthorityGuard`).
#[cfg(not(target_arch = "wasm32"))]
pub type AuthorityGuard = Box<dyn std::any::Any + Send>;

/// A command's completion: the `CommandDone` result JSON, or the venue error.
pub type CommandFuture = Pin<Box<dyn Future<Output = Result<String, VenueError>>>>;

/// What one flush frame changed. Ticker-only frames set only `tickers`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Change {
    pub orders: bool,
    /// Order read coverage changed (account-wide or causal), even if the rows did not.
    pub orders_read: bool,
    pub positions: bool,
    pub tickers: bool,
    /// The account's balance, one listed per currency, or whether it is loaded changed. Only the
    /// native server's Auto SL resident reads it (TEAL-1091).
    #[cfg(not(target_arch = "wasm32"))]
    pub balance: bool,
    pub fills: Vec<Fill>,
    /// The feed rejoined: fills sent while it was down are lost, so algos
    /// reconcile fills over REST before acting on the remainder again.
    pub resync: bool,
}

/// One account as an algo sees it, implemented by the server over its account
/// handle. Commands follow the engine's rules: no retry, and an uncertain
/// outcome is reported, never replayed.
pub trait AccountPort {
    /// The latest decoded state; already updated when a [`Change`] is delivered.
    /// Never hold the borrow across an `.await`: the port applies frames between polls.
    fn store(&self) -> Ref<'_, AlgoStore>;
    /// One [`Change`] per applied flush frame, from the moment of subscribing.
    /// Unbounded so no fill is ever dropped for a busy algo; dropping the
    /// receiver unsubscribes.
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change>;
    fn next_command_id(&self) -> CommandId;
    fn command(&self, command: Command) -> CommandFuture;
    /// A placement whose result says whether the orders were placed, also on a venue that takes or
    /// refuses them after its answer ([`crate::decisions`], TEAL-1287).
    #[cfg(feature = "late-decisions")]
    fn place(&self, command: Command) -> CommandFuture {
        self.command(command)
    }
    /// `command`, about to be sent, places or amends orders the algo watches itself, so the
    /// user is not told when the exchange cancels one (TEAL-1190).
    fn manages(&self, command: &Command) {
        let _ = command;
    }
    /// Whether [`Self::command_with_authority`] takes a command here at all: it refuses each one where
    /// neither the venue's engine nor its host can fence its writes.
    #[cfg(not(target_arch = "wasm32"))]
    fn fences_commands(&self) -> bool {
        false
    }
    /// `command` under a host send authority (TEAL-872): nothing it owns is signed or handed to
    /// the transport once `authority` is false. A port that cannot fence it refuses it
    /// `notSent` rather than send it unfenced.
    #[cfg(not(target_arch = "wasm32"))]
    fn command_with_authority(
        &self,
        command: Command,
        authority: CommandAuthority,
    ) -> CommandFuture {
        let _ = (command, authority);
        Box::pin(async {
            Err(
                VenueError::new("This account cannot fence the command; it was not sent")
                    .outcome(safe_cex_engine::error::Outcome::NotSent),
            )
        })
    }
    /// A stopped algo's cancel of orders it placed itself. `reduces` names the symbol whose
    /// position they can only reduce. A port with a time limit may still send the ones that
    /// only remove risk after it (TEAL-1034).
    /// `sent` hears when the cancel leaves this server, as it can wait behind other writes first.
    /// It may be called more than once. A port that cannot tell calls it at once.
    #[cfg(not(target_arch = "wasm32"))]
    fn cancel_own_orders(
        &self,
        command: Command,
        reduces: Option<&str>,
        sent: Option<Sent>,
    ) -> CommandFuture {
        let _ = reduces;
        if let Some(sent) = sent {
            sent();
        }
        self.command(command)
    }
    /// The venue's capability record: which cancel and amend forms it accepts.
    fn capabilities(&self) -> Capabilities;
    /// A wire reply to the client that started the algo, under an existing op
    /// name (`chaser:complete`, `warning`, `error`, `log`, ...) with JSON data.
    fn emit(&self, op: &str, data: String);
}

/// A cancel of `orders` in the form the venue accepts: symbol-routed where its
/// engine declares `cancel_with_symbols`, else by id. Several engines without
/// that capability drop the symbol-routed form unanswered (OKX).
pub fn cancel_command(
    capabilities: &Capabilities,
    command: CommandId,
    orders: Vec<CancelOrderRef>,
) -> Command {
    if capabilities.cancel_with_symbols {
        Command::CancelOrdersWithSymbols {
            command,
            orders,
            own_orders: false,
        }
    } else {
        Command::CancelOrders {
            command,
            ids: orders.into_iter().map(|order| order.id).collect(),
        }
    }
}

/// The venue's order rows and placements share one unit (base quantities), so a
/// row's `amount` is a placement size.
pub fn base_quantity_units(capabilities: &Capabilities) -> bool {
    capabilities.quantity_units == safe_cex_engine::capabilities::QuantityUnits::Base
}

/// An amend in the form the venue accepts: with its symbol where the engine
/// declares `amend_with_symbol`, else by id.
pub fn amend_command(
    capabilities: &Capabilities,
    command: CommandId,
    id: String,
    symbol: String,
    price: Option<f64>,
    amount: Option<f64>,
) -> Command {
    if capabilities.amend_with_symbol {
        Command::AmendOrderWithSymbol {
            command,
            id,
            symbol,
            price,
            amount,
        }
    } else {
        Command::AmendOrder {
            command,
            id,
            price,
            amount,
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod authority_tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// A port with no authority support: it counts what it sends.
    #[derive(Default)]
    struct Unfenced {
        store: RefCell<AlgoStore>,
        sent: Cell<usize>,
    }

    impl AccountPort for Unfenced {
        fn store(&self) -> Ref<'_, AlgoStore> {
            self.store.borrow()
        }
        fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
            mpsc::unbounded_channel().1
        }
        fn next_command_id(&self) -> CommandId {
            1
        }
        fn command(&self, _: Command) -> CommandFuture {
            self.sent.set(self.sent.get() + 1);
            Box::pin(async { Ok("null".to_owned()) })
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::BASE
        }
        fn emit(&self, _: &str, _: String) {}
    }

    /// TEAL-872: a port that cannot fence a command refuses it `notSent` and never sends it.
    #[tokio::test]
    async fn a_port_that_cannot_fence_a_command_refuses_it_unsent() {
        let port = Unfenced::default();
        let result = port
            .command_with_authority(
                Command::FetchLeverage {
                    command: 1,
                    symbol: "BTCUSDT".into(),
                },
                std::sync::Arc::new(|| Some(Box::new(()) as AuthorityGuard)),
            )
            .await;
        assert_eq!(port.sent.get(), 0, "never sent");
        assert_eq!(
            result.unwrap_err().outcome,
            Some(safe_cex_engine::error::Outcome::NotSent)
        );
    }
}
