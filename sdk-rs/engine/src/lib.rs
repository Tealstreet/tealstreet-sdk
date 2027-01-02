//! Sans-I/O exchange engine core. See docs/plans/RUST_REWRITE.md.
pub mod backoff;
pub mod book;
pub mod book_output;
pub mod bracket_link;
#[cfg(feature = "cancel-split")]
pub mod cancel_split;
pub mod candle_output;
pub mod capabilities;
pub mod classify;
pub mod client_order_id;
pub mod command;
mod control_frame;
pub mod cover;
#[cfg(feature = "command-cover-filled-part")]
mod cover_due;
#[cfg(all(feature = "command-cover-filled-part", not(target_arch = "wasm32")))]
pub use cover_due::may_need_cover;
pub mod coverage;
pub mod credential_selection;
pub mod credentials;
pub mod de;
pub mod engine;
pub mod entropy;
pub mod error;
pub mod exchange_cancel;
pub mod execution;
pub mod execution_group;
#[cfg(feature = "serial-plans")]
mod execution_rows;
pub mod fence;
pub mod fresh_positions;
#[cfg(feature = "gone-orders")]
pub mod gone_order;
mod held_openings;
pub mod history;
pub mod history_output;
mod id_map;
pub(crate) use id_map::IdMap;
mod balance_output;
pub mod builder_fee;
mod fill_output;
pub mod json;
pub mod log;
mod market_output;
#[cfg(feature = "metadata-freshness")]
pub mod metadata;
pub mod model;
pub mod nonce;
pub mod num;
#[cfg(any(test, feature = "command-options"))]
pub mod option_chains;
#[cfg(any(test, feature = "command-options"))]
pub mod option_interest;
pub mod option_listing;
#[cfg(feature = "order-locks")]
mod order_locks;
pub mod order_minimum;
mod order_output;
mod order_pace;
pub mod order_read_cover;
pub mod order_size;
pub mod order_worth;
pub mod paging;
mod placement_acks;
mod position_output;
#[cfg(not(target_arch = "wasm32"))]
pub mod price_state;
pub mod protective_amend;
mod protocol_clock;
pub mod public_feed;
pub mod read_scheduler;
pub mod refused_trigger;
#[cfg(feature = "repair-mutations")]
pub mod repair;
pub mod request_budget;
pub mod request_context;
pub mod resource_ids;
pub mod restart_state;
pub mod selected_read;
#[cfg(feature = "sign-meta")]
pub mod sign_meta;
pub mod signing;
pub mod signing_capture;
mod signing_dispatch;
pub mod signing_headers;
pub mod signing_policy;
mod signing_release;
mod store_output;
pub mod text;
pub mod ticker_interest;
pub use signing_dispatch::{DispatchContext, SignStep};
pub use signing_release::{SigningRelease, StampFloor};
pub mod frame_fed;
pub mod ingest;
pub mod setting_holds;
pub mod socket;
#[cfg(feature = "managed-sockets")]
mod socket_driver;
#[cfg(feature = "managed-sockets")]
pub mod socket_lifecycle;
pub mod startup;
mod startup_causes;
pub mod stop_move;
pub mod store;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod time;
pub mod url;
pub mod whole_stop;
pub mod wire;
pub mod write_plan;

pub use capabilities::{
    AccountLookup, CancelAll, Capabilities, ClosedPositionFormat, FillHistoryTime, LeverageQuery,
    MaxLeverage, OptionCapabilities, OptionGreeksSource, OptionRfq, PositionHistory, QuantityUnits,
};
pub use control_frame::ControlFrame;
pub use credentials::{READ_CREDENTIALS_INVALID, ReadCredentials};
pub use engine::{
    AccountReadScope, Action, AuthOutcome, Command, CommandId, CommandWait, CredentialSlot, Cx,
    DEFAULT_COMMAND_WAIT_MS, Engine, EngineUnknownOutcome, Event, Fill, FillFinancials,
    HttpReadClass, HttpRelease, HttpRequest, MAX_COMMAND_WAIT_MS, MergedScopeAuth, Method, Notice,
    PollTimerBounds, Query, ROUTE_EXHAUSTED_CLOSE, RequestId, RequestRoute, Response,
    SETTING_GUIDANCE, SigningTarget, SocketChannel, SocketContext, SocketId, SocketSpec,
    SubscriptionTopic, TimerId, UNKNOWN_HTTP_OUTCOME_TEXT, UNKNOWN_OUTCOME_TEXT,
    UnknownOutcomeTelemetry, Venue, VenueAction, WebSocketCommit, WebSocketHandoff, WebSocketWrite,
    WebSocketWriteBinding, unsupported_venue_action,
};
#[cfg(not(target_arch = "wasm32"))]
pub use engine::{AuthorityGuard, CommandAuthority, SigningLease};
pub use error::{
    BuilderAuthorization, BuilderAuthorizationReason, ErrorCause, ErrorKind, Outcome, Partial,
    VenueError,
};
#[cfg(feature = "history-row-diagnostics")]
pub use error::{
    HistoryDecode, HistoryDecodeField, HistoryDecodeReason, HistoryDecodeShape,
    HistoryEnvelopeCode, HistoryExpectedType, HistoryJsonType, HistorySchema,
};
pub use log::{Health, Level, LogEvent, Redacted, Value};
pub use model::{OrderIdentityKind, OrderIdentityReceipt};
pub use order_pace::{MAX_PLANNED_ORDERS, OrderLimit, OrderTurn, stopped_early, too_many_orders};
pub use store::{OrderSnapshotToken, Store};

pub use public_feed::{
    PublicBook, PublicCandle, PublicFeedPolicy, PublicFeedUpdate, PublicTicker, SHARED_FEED,
};

#[cfg(feature = "address-nonce")]
pub use engine::{AddressSetupCleanup, AddressSetupProgress, SetupHostSupport};
pub use engine::{AddressSetupSlots, SetupRetirement};

/// Native UI sections of the account frame.
pub mod store_frame_wire;

#[cfg(all(test, feature = "managed-sockets"))]
mod test_alloc;

/// Diagnostic-only copies; never apply to a live transport packet.
pub mod diagnostic;
