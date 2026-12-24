//! Explicit public discovery, staged independently from startup/account reconciliation.
use super::*;
use safe_cex_engine::engine::{ExecutionHandle, Window};
use safe_cex_engine::option_listing;
use safe_cex_engine::request_context::{Context, Error, Operation, Policy, RetryPolicy, Scope};
use serde::Deserialize;

const DEADLINE_MS: u32 = 30_000;
const MAX_PAGES: usize = 1000;
/// A failed scheduled option refresh tries again this much later.
const OPTION_RETRY_MS: f64 = 60_000.;
fn statuses(category: Category) -> &'static [bool] {
    if matches!(category, Category::Linear | Category::Inverse) {
        &[false, true]
    } else {
        &[false]
    }
}

#[derive(Default)]
pub(crate) struct State {
    generation: u64,
    active: Option<Walk>,
    /// A refresh supersedes late initial catalogue rows, even if this walk fails.
    pub(crate) retired_startup: bool,
    fees: HashMap<String, (Option<f64>, Option<f64>)>,
    /// When the option listing last committed; `None` before the first.
    options_listed_at: Option<f64>,
    /// When an option listing was last requested, committed or not.
    options_tried_at: Option<f64>,
    option_timer: Option<TimerId>,
    /// Turns the next listed option inactive at its expiry, with no listing request,
    /// so a failed listing's one-minute retry never delays it.
    expiry_timer: Option<TimerId>,
    walk_timer: Option<TimerId>,
}
/// What a walk lists: every enabled category (`refreshMarkets`), or only options,
/// on the schedule and when a chain view opens on a stale listing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    All,
    Options,
}
/// One public discovery walk; joined commands observe its engine execution.
struct Walk {
    generation: u64,
    reach: Reach,
    execution: ExecutionHandle,
    /// The founding background read of an option walk, released when it ends.
    background: Option<Context>,
    lists: HashMap<(Category, bool), List>,
}
#[derive(Default)]
struct List {
    finished: bool,
    cursors: HashSet<String>,
    pages: usize,
    markets: Vec<Market>,
    classifications: HashMap<String, InstrumentClassification>,
    derivatives: HashMap<String, DerivativeProduct>,
    order_caps: HashMap<String, OrderCaps>,
}
pub struct Page {
    generation: u64,
    leg: Context,
    prelaunch: bool,
    markets: Vec<Market>,
    classifications: HashMap<String, InstrumentClassification>,
    derivatives: HashMap<String, DerivativeProduct>,
    order_caps: HashMap<String, OrderCaps>,
    rejected: bool,
}
#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "retCode")]
    code: i64,
    result: ResultPage,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResultPage {
    #[serde(default)]
    category: Option<String>,
    // Required even in the streamed response, whose list is emptied by the host.
    #[serde(rename = "list")]
    _list: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    next_page_cursor: Option<String>,
}
impl BybitLinear {
    pub(crate) fn refresh_markets(&mut self, cx: &mut Cx<'_, Pending>) {
        let Ok(root) = cx.admit_http_command(refresh_policy()) else {
            return; // The engine owns initial admission rejection.
        };
        if cx.public_feed_policy() == PublicFeedPolicy::Shared {
            let refusal = VenueError::new(
                "Refresh the shared public feed source, then restart provider and accounts",
            )
            .kind(ErrorKind::Unsupported)
            .outcome(safe_cex_engine::Outcome::NotSent);
            let _ = cx.fail_context(&root, refusal);
            return;
        }
        // A full walk lists options too; the option-only walk it replaces never commits.
        if self
            .market_refresh
            .active
            .as_ref()
            .is_some_and(|walk| walk.reach == Reach::Options)
        {
            self.fail_refresh(
                cx,
                VenueError::new("Superseded by a full Bybit market refresh")
                    .kind(ErrorKind::Internal),
            );
        }
        if let Some(walk) = self.market_refresh.active.as_ref() {
            match cx.join_execution(&walk.execution, &root, "") {
                Ok(_) => return,
                // The walk's execution already ended; start a fresh one.
                Err(Error::Revoked) => self.market_refresh.active = None,
                Err(error) => {
                    let _ = cx.fail_context(&root, error.venue_error());
                    return;
                }
            }
        }
        // An optional product that degraded during startup must recover through
        // restart; refresh never activates a new account product as a side effect.
        if !self.catalog_ready
            || !self.tickers_ready
            || self
                .categories()
                .iter()
                .any(|category| !self.catalogs.contains_key(category))
        {
            let _ = cx.fail_context(
                &root,
                VenueError::new("Bybit market catalogue is not loaded")
                    .kind(ErrorKind::InvalidInput),
            );
            return;
        }
        if cx.now < self.discovery_paused_until {
            let _ = cx.fail_context(
                &root,
                VenueError::new("Bybit public discovery is rate limited")
                    .kind(ErrorKind::RateLimited)
                    .retry_after_ms(self.discovery_paused_until - cx.now),
            );
            return;
        }
        let execution = match cx.begin_execution(&root, refresh_policy(), Window::UntilTerminal, "")
        {
            Ok(execution) => execution,
            Err(error) => {
                let _ = cx.fail_context(&root, error.venue_error());
                return;
            }
        };
        self.market_refresh.retired_startup = true;
        self.start_walk(cx, Reach::All, execution, None);
    }

    /// Lists options again in the background, on the schedule or for a chain view.
    /// Perps, spot and inverse rows are never touched, so the shared public feed
    /// may run it too. A frame-fed engine keeps its own market rows from its own
    /// instrument read, so it runs it as well. An account whose option product
    /// degraded at startup waits for restart, as `refreshMarkets` does.
    fn refresh_options(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.category_enabled(Category::Option)
            || self.config_error.is_some()
            || !self.catalog_ready
            || !self.catalogs.contains_key(&Category::Option)
        {
            return;
        }
        // A running full walk re-arms the schedule when it commits; if it fails, this retries.
        if self.market_refresh.active.is_some() {
            self.arm_option_timer(cx, OPTION_RETRY_MS);
            return;
        }
        if cx.now < self.discovery_paused_until {
            let delay = self.discovery_paused_until - cx.now;
            self.arm_option_timer(cx, delay);
            return;
        }
        let Ok(background) = cx.http_context(Scope::Background, refresh_policy()) else {
            self.arm_option_timer(cx, OPTION_RETRY_MS);
            return;
        };
        match cx.begin_background_execution(&background, refresh_policy(), Window::UntilTerminal) {
            Ok(execution) => self.start_walk(cx, Reach::Options, execution, Some(background)),
            Err(_) => {
                let _ = cx.finish_http_context(&background);
                self.arm_option_timer(cx, OPTION_RETRY_MS);
            }
        }
    }

    /// A chain view opening on an option listing older than a minute refreshes it,
    /// at most once a minute while listings keep failing.
    pub(crate) fn refresh_stale_options(&mut self, cx: &mut Cx<'_, Pending>) {
        let stale = |at: Option<f64>| {
            at.is_none_or(|at| cx.now - at >= option_listing::CHAIN_VIEW_STALE_MS)
        };
        if self.market_refresh.options_listed_at.is_some()
            && stale(self.market_refresh.options_listed_at)
            && stale(self.market_refresh.options_tried_at)
        {
            let selected = self.category;
            self.refresh_options(cx);
            self.select_category(selected);
        }
    }

    /// The option listing is current as of now; the next refresh is two minutes
    /// after the next expiry, or an hour from now.
    pub(crate) fn options_listed(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.category_enabled(Category::Option) {
            return;
        }
        self.market_refresh.options_listed_at = Some(cx.now);
        // Expiries are venue time; the timer runs on the host clock.
        let now = cx.protocol_now();
        let expiries = self
            .catalogs
            .get(&Category::Option)
            .into_iter()
            .flatten()
            .filter_map(|market| self.derivatives.get(&market.symbol)?.expiry);
        let at = option_listing::next_refresh_at(now, now, expiries);
        self.arm_option_timer(cx, at - now);
        self.arm_expiry_timer(cx);
    }

    fn arm_expiry_timer(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(timer) = self.market_refresh.expiry_timer.take() {
            cx.clear_timer(timer);
        }
        let now = cx.protocol_now();
        let next = self
            .catalogs
            .get(&Category::Option)
            .into_iter()
            .flatten()
            .filter_map(|market| self.derivatives.get(&market.symbol)?.expiry)
            .filter(|expiry| expiry.is_finite() && *expiry > now)
            .fold(f64::INFINITY, f64::min);
        if next.is_finite() {
            // Expiries are venue time; the floor bounds re-arming if the host clock runs early.
            self.market_refresh.expiry_timer = Some(cx.set_timer((next - now).max(1_000.)));
        }
    }

    fn arm_option_timer(&mut self, cx: &mut Cx<'_, Pending>, delay_ms: f64) {
        if let Some(timer) = self.market_refresh.option_timer.take() {
            cx.clear_timer(timer);
        }
        self.market_refresh.option_timer = Some(cx.set_timer(delay_ms.max(1_000.)));
    }

    /// Whether `timer` was the option refresh's; it then starts the refresh.
    pub(crate) fn on_option_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.market_refresh.walk_timer == Some(timer) {
            self.market_refresh.walk_timer = None;
            self.fail_refresh(
                cx,
                VenueError::new("Bybit market listing deadline elapsed").kind(ErrorKind::Network),
            );
            return true;
        }
        if self.market_refresh.expiry_timer == Some(timer) {
            self.market_refresh.expiry_timer = None;
            let now = cx.protocol_now();
            self.expire_options(cx, now);
            let selected = self.category;
            self.select_category(Category::Option);
            self.publish_public_interests(cx);
            self.select_category(selected);
            self.arm_expiry_timer(cx);
            return true;
        }
        if self.market_refresh.option_timer != Some(timer) {
            return false;
        }
        self.market_refresh.option_timer = None;
        let now = cx.protocol_now();
        self.expire_options(cx, now);
        let selected = self.category;
        self.select_category(Category::Option);
        self.publish_public_interests(cx);
        self.refresh_options(cx);
        self.select_category(selected);
        true
    }

    fn start_walk(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        reach: Reach,
        execution: ExecutionHandle,
        background: Option<Context>,
    ) {
        self.market_refresh.generation = self.market_refresh.generation.wrapping_add(1);
        if self.category_enabled(Category::Option) {
            self.market_refresh.options_tried_at = Some(cx.now);
        }
        let generation = self.market_refresh.generation;
        let categories: Vec<_> = self
            .categories()
            .into_iter()
            .filter(|category| reach == Reach::All || *category == Category::Option)
            .collect();
        let lists = categories
            .iter()
            .flat_map(|category| {
                statuses(*category)
                    .iter()
                    .map(move |prelaunch| ((*category, *prelaunch), List::default()))
            })
            .collect();
        self.market_refresh.active = Some(Walk {
            generation,
            reach,
            execution,
            background,
            lists,
        });
        if self.category_enabled(Category::Option) {
            // Unreleased HTTP legs can retire silently, including a full walk blocking options.
            self.market_refresh.walk_timer = Some(cx.set_timer(f64::from(DEADLINE_MS) + 1.));
        }
        let selected = self.category;
        for category in categories {
            self.select_category(category);
            for prelaunch in statuses(category) {
                self.request_refresh_page(cx, generation, *prelaunch, None);
            }
        }
        self.select_category(selected);
    }
    fn request_refresh_page(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        generation: u64,
        prelaunch: bool,
        cursor: Option<&str>,
    ) {
        if self
            .market_refresh
            .active
            .as_ref()
            .is_none_or(|walk| walk.generation != generation)
        {
            return;
        }
        if cx.now < self.discovery_paused_until {
            self.fail_refresh(
                cx,
                VenueError::new("Bybit public discovery is rate limited")
                    .kind(ErrorKind::RateLimited)
                    .retry_after_ms(self.discovery_paused_until - cx.now),
            );
            return;
        }
        let mut query = Query::new().str("category", self.paths.category);
        if self.category != Category::Spot {
            query = query.num("limit", 1000.0);
        }
        if self.category == Category::Option {
            query = query.str("baseCoin", "All");
        }
        if prelaunch {
            query = query.str("status", "PreLaunch");
        }
        if let Some(cursor) = cursor {
            query = query.str("cursor", cursor);
        }
        // Invalid options never send; every observer fails now, not at expiry.
        if let Some(error) = self.config_error.clone() {
            let error = VenueError::new(error)
                .kind(ErrorKind::InvalidInput)
                .outcome(safe_cex_engine::Outcome::NotSent);
            self.fail_refresh(cx, error);
            return;
        }
        let walk = self
            .market_refresh
            .active
            .as_ref()
            .expect("generation checked");
        let leg = match cx.http_leg_context(walk.execution.context(), refresh_policy()) {
            Ok(leg) => leg,
            Err(error) => {
                self.fail_refresh(cx, error.venue_error());
                return;
            }
        };
        let rest = Rest::get("/v5/market/instruments-info", query).streamed();
        let url = format!("{}{}?{}", self.paths.rest, rest.path, rest.payload);
        let pending = Pending {
            category: self.category,
            rest,
            then: Then::RefreshMarkets(Page {
                generation,
                leg: leg.clone(),
                prelaunch,
                markets: Vec::new(),
                classifications: HashMap::new(),
                derivatives: HashMap::new(),
                order_caps: HashMap::new(),
                rejected: false,
            }),
            read: None,
        };
        match cx.request_managed_with_headers(
            leg,
            None,
            Method::Get,
            url,
            self.public_headers(),
            None,
            pending,
        ) {
            Ok(request) => cx.stream_response(request, ArrayAt::Path(MARKETS_PATH)),
            Err((_, error)) => self.fail_refresh(cx, error.venue_error()),
        }
    }
    pub(crate) fn refresh_item(
        &mut self,
        store: &mut safe_cex_engine::Store,
        page: &mut Page,
        item: &str,
    ) {
        if self
            .market_refresh
            .active
            .as_ref()
            .is_none_or(|walk| walk.generation != page.generation)
        {
            return;
        }
        let Ok(row) = decode_instrument(item) else {
            page.rejected = true;
            return;
        };
        if !self
            .variant
            .keeps_linear_row(&row.quote_coin, &row.contract_type, &row.status)
        {
            return;
        }
        if self.category == Category::Option && row.status != "Trading" {
            return;
        }
        let product = derivative_from_wire(&row, self.category);
        if self.category == Category::Option
            && (row.base_coin.trim().is_empty()
                || row.quote_coin.trim().is_empty()
                || product.as_ref().is_none_or(|product| {
                    product
                        .expiry
                        .is_none_or(|expiry| !expiry.is_finite() || expiry <= 0.0)
                        || product
                            .settlement_asset
                            .as_deref()
                            .is_none_or(|asset| asset.trim().is_empty())
                }))
        {
            // A malformed Trading option is not evidence that it was delisted.
            // Refuse the walk before replacing any known option terms.
            page.rejected = true;
            return;
        }
        let market = market_from_wire(&row, self.variant, self.category);
        if market.symbol.is_empty() || !market.precision.is_tradable() {
            page.rejected = true;
            return;
        }
        page.classifications
            .insert(market.symbol.clone(), classification_from_wire(&row));
        let value = min_order_value(&row);
        // The commit skips `set_markets` for equal rows, which do not hold this value.
        if self.min_order_value.insert(market.symbol.clone(), value) != Some(value) {
            store.order_minimums_changed();
        }
        if !self.variant.is_spot()
            && let Some(caps) = OrderCaps::from_wire(&row)
        {
            page.order_caps.insert(market.symbol.clone(), caps);
        }
        if let Some(product) = product {
            page.derivatives.insert(market.symbol.clone(), product);
        }
        page.markets.push(market);
    }
    pub(crate) fn refresh_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        page: Page,
        response: Response<'_>,
    ) {
        // Publication gate before any native state or Store change.
        if self.market_refresh.active.as_ref().is_none_or(|walk| {
            walk.generation != page.generation
                || cx
                    .validate_execution_read_delivery(&walk.execution, &page.leg)
                    .is_err()
        }) {
            return;
        }
        let pause = venue_rate_limit_pause_ms(&response, cx.protocol_now());
        self.discovery_paused_until = self.discovery_paused_until.max(cx.now + pause);
        if venue_error(&response).is_some() {
            // The table's kind and native code; a discovery pause is a rate limit.
            let mut error = crate::read_refusal(&response, "").expect("a venue error");
            if pause > 0.0 {
                error.kind = Some(ErrorKind::RateLimited);
            }
            self.fail_refresh(cx, error);
            return;
        }
        let envelope = match serde_json::from_str::<Envelope>(response.body) {
            Ok(envelope)
                if envelope.code == 0
                    && !page.rejected
                    && envelope
                        .result
                        .category
                        .as_deref()
                        .is_none_or(|category| category == self.paths.category) =>
            {
                envelope
            }
            _ => {
                self.fail_refresh(
                    cx,
                    VenueError::new("Malformed Bybit market refresh response")
                        .kind(ErrorKind::Internal),
                );
                return;
            }
        };
        let walk = self
            .market_refresh
            .active
            .as_mut()
            .expect("generation checked");
        let list = walk
            .lists
            .get_mut(&(self.category, page.prelaunch))
            .expect("enabled category");
        if list.finished {
            return;
        }
        list.pages += 1;
        list.markets.extend(page.markets);
        list.classifications.extend(page.classifications);
        list.derivatives.extend(page.derivatives);
        list.order_caps.extend(page.order_caps);
        let cursor = envelope
            .result
            .next_page_cursor
            .filter(|cursor| !cursor.is_empty());
        // Native spot instruments have no pagination, even if a gateway echoes a cursor.
        if let Some(cursor) = cursor.filter(|_| self.category != Category::Spot) {
            if list.pages >= MAX_PAGES || !list.cursors.insert(cursor.clone()) {
                self.fail_refresh(
                    cx,
                    VenueError::new("Bybit market refresh pagination did not progress")
                        .kind(ErrorKind::Internal),
                );
                return;
            }
            self.request_refresh_page(cx, page.generation, page.prelaunch, Some(&cursor));
            return;
        }
        list.finished = true;
        if walk.lists.values().all(|list| list.finished) {
            self.commit_refresh(cx);
        }
    }
    pub(crate) fn refresh_failed(&mut self, cx: &mut Cx<'_, Pending>, page: Page, message: &str) {
        if self
            .market_refresh
            .active
            .as_ref()
            .is_some_and(|walk| walk.generation == page.generation)
        {
            self.fail_refresh(cx, VenueError::new(message).kind(ErrorKind::Network));
        }
    }
    fn fail_refresh(&mut self, cx: &mut Cx<'_, Pending>, error: VenueError) {
        let retry_options =
            self.market_refresh.active.is_some() && self.category_enabled(Category::Option);
        self.end_walk(cx, error);
        if retry_options {
            self.arm_option_timer(cx, OPTION_RETRY_MS);
        }
    }

    fn end_walk(&mut self, cx: &mut Cx<'_, Pending>, error: VenueError) {
        if let Some(timer) = self.market_refresh.walk_timer.take() {
            cx.clear_timer(timer);
        }
        if let Some(walk) = self.market_refresh.active.take() {
            // An already-ended execution has no owner left to fail.
            let _ = cx.abort_execution(&walk.execution, error);
            if let Some(background) = walk.background {
                let _ = cx.finish_http_context(&background);
            }
        }
    }
    fn commit_refresh(&mut self, cx: &mut Cx<'_, Pending>) {
        let mut walk = self.market_refresh.active.take().expect("completed walk");
        let (current, kept): (Vec<Market>, Vec<Market>) = cx
            .store
            .markets()
            .iter()
            .cloned()
            .partition(|market| self.is_option(&market.symbol));
        // An option walk keeps every other category's rows, metadata and catalogue.
        let options = walk.reach == Reach::Options;
        let mut catalogs = take_if(options, &mut self.catalogs);
        let mut classifications = take_if(options, &mut self.classification);
        let mut derivatives = take_if(options, &mut self.derivatives);
        let mut order_caps = take_if(options, &mut self.order_caps);
        let mut markets = if options { kept } else { Vec::new() };
        let mut listed_options = None;
        for category in self.categories() {
            if !walk.lists.contains_key(&(category, false)) {
                continue;
            }
            let mut rows = Vec::<Market>::new();
            let mut indices = HashMap::new();
            for &prelaunch in statuses(category) {
                let list = walk
                    .lists
                    .get_mut(&(category, prelaunch))
                    .expect("completed category");
                for market in std::mem::take(&mut list.markets) {
                    if let Some(&index) = indices.get(&market.symbol) {
                        rows[index] = market;
                    } else {
                        indices.insert(market.symbol.clone(), rows.len());
                        rows.push(market);
                    }
                }
                classifications.extend(std::mem::take(&mut list.classifications));
                derivatives.extend(std::mem::take(&mut list.derivatives));
                order_caps.extend(std::mem::take(&mut list.order_caps));
            }
            if category == Category::Option {
                listed_options = Some(rows);
            } else {
                catalogs.insert(category, rows.clone());
                markets.extend(rows);
            }
        }
        let listed = listed_options.is_some();
        let listed_options = listed_options.unwrap_or_default();
        // An option walk keeps the other rows it found, so only its own listing can be empty.
        let empty = listed_options.is_empty() && (options || markets.is_empty());
        // An outage can answer an empty listing; it never expires every option, even
        // when the expiry timer already turned the last listed one inactive.
        let unlisted = listed && listed_options.is_empty() && !current.is_empty();
        if empty || unlisted {
            let error = VenueError::new("Bybit market refresh returned an empty catalogue")
                .kind(ErrorKind::VenueUnavailable);
            if options {
                self.catalogs = catalogs;
                self.classification = classifications;
                self.derivatives = derivatives;
                self.order_caps = order_caps;
            }
            self.market_refresh.active = Some(walk);
            self.fail_refresh(cx, error);
            return;
        }
        if listed {
            catalogs.insert(Category::Option, listed_options.clone());
        }
        // Options append and expire in place, so no held option loses its market.
        let merged = option_listing::merge(&current, listed_options, |_| true);
        // An expired row keeps the terms and metadata it was listed with.
        for market in &merged.markets {
            if derivatives.contains_key(&market.symbol) {
                continue;
            }
            if let Some(product) = self.derivatives.get(&market.symbol) {
                derivatives.insert(market.symbol.clone(), product.clone());
            }
            if let Some(row) = self.classification.get(&market.symbol) {
                classifications.insert(market.symbol.clone(), row.clone());
            }
            if let Some(caps) = self.order_caps.get(&market.symbol) {
                order_caps.insert(market.symbol.clone(), *caps);
            }
        }
        markets.extend(merged.markets);
        // Capture at commit, so concurrent account fee/settings changes win over stale discovery.
        for market in cx.store.markets() {
            let fees = self
                .market_refresh
                .fees
                .entry(market.symbol.clone())
                .or_default();
            if market.taker_fee.is_some() {
                fees.0 = market.taker_fee;
            }
            if market.maker_fee.is_some() {
                fees.1 = market.maker_fee;
            }
        }
        for market in &mut markets {
            if let Some(&(taker, maker)) = self.market_refresh.fees.get(&market.symbol) {
                market.taker_fee = taker;
                market.maker_fee = maker;
            }
        }
        let old: HashSet<_> = cx
            .store
            .markets()
            .iter()
            .map(|market| market.symbol.clone())
            .collect();
        let added: Vec<_> = markets
            .iter()
            .filter(|market| !old.contains(&market.symbol))
            .map(|market| market.symbol.clone())
            .collect();
        if markets.as_slice() != cx.store.markets() {
            cx.store.set_markets(markets);
        }
        // Store settings are already keyed by symbol, including removed markets.
        // set_markets preserves them; do not replace that financial cache.
        publish_product_metadata(cx.store, &classifications, &derivatives);
        for symbol in &added {
            cx.store.ensure_ticker(symbol);
        }
        self.catalogs = catalogs;
        self.classification = classifications;
        self.derivatives = derivatives;
        self.order_caps = order_caps;
        if options {
            // A delivered future leaves on the interest syncs it always did; removing a
            // non-option row here would close every shared-feed client on the option schedule.
            let now = cx.protocol_now();
            self.expire_options(cx, now);
        } else {
            self.drop_delivered_markets(cx);
        }
        self.published_catalogs = self.catalogs.len();
        let selected = self.category;
        for category in self.categories() {
            self.select_category(category);
            // A dropped market takes its retired topics with it, so a relisting
            // subscribes afresh; a still-listed one stays retired.
            let listed = &self.catalogs[&category];
            self.public.refused_topics.retain(|topic| {
                topic
                    .rsplit_once('.')
                    .is_some_and(|(_, symbol)| listed.iter().any(|m| m.symbol == symbol))
            });
            let topics = added
                .iter()
                .filter(|symbol| self.owns_symbol(symbol))
                .map(|symbol| format!("tickers.{symbol}"))
                .collect::<Vec<_>>();
            if options {
                self.publish_public_interests(cx);
            } else {
                self.subscribe(cx, "subscribe", &topics);
            }
        }
        self.select_category(selected);
        if let Some(timer) = self.market_refresh.walk_timer.take() {
            cx.clear_timer(timer);
        }
        let _ = cx.complete_execution(&walk.execution, |_| Ok("null".into()));
        if let Some(background) = walk.background {
            let _ = cx.finish_http_context(&background);
        }
        if listed {
            self.options_listed(cx);
        }
    }

    /// An option row, listed or expired: its product is a call or a put.
    pub(crate) fn is_option(&self, symbol: &str) -> bool {
        self.derivatives
            .get(symbol)
            .is_some_and(|product| product.kind != ProductKind::Future)
    }
}

fn take_if<K, V>(take: bool, map: &mut HashMap<K, V>) -> HashMap<K, V> {
    if take {
        std::mem::take(map)
    } else {
        HashMap::new()
    }
}

fn refresh_policy() -> Policy {
    Policy {
        operation: Operation::Read,
        credential: None,
        timeout_ms: DEADLINE_MS,
        pacing: None,
        retry: RetryPolicy::Never,
    }
}
