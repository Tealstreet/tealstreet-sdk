//! TS: the currency half of enforcedRiskAutoStopState.ts (TEAL-1135). A trade's saved max loss is money of one
//! currency: it is never read in another, and one saved with none never loosens a stop or admits risk by itself.

use safe_cex_num::sizing::get_margin_currency;

use super::maintainer::{Pricing, loosens};
use super::state::{AutoStopState, HostPosition, side_name};
use crate::currency::{is_dollar_currency, risk_currency_of};
use crate::settings::{AccountPolicy, EnforcedPolicy, MaxLoss, frozen_max_loss_for};
use crate::types::{AutoStopOrRefused, Book, PerSide, PositionSide};

/// TS: sameMoney.
fn same_money(a: &str, b: &str) -> bool {
    a == b || (is_dollar_currency(a) && is_dollar_currency(b))
}

/// TS: isMarginedInCoin.
fn margined_in_coin(book: &Book) -> bool {
    let market = &book.ctx.market;
    !is_dollar_currency(get_margin_currency(Some(market), &market.quote))
}

fn on_side(sides: Option<PerSide>, side: PositionSide) -> Option<f64> {
    sides.and_then(|sides| match side {
        PositionSide::Long => sides.long,
        PositionSide::Short => sides.short,
    })
}

fn without_side(book: &Book, side: PositionSide) -> Book {
    let mut out = book.clone();
    if let Some(sides) = &mut out.frozen_max_loss {
        match side {
            PositionSide::Long => sides.long = None,
            PositionSide::Short => sides.short = None,
        }
    }
    out
}

/// One symbol as the saved max loss is judged on it.
#[derive(Clone, Copy)]
pub struct SavedMaxLoss<'a> {
    pub pricing: &'a dyn Pricing,
    pub account: &'a str,
    pub symbol: &'a str,
    /// The store's rows, for this symbol's liquidation prices.
    pub positions: &'a [HostPosition],
    pub now: f64,
}

impl AutoStopState {
    /// TS: frozenCurrency. `None` on a record from before it was saved.
    fn frozen_currency(&self, account: &str, symbol: &str, side: PositionSide) -> Option<&str> {
        self.frozen_side(account, symbol, side)?
            .get("currency")?
            .as_str()
    }

    /// TS: frozenMaxLossOf. TS default: `includeResting` false. With `currency`, the one the side is priced in
    /// now, a record saved in another does not count.
    pub fn frozen_max_loss_of(
        &self,
        account: &str,
        symbol: &str,
        max_loss: &MaxLoss,
        include_resting: bool,
        currency: Option<&str>,
    ) -> PerSide {
        let read = |side: PositionSide| {
            let of_other_money = self
                .frozen_currency(account, symbol, side)
                .zip(currency)
                .is_some_and(|(saved, now)| !same_money(saved, now));
            if of_other_money || (!include_resting && self.is_resting_record(account, symbol, side))
            {
                None
            } else {
                frozen_max_loss_for(Some(self.frozen()), account, symbol, side, max_loss)
            }
        };
        PerSide {
            long: read(PositionSide::Long),
            short: read(PositionSide::Short),
        }
    }

    /// TS: savedMaxLossUnreadable. The side's record has no currency and its coin's balance cannot be read now to
    /// price it beside: 0.002 BTC read as $0.002 would stop at the entry. A missing row is no finite balance, or a
    /// 0 in dollars (Binance COIN-M on the web).
    pub fn saved_max_loss_unreadable(
        &self,
        book: &Book,
        account: &str,
        symbol: &str,
        side: PositionSide,
    ) -> bool {
        let AccountPolicy::Enforced(policy) = &book.policy else {
            return false;
        };
        let readable = book.adjusted_balance.is_finite()
            && !(book.ctx.balance_in_quote && book.adjusted_balance == 0.0);
        margined_in_coin(book)
            && !readable
            && self.frozen_currency(account, symbol, side).is_none()
            && frozen_max_loss_for(Some(self.frozen()), account, symbol, side, &policy.max_loss)
                .is_some()
    }

    /// TS: withSavedMaxLoss. The book with the max loss as saved, and any learned band (TEAL-643).
    fn with_saved_max_loss(
        &self,
        book: &Book,
        policy: &EnforcedPolicy,
        account: &str,
        symbol: &str,
        include_resting: bool,
    ) -> Book {
        let currency = risk_currency_of(&book.ctx);
        let max_loss = &policy.max_loss;
        let frozen =
            self.frozen_max_loss_of(account, symbol, max_loss, include_resting, Some(&currency));
        let saved = Book {
            frozen_max_loss: Some(self.without_unshown_trades(frozen, book, account, symbol)),
            ..book.clone()
        };
        self.with_learned_auto_stop_band(saved, account, symbol)
    }

    /// TS: withFrozenMaxLoss. TS default: `includeResting` false. While auto stop loss is on, the book with each
    /// side's max loss frozen, or without it where the current one is to be used.
    pub fn with_frozen_max_loss(
        &self,
        book: &Book,
        of: SavedMaxLoss<'_>,
        include_resting: bool,
    ) -> Book {
        match &book.policy {
            AccountPolicy::Enforced(policy) if self.auto_stop_setting_on(of.account) => {
                let saved =
                    self.with_saved_max_loss(book, policy, of.account, of.symbol, include_resting);
                self.with_unlabelled_records_checked(book, saved, of)
            }
            _ => book.clone(),
        }
    }

    /// TS: withUnlabelledRecordsChecked. A record without its currency, on a market margined in a coin, may be
    /// dollars read as the coin or the reverse: the side takes the saved or the current max loss, whichever stop is
    /// nearer the market, and the smaller of the two where the current one has no stop.
    fn with_unlabelled_records_checked(
        &self,
        book: &Book,
        saved_book: Book,
        of: SavedMaxLoss<'_>,
    ) -> Book {
        let (account, symbol) = (of.account, of.symbol);
        if !margined_in_coin(book) {
            return saved_book;
        }
        let mut checked = saved_book;
        for side in [PositionSide::Long, PositionSide::Short] {
            let Some(saved) = on_side(checked.frozen_max_loss, side) else {
                continue;
            };
            if self.frozen_currency(account, symbol, side).is_some() {
                continue;
            }
            let current = without_side(&checked, side);
            if self.saved_max_loss_unreadable(book, account, symbol, side)
                || self.current_is_nearer(&checked, &current, saved, side, of)
            {
                checked = current;
            }
        }
        checked
    }

    fn current_is_nearer(
        &self,
        checked: &Book,
        current: &Book,
        saved: f64,
        side: PositionSide,
        of: SavedMaxLoss<'_>,
    ) -> bool {
        let SavedMaxLoss {
            pricing,
            account,
            symbol,
            positions,
            now,
        } = of;
        let positions: Vec<HostPosition> = positions
            .iter()
            .filter(|row| row.position.symbol == symbol)
            .cloned()
            .collect();
        // no exchange name, so a trader's Full stop stays out: the opening and the standing stop must pick the same
        let priced = self.core_book_of(checked, account, symbol, side, None, now);
        let options =
            self.auto_stop_options_of(account, &checked.orders, &positions, symbol, side, now);
        let frozen = pricing.auto_stop_price(&priced, side, &options);
        let unfrozen = Book {
            frozen_max_loss: None,
            ..priced
        };
        match (pricing.auto_stop_price(&unfrozen, side, &options), frozen) {
            (AutoStopOrRefused::Price(at), AutoStopOrRefused::Price(frozen))
                if at.price != frozen.price =>
            {
                loosens(side, Some(at.price), frozen.price)
            }
            (AutoStopOrRefused::Price(_), frozen)
                if !matches!(frozen, AutoStopOrRefused::Price(_)) =>
            {
                true
            }
            // no room on the current one, or the same stop on both: no risk is admitted on the saved number alone
            _ => {
                pricing
                    .read_budget(current, side)
                    .map_or(0.0, |budget| budget.max_loss)
                    < saved
            }
        }
    }

    /// TS: savedMaxLossBook. The book at the side's saved max loss, where the record has no currency and
    /// [`Self::with_frozen_max_loss`] may have set it aside. Only for a stop where the current max loss has none.
    pub fn saved_max_loss_book(
        &self,
        book: &Book,
        account: &str,
        symbol: &str,
        side: PositionSide,
        include_resting: bool,
    ) -> Option<Book> {
        let AccountPolicy::Enforced(policy) = &book.policy else {
            return None;
        };
        if !self.auto_stop_setting_on(account)
            || !margined_in_coin(book)
            || self.frozen_currency(account, symbol, side).is_some()
            || self.saved_max_loss_unreadable(book, account, symbol, side)
        {
            return None;
        }
        let saved = self.with_saved_max_loss(book, policy, account, symbol, include_resting);
        on_side(saved.frozen_max_loss, side)
            .is_some()
            .then_some(saved)
    }

    /// Rust only: a side of the symbol has a max loss saved with no currency, so what its coin's balance reads
    /// matters whatever the max loss is.
    pub fn saved_without_currency(&self, account: &str, symbol: &str) -> bool {
        [PositionSide::Long, PositionSide::Short]
            .iter()
            .any(|side| {
                self.frozen_side(account, symbol, *side).is_some()
                    && self.frozen_currency(account, symbol, *side).is_none()
            })
    }

    /// TS: noteOwnStopPrice (TEAL-1162). Where auto stop loss's own nearest stop for the open trade
    /// rests, or was last written. It lives with the trade's record, so it ends with the trade.
    pub(super) fn note_own_stop_price(
        &mut self,
        account: &str,
        symbol: &str,
        side: PositionSide,
        price: f64,
    ) {
        let key = (account.to_owned(), symbol.to_owned(), side_name(side));
        if let Some(watch) = self.closed_trades.get_mut(&key) {
            watch.last_stop = Some(price);
        }
    }

    pub(super) fn last_own_stop_price(
        &self,
        account: &str,
        symbol: &str,
        side: PositionSide,
    ) -> Option<f64> {
        let key = (account.to_owned(), symbol.to_owned(), side_name(side));
        self.closed_trades.get(&key)?.last_stop
    }
}
