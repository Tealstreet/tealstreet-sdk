//! After a classic entry's price or size edit: does it still carry its stop loss and take profit?
//! The edit leaves them out, which Bitget documents as "the original value will be kept". That is
//! not proven, so the new order is read back, and one Bitget dropped is set again.
use super::*;
use crate::wire::OrderRow;
use safe_cex_engine::log::code;
use safe_cex_engine::{Level, Store};
use serde_json::value::RawValue;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum EditRead {
    /// The open-orders list.
    Listed,
    /// The order's own detail, once the list no longer has it.
    Detail,
    /// The stops and take profits on the position.
    Plans,
}

#[derive(Clone, Copy, PartialEq)]
enum Found {
    Unconfirmed,
    Kept,
    SetAgain,
    OnPosition,
    NotSet,
}

/// The edit Bitget accepted, until its stops are settled.
pub(super) struct Edited {
    id: String,
    /// When the stored row is from, if it is the one the edit itself left.
    committed: f64,
    /// The legs it must still carry, as they go back.
    legs: Vec<Order>,
    dropped: Vec<OrderType>,
    /// Those to go on the position, until each is accepted.
    placing: Vec<OrderType>,
    /// Those Bitget refused there.
    unplaced: Vec<OrderType>,
    /// Those the new order showed first and then no longer had.
    gone: Vec<OrderType>,
    before: Before,
    /// When Bitget took the edit, by its own clock.
    taken: Option<f64>,
    /// The least it was seen filled.
    least_filled: f64,
    filled: f64,
    /// Times the position's stops were read again because more had filled.
    filled_on: u8,
    /// What the largest stop that goes on the position covers.
    placed: f64,
    found: Found,
    sent_again: bool,
    /// Bitget refused to set them again.
    refused: bool,
    listed_twice: bool,
    /// The edit's own result; a stop placed here is not part of it.
    ids: usize,
}

/// How often more may fill before the position's stops are taken as read.
const FILLED_ON: u8 = 3;

type Stops = [Option<f64>; 2];

/// The entry as the edit found it.
pub(super) struct Before {
    id: String,
    stops: Stops,
    filled: f64,
}

/// One listed order, whether its row names both fields, and when Bitget created it.
struct Listed {
    order: Order,
    told: bool,
    created: Option<f64>,
}

impl crate::account::Account {
    pub(crate) fn note_shown(&mut self, id: &str, stops: Stops) {
        let shown = self.presets_shown.entry(id.to_owned()).or_default();
        for (shown, stop) in shown.iter_mut().zip(stops) {
            *shown = stop.or(*shown);
        }
    }
}

fn stops_of(order: &Order) -> Stops {
    [order.stop_loss, order.take_profit]
}

fn index(kind: OrderType) -> usize {
    usize::from(kind == OrderType::TakeProfit)
}

impl Edited {
    fn note_filled(&mut self, filled: f64) {
        self.least_filled = self.least_filled.min(filled);
        self.filled = filled;
    }

    /// Whether its filled size is the new order's alone. Seen less filled than the entry was before
    /// the edit, it counts from 0.
    fn own_fills(&self) -> bool {
        self.before.filled == 0.0 || self.least_filled < self.before.filled
    }

    fn words(&self, kinds: &[OrderType]) -> String {
        let legs: Vec<_> = (self.legs.iter())
            .filter(|leg| kinds.contains(&leg.kind))
            .map(|leg| {
                let name = ["stop loss", "take profit"][index(leg.kind)];
                format!("{name} at {}", num::format(leg.price))
            })
            .collect();
        legs.join(" and ")
    }

    fn all(&self) -> Vec<OrderType> {
        self.legs.iter().map(|leg| leg.kind).collect()
    }
}

impl BitgetFutures {
    /// The entry when Bitget took the edit: a change that reached us meanwhile counts.
    pub(super) fn before_edit(&self, store: &Store, job: &Job, id: &str) -> Before {
        let now = store.last_known_order(id);
        let original = job.original.as_ref();
        Before {
            id: id.to_owned(),
            stops: (now.filter(|order| order.status == OrderStatus::Open))
                .or(original)
                .map_or([None; 2], stops_of),
            filled: [now, original]
                .map(|order| order.map_or(0.0, |order| order.filled))
                .into_iter()
                .fold(0.0, f64::max),
        }
    }

    /// A page sees no messages of Bitget's, only the rows its source made of them.
    pub(crate) fn framed_stops_shown(&mut self, store: &Store) {
        let Some(job) = self.trading.active.as_ref() else {
            return;
        };
        for order in store.orders() {
            let own = (job.edited.as_ref()).is_some_and(|edited| {
                edited.id == order.id && edited.committed == order.last_update
            });
            if order.kind == OrderType::Limit && stops_of(order) != [None; 2] && !own {
                self.account.note_shown(&order.id, stops_of(order));
            }
        }
    }

    pub(super) fn check_edit(
        &self,
        store: &Store,
        job: &mut Job,
        next: &str,
        presets: &[Order],
        before: Before,
    ) {
        let amount = store.order(next).map(|order| order.amount);
        let legs: Vec<_> = (presets.iter().filter(|leg| is_preset_child(leg)))
            .filter_map(|leg| {
                let mut leg = leg.clone();
                leg.price = before.stops[index(leg.kind)]?;
                leg.id = format!(
                    "{next}{}",
                    ["__stop_loss", "__take_profit"][index(leg.kind)]
                );
                leg.parent_id = Some(next.to_owned());
                leg.status = OrderStatus::Open;
                leg.amount = amount.unwrap_or(leg.amount);
                Some(leg)
            })
            .collect();
        let Some(first) = legs.first() else {
            return;
        };
        job.calls
            .push_back(Planned::edit_read(EditRead::Listed, next, &first.symbol));
        job.edited = Some(Box::new(Edited {
            id: next.to_owned(),
            committed: store.order(next).map_or(0.0, |order| order.last_update),
            legs,
            dropped: Vec::new(),
            placing: Vec::new(),
            unplaced: Vec::new(),
            gone: Vec::new(),
            before,
            taken: job.edit_taken,
            least_filled: f64::INFINITY,
            filled: 0.0,
            filled_on: 0,
            placed: 0.0,
            found: Found::Unconfirmed,
            sent_again: false,
            refused: false,
            listed_twice: false,
            ids: job.ids.len(),
        }));
    }

    pub(super) fn edit_read_answered(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut job: Job,
        request: &Request,
        response: &Response<'_>,
    ) {
        if let Effect::EditCheck { read, .. } = &request.call.effect
            && let Some(mut edited) = job.edited.take()
        {
            let body = if response.status == 200 {
                response.body
            } else {
                ""
            };
            match read {
                EditRead::Listed => self.edit_listed(cx, &mut job, &mut edited, request, body),
                EditRead::Detail => self.edit_detail(cx, &mut job, &mut edited, body),
                EditRead::Plans => self.edit_plans(cx, &mut job, &mut edited, body),
            }
            job.edited = Some(edited);
        }
        self.drive(cx, job, At::Data(&request.slot, &request.context));
    }

    fn edit_listed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        edited: &mut Edited,
        request: &Request,
        body: &str,
    ) {
        edited.found = Found::Unconfirmed;
        let symbol = edited.legs[0].symbol.clone();
        let Some(rows) = self.rows(cx, body) else {
            return;
        };
        let Some(Listed {
            order: entry, told, ..
        }) = rows.into_iter().find(|row| row.order.id == edited.id)
        else {
            job.calls
                .push_back(Planned::edit_read(EditRead::Detail, &edited.id, &symbol));
            return;
        };
        // A message that came after this read was sent is newer than the list.
        let newer = self.order_revision(&entry.id) > request.stream_revision;
        let now = match cx.store.order(&entry.id) {
            Some(order) if newer && !self.presets_unread(&entry.id) => stops_of(order),
            _ if told => stops_of(&entry),
            // A row that does not name them says nothing of them.
            _ => return,
        };
        edited.note_filled(entry.filled);
        if !newer {
            // The stored row was copied from the one the edit replaced, fills and all.
            let inverse = self.inverse();
            let legs = edited.legs.iter().map(|leg| &leg.id);
            for id in legs.chain([&entry.id]) {
                cx.store.update_order(id, |order| {
                    order.filled = entry.filled;
                    amend_remaining(order, inverse);
                });
            }
        }
        let missing = self.missing(edited, now);
        edited.gone = self.gone(edited, now, &missing);
        if missing.is_empty() {
            // What the store holds already also knows each trigger price type, which the list may not name.
            let told = (cx.store.order(&entry.id)).is_some_and(|order| stops_of(order) == now);
            if !newer && (!told || self.presets_unread(&entry.id)) {
                self.take_presets(cx, &entry, body);
            }
            for leg in (edited.legs.iter()).filter(|leg| edited.dropped.contains(&leg.kind)) {
                if cx.store.order(&leg.id).is_none() {
                    let mut leg = leg.clone();
                    (leg.filled, leg.remaining) = (entry.filled, entry.remaining);
                    cx.store.upsert_order(leg);
                }
            }
            edited.found = if edited.dropped.is_empty() {
                Found::Kept
            } else {
                Found::SetAgain
            };
            // What had filled before they were set again is on the position without them.
            if !edited.dropped.is_empty() && edited.filled > 0.0 {
                edited.found = Found::Unconfirmed;
                job.calls
                    .push_back(Planned::edit_read(EditRead::Plans, &edited.id, &symbol));
            }
            return;
        }
        if edited.sent_again {
            edited.found = Found::NotSet;
            return;
        }
        edited.sent_again = true;
        edited.dropped.clone_from(&missing);
        // Bitget cancels the one that a stops-only edit leaves out, so both are named.
        let mut stops = now;
        for leg in (edited.legs.iter()).filter(|leg| missing.contains(&leg.kind)) {
            stops[index(leg.kind)] = Some(leg.price);
        }
        let payload = self
            .classic(cx, &symbol)
            .and_then(|payload| Ok((payload, mint(cx)?)));
        let Ok((mut payload, client)) = payload else {
            edited.found = Found::NotSet;
            return;
        };
        payload.order_id = Some(edited.id.clone());
        payload.new_client_oid = Some(client);
        payload.new_preset_stop_loss_price = stops[0].map(num::format);
        payload.new_preset_stop_surplus_price = stops[1].map(num::format);
        // Only rows as they are now: one that changes before this goes out stops it.
        let sources: Vec<_> = (cx.store.orders().iter())
            .filter(|order| order.status == OrderStatus::Open && native_id(order) == edited.id)
            .cloned()
            .collect();
        if sources.is_empty() {
            // It ended meanwhile.
            job.calls
                .push_back(Planned::edit_read(EditRead::Detail, &edited.id, &symbol));
            return;
        }
        let mut updated = sources.clone();
        for row in &mut updated {
            [row.stop_loss, row.take_profit] = stops;
            if is_preset_child(row) {
                row.price = stops[index(row.kind)].unwrap_or(row.price);
            }
        }
        job.calls.push_back(Planned {
            path: paths::MODIFY_ORDER,
            payload,
            effect: Effect::ProtectiveAmend {
                sources,
                updated,
                cleared: Vec::new(),
            },
        });
        job.calls
            .push_back(Planned::edit_read(EditRead::Listed, &edited.id, &symbol));
    }

    /// The legs the new order showed first and no longer has: the trader may have removed them, so
    /// they are told and not put back.
    fn gone(&self, edited: &Edited, now: Stops, missing: &[OrderType]) -> Vec<OrderType> {
        (edited.all().into_iter())
            .filter(|kind| now[index(*kind)].is_none() && !missing.contains(kind))
            .collect()
    }

    /// The legs `now` lacks, without those `gone` names.
    fn missing(&self, edited: &Edited, now: Stops) -> Vec<OrderType> {
        let shown = self.account.presets_shown.get(&edited.id);
        (edited.legs.iter())
            .filter(|leg| now[index(leg.kind)].is_none())
            .filter(|leg| match edited.sent_again {
                true => edited.dropped.contains(&leg.kind),
                false => shown.is_none_or(|shown| shown[index(leg.kind)].is_none()),
            })
            .map(|leg| leg.kind)
            .collect()
    }

    fn edit_detail(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        edited: &mut Edited,
        body: &str,
    ) {
        edited.found = Found::Unconfirmed;
        let detail = serde_json::from_str::<Envelope<OrderRow<'_>>>(body)
            .ok()
            .and_then(|envelope| envelope.checked().ok())
            .and_then(|row| Some((self.map_order(cx, &row).ok()?, row.names_presets())));
        let Some((entry, told)) = detail
            .and_then(|(orders, told)| Some((orders.into_iter().next()?, told)))
            .filter(|(entry, _)| entry.id == edited.id)
        else {
            return;
        };
        let symbol = entry.symbol.clone();
        if entry.status == OrderStatus::Open {
            if edited.refused {
                edited.found = Found::NotSet;
            } else if !edited.listed_twice {
                edited.listed_twice = true;
                job.calls
                    .push_back(Planned::edit_read(EditRead::Listed, &edited.id, &symbol));
            }
            return;
        }
        edited.note_filled(entry.filled);
        if edited.filled <= 0.0 {
            // Cancelled unfilled: there is nothing left to protect.
            if entry.status == OrderStatus::Canceled {
                edited.found = Found::Kept;
                edited.dropped.clear();
            }
            return;
        }
        if told && edited.dropped.is_empty() {
            let now = stops_of(&entry);
            edited.dropped = self.missing(edited, now);
            edited.gone = self.gone(edited, now, &edited.dropped);
            if edited.dropped.is_empty() {
                edited.found = Found::Kept;
                return;
            }
        }
        job.calls
            .push_back(Planned::edit_read(EditRead::Plans, &edited.id, &symbol));
    }

    fn edit_plans(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        edited: &mut Edited,
        body: &str,
    ) {
        /// A full page may leave one out.
        const PAGE_LIMIT: usize = 100;
        edited.found = Found::Unconfirmed;
        let Some(rows) = self.rows(cx, body).filter(|rows| rows.len() < PAGE_LIMIT) else {
            return;
        };
        // Fills since the order was read have their own stops in this answer, so count them too.
        let filled = (cx.store.last_known_order(&edited.id)).map_or(0.0, |order| order.filled);
        if filled > edited.filled {
            if edited.filled_on < FILLED_ON {
                edited.note_filled(filled);
                edited.filled_on += 1;
                let symbol = &edited.legs[0].symbol;
                job.calls
                    .push_back(Planned::edit_read(EditRead::Plans, &edited.id, symbol));
            }
            return;
        }
        // The last of it may have reached us only after the edit.
        if let Some(before) = cx.store.last_known_order(&edited.before.id) {
            edited.before.filled = edited.before.filled.max(before.filled);
        }
        let lot = (cx.store.market(&edited.legs[0].symbol)).map_or(0.0, |m| m.precision.amount);
        let like = |leg: &Order| {
            let (kind, side, price) = (leg.kind, leg.side, leg.price);
            let symbol = leg.symbol.clone();
            rows.iter().filter(move |row| {
                let plan = &row.order;
                (plan.kind, plan.side, plan.price) == (kind, side, price) && plan.symbol == symbol
            })
        };
        let whole = |leg: &Order| like(leg).any(|row| row.order.amount == 0.0);
        // Whether each one is from after the edit, and so for what the new order filled.
        let after = |row: &Listed| Some(row.created? >= edited.taken?);
        // Each part that fills can have a stop of its own. One for the whole position covers all.
        let bare_size = |leg: &Order| -> Option<f64> {
            if whole(leg) {
                return Some(0.0);
            }
            let mut covered = 0.0;
            for row in like(leg) {
                if after(row)? {
                    covered += row.order.amount;
                }
            }
            Some(floor_lot((edited.filled - covered).max(0.0), lot))
        };
        let proven = !edited.dropped.is_empty();
        let sizes: Option<Vec<_>> = (edited.legs.iter())
            .filter(|leg| !proven || edited.dropped.contains(&leg.kind))
            .map(|leg| Some((leg.clone(), bare_size(leg)?)))
            .collect();
        let Some(mut bare) = sizes else {
            return;
        };
        bare.retain(|(_, size)| *size > 0.0);
        if bare.is_empty() {
            edited.found = if proven { Found::SetAgain } else { Found::Kept };
            return;
        }
        // Nothing said that Bitget dropped them: a second stop could close too much.
        // Nor is one placed for what may have filled, and got its stop, before the edit.
        if !proven || !edited.own_fills() {
            return;
        }
        edited.placing = bare.iter().map(|(leg, _)| leg.kind).collect();
        edited.placed = bare.iter().map(|(_, size)| *size).fold(0.0, f64::max);
        let calls: Result<Vec<_>, _> = (bare.iter())
            .map(|(leg, size)| self.position_stop(cx, leg, *size))
            .collect();
        match calls {
            Ok(calls) => {
                edited.found = Found::OnPosition;
                job.calls.extend(calls);
            }
            Err(_) => edited.found = Found::NotSet,
        }
    }

    fn position_stop(
        &self,
        cx: &Cx<'_, Pending>,
        leg: &Order,
        size: f64,
    ) -> Result<Planned, VenueError> {
        let reference = crate::protective::reference(leg);
        let opts = PlaceOrderOpts {
            amount: size,
            stop_loss: None,
            take_profit: None,
            reduce_only: Some(true),
            trigger_type: reference,
            tp_trigger_type: reference,
            sl_trigger_type: reference,
            ..place_opts(leg)
        };
        let mut call = (self.place_calls(cx, &[opts])?.pop())
            .ok_or_else(|| VenueError::new("Bitget stop could not be built"))?;
        // The stored position may be from before this fill and would cut the size.
        call.payload.size = Some(num::format(size));
        Ok(call)
    }

    fn rows(&self, cx: &Cx<'_, Pending>, body: &str) -> Option<Vec<Listed>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct List<'a> {
            #[serde(default, borrow, deserialize_with = "present")]
            entrusted_list: Option<Option<Vec<&'a RawValue>>>,
        }
        let list = serde_json::from_str::<Envelope<List<'_>>>(body)
            .ok()
            .and_then(|envelope| envelope.checked().ok())?
            .entrusted_list?;
        (list.unwrap_or_default().into_iter())
            .map(|raw| {
                let row = serde_json::from_str::<OrderRow<'_>>(raw.get()).ok()?;
                let order = self.map_order(cx, &row).ok()?.into_iter().next()?;
                Some(Listed {
                    order,
                    told: row.names_presets(),
                    created: row.c_time.0,
                })
            })
            .collect()
    }

    /// Bitget refused to put one back. On the order itself, that it filled meanwhile is why, more
    /// often than not. The edit stands, so the command goes on and ends as the success it is.
    pub(super) fn edit_stop_refused(&self, job: &mut Job) -> bool {
        let Some(edited) = job.edited.as_mut() else {
            return false;
        };
        if !edited.placing.is_empty() {
            // The other one still goes out.
            let refused = edited.placing.remove(0);
            edited.unplaced.push(refused);
            edited.found = Found::NotSet;
            return true;
        }
        edited.refused = true;
        job.calls.clear();
        let read = Planned::edit_read(EditRead::Detail, &edited.id, &edited.legs[0].symbol);
        job.calls.push_back(read);
        true
    }

    /// Every call is done. Whether an order refresh is owed.
    pub(super) fn edit_settled(&self, cx: &mut Cx<'_, Pending>, job: &mut Job) -> bool {
        let Some(edited) = job.edited.take() else {
            return false;
        };
        job.ids.truncate(edited.ids);
        let Some(message) = self.edit_message(cx, &edited, false) else {
            return false;
        };
        self.count_dropped(cx, &edited);
        cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, message);
        edited.found == Found::NotSet
    }

    /// A call failed: the edit itself stands, so its stops are what the trader must know about.
    pub(super) fn edit_failed(
        &self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        error: VenueError,
    ) -> VenueError {
        let Some(mut edited) = job.edited.take() else {
            return error;
        };
        job.ids.truncate(edited.ids);
        edited.found = if edited.dropped.is_empty() {
            Found::Unconfirmed
        } else {
            Found::NotSet
        };
        self.count_dropped(cx, &edited);
        // A failed read refuses nothing: it leaves open what there is now.
        let unknown = error.outcome == Some(Outcome::Unknown) || job.live.is_none();
        match self.edit_message(cx, &edited, unknown) {
            Some(message) => presented(cx, job, error, message),
            None => error,
        }
    }

    /// What the trader reads if the engine ends a write without an answer.
    pub(super) fn edit_unanswered(&self, cx: &Cx<'_, Pending>, job: &Job) -> Option<String> {
        let edited = job.edited.as_ref()?;
        let Edited { dropped, .. } = &**edited;
        (!dropped.is_empty()).then(|| self.not_set(cx, edited, true))
    }

    fn not_set(&self, _: &Cx<'_, Pending>, edited: &Edited, unknown: bool) -> String {
        let symbol = &edited.legs[0].symbol;
        let mut kinds = [&edited.unplaced[..], &edited.placing[..]].concat();
        if kinds.is_empty() {
            kinds.clone_from(&edited.dropped);
        }
        let (legs, it) = (edited.words(&kinds), it(&kinds));
        if unknown {
            format!(
                "Your {symbol} order was changed, but Bitget dropped its {legs}, and we couldn’t confirm that {it} went back. Check your open orders and position, and add {it} if missing."
            )
        } else {
            format!(
                "Your {symbol} order was changed, but Bitget dropped its {legs}, and we couldn’t set {it} again. Please add {it} now."
            )
        }
    }

    fn edit_message(&self, cx: &Cx<'_, Pending>, edited: &Edited, unknown: bool) -> Option<String> {
        let found = self.found_message(cx, edited, unknown);
        if edited.gone.is_empty() {
            return found;
        }
        let gone = format!(
            "Its {} went away after the change. If you didn’t remove {}, please add {} again.",
            edited.words(&edited.gone),
            it(&edited.gone),
            it(&edited.gone)
        );
        let symbol = &edited.legs[0].symbol;
        let found = found.unwrap_or_else(|| format!("Your {symbol} order was changed."));
        Some(format!("{found} {gone}"))
    }

    fn found_message(
        &self,
        cx: &Cx<'_, Pending>,
        edited: &Edited,
        unknown: bool,
    ) -> Option<String> {
        let symbol = &edited.legs[0].symbol;
        let dropped = edited.words(&edited.dropped);
        Some(match edited.found {
            Found::Kept => return None,
            Found::Unconfirmed if edited.dropped.is_empty() => format!(
                "Your {symbol} order was changed, but we couldn’t confirm that it still has its {}. Check your open orders and position.",
                edited.words(&edited.all())
            ),
            Found::SetAgain => format!(
                "Your {symbol} order was changed. Bitget dropped its {dropped} with the change, so we set {} again.",
                it(&edited.dropped)
            ),
            Found::OnPosition => {
                let cover = StopCover {
                    side: edited.legs[0].side,
                    is_take_profit: false,
                    requested: edited.filled,
                    lot: 0.0,
                    held: 0.0,
                    entries: 0.0,
                    retried: false,
                };
                let (_, unit) = self.stop_words(cx, symbol, &cover);
                format!(
                    "Your {symbol} order was changed, and {} {unit} of it has filled. Bitget dropped its {dropped} with the change, so we placed {} on your position for {}.",
                    num::format(edited.filled),
                    it(&edited.dropped),
                    if edited.placed == edited.filled {
                        "that size"
                    } else {
                        "the part that had none"
                    }
                )
            }
            Found::Unconfirmed => self.not_set(cx, edited, true),
            Found::NotSet => self.not_set(cx, edited, unknown),
        })
    }

    /// Says how often Bitget drops them, and nothing of the account or the order.
    fn count_dropped(&self, cx: &mut Cx<'_, Pending>, edited: &Edited) {
        if edited.dropped.is_empty() {
            return;
        }
        let back = matches!(edited.found, Found::SetAgain | Found::OnPosition);
        cx.event(
            Level::Warn,
            "bitget.edit.stop_dropped",
            "Bitget dropped an order's stop loss or take profit with a price or size edit",
            vec![("result", if back { "present" } else { "absent" }.into())],
        );
    }
}

fn it(kinds: &[OrderType]) -> &'static str {
    if kinds.len() > 1 { "them" } else { "it" }
}

fn presented(
    cx: &mut Cx<'_, Pending>,
    job: &Job,
    mut error: VenueError,
    message: String,
) -> VenueError {
    if let Some(plan) = &job.plan {
        let _ = cx.override_plan_failure_message(plan, &message);
    }
    error.message = message;
    error.presents = true;
    error
}

impl Job {
    /// Bitget took one of the stops that go on the position.
    pub(super) fn position_stop_placed(&mut self) {
        if let Some(edited) = self.edited.as_mut()
            && !edited.placing.is_empty()
        {
            edited.placing.remove(0);
        }
    }
}

impl Planned {
    fn edit_read(read: EditRead, id: &str, symbol: &str) -> Self {
        Self {
            path: match read {
                EditRead::Listed => paths::ORDERS,
                EditRead::Detail => paths::ORDER_DETAIL,
                EditRead::Plans => paths::PLANS,
            },
            payload: Payload::default(),
            effect: Effect::EditCheck {
                read,
                id: id.to_owned(),
                symbol: symbol.to_owned(),
            },
        }
    }
}
