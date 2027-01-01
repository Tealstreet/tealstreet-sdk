// Strict Bybit V5 write acknowledgements. Every level must be a JSON object,
// codes are exact integers, IDs are bounded non-empty strings, and rows are
// matched to the request by echo, never by position alone. A shape this module
// rejects is a malformed acknowledgement: the engine records it as unproven.
use safe_cex_engine::classify::decode_int;
use safe_cex_engine::text::JoinWith;
use serde_json::value::RawValue;

/// Rows a batch acknowledgement may carry; larger answers are malformed.
const MAX_ROWS: usize = 500;
/// The engine's native ID bound; a longer ID is never admitted evidence.
const MAX_ID_BYTES: usize = 1024;
/// Bybit's per-order "order not exists or too late to cancel" code.
const ORDER_NOT_FOUND: i64 = 110001;

/// The envelope's native answer.
#[derive(Debug)]
pub(crate) enum Answer<'a> {
    /// `retCode` 0 with the raw `result` object, when present, and
    /// `retExtInfo`, if any.
    Success {
        result: Option<&'a RawValue>,
        ext: Option<&'a RawValue>,
    },
    /// A non-zero `retCode`, with its message and whatever rows it carried.
    Refused {
        code: i64,
        message: String,
        result: Option<&'a RawValue>,
        ext: Option<&'a RawValue>,
    },
}

/// One row of a batch acknowledgement, already matched to its request.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Row {
    Accepted(String),
    Refused { code: i64, message: String },
}

/// A confirmed cancel-batch: per-target rows in request order, and which
/// orders we never requested its successful echoes named (a venue-side cascade).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Cancelled {
    pub(crate) rows: Vec<Row>,
    pub(crate) foreign: Vec<String>,
}

/// The acknowledgement does not prove anything about the write.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Malformed;

/// One JSON object's fields, borrowed raw: a single decoder for every level
/// (one serde instantiation instead of one per struct shape).
struct Fields<'a>(Vec<(String, &'a RawValue)>);

impl<'de> serde::Deserialize<'de> for Fields<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(raw: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = Fields<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut fields = Vec::new();
                while let Some(entry) = map.next_entry::<String, &'de RawValue>()? {
                    fields.push(entry);
                }
                Ok(Fields(fields))
            }
        }
        raw.deserialize_map(Visit)
    }
}

impl<'a> Fields<'a> {
    /// A present field, `null` included; a repeated one is malformed, as a
    /// derived struct refuses a duplicate field.
    fn raw(&self, name: &str) -> Result<Option<&'a RawValue>, Malformed> {
        let mut found = self
            .0
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, raw)| *raw);
        let first = found.next();
        match found.next() {
            Some(_) => Err(Malformed),
            None => Ok(first),
        }
    }
    fn required(&self, name: &str) -> Result<&'a RawValue, Malformed> {
        self.raw(name)?.ok_or(Malformed)
    }
    /// Optional text: absent or `null` is none; anything but a string is malformed.
    fn text(&self, name: &str) -> Result<Option<String>, Malformed> {
        match self.raw(name)? {
            None => Ok(None),
            Some(raw) if is_null(raw) => Ok(None),
            Some(raw) => string(raw).map(Some),
        }
    }
}

fn string(raw: &RawValue) -> Result<String, Malformed> {
    serde_json::from_str::<String>(raw.get()).map_err(|_| Malformed)
}

/// An order identity row: its native ID and client echo, both optional text.
struct Identity {
    order_id: Option<String>,
    order_link_id: Option<String>,
}

impl Identity {
    fn read(raw: &RawValue) -> Result<Self, Malformed> {
        let fields = object(raw)?;
        Ok(Self {
            order_id: fields.text("orderId")?,
            order_link_id: fields.text("orderLinkId")?,
        })
    }
}

/// A batch status row: an exact integer code and optional text.
struct Status {
    code: i64,
    msg: Option<String>,
}

impl Status {
    fn read(raw: &RawValue) -> Result<Self, Malformed> {
        let fields = object(raw)?;
        Ok(Self {
            code: code(fields.required("code")?)?,
            msg: fields.text("msg")?,
        })
    }
}

fn is_object(raw: &RawValue) -> bool {
    raw.get().trim_start().starts_with('{')
}

fn is_array(raw: &RawValue) -> bool {
    raw.get().trim_start().starts_with('[')
}

fn is_null(raw: &RawValue) -> bool {
    raw.get().trim() == "null"
}

/// `raw`'s fields, only when it is a JSON object.
fn object(raw: &RawValue) -> Result<Fields<'_>, Malformed> {
    if !is_object(raw) {
        return Err(Malformed);
    }
    serde_json::from_str(raw.get()).map_err(|_| Malformed)
}

/// Trading-stop returns an empty result, without per-order echoes or statuses.
pub(crate) fn position_setting(
    result: Option<&RawValue>,
    ext: Option<&RawValue>,
) -> Result<(), Malformed> {
    if !object(result.ok_or(Malformed)?)?.0.is_empty() {
        return Err(Malformed);
    }
    if let Some(ext) = ext
        && !object(ext)?.0.is_empty()
    {
        return Err(Malformed);
    }
    Ok(())
}

/// A bounded array of raw elements.
fn elements(raw: &RawValue) -> Result<Vec<&RawValue>, Malformed> {
    if !is_array(raw) {
        return Err(Malformed);
    }
    let items: Vec<&RawValue> = serde_json::from_str(raw.get()).map_err(|_| Malformed)?;
    if items.len() > MAX_ROWS {
        return Err(Malformed);
    }
    Ok(items)
}

/// A bounded array whose every element is an object, read by `row`.
fn rows_of<T>(
    raw: &RawValue,
    row: fn(&RawValue) -> Result<T, Malformed>,
) -> Result<Vec<T>, Malformed> {
    elements(raw)?.into_iter().map(row).collect()
}

/// An object's required `list` field.
fn list(raw: &RawValue) -> Result<&RawValue, Malformed> {
    object(raw)?.required("list")
}

/// Each create-batch row's symbol, side and position index, through the strict
/// object decoder, preserving the map and positional sequence forms accepted by
/// the former serde structs. Any row may resize reduce-only peers: a fill that
/// shrinks the position.
pub(crate) fn batch_targets(body: &str) -> Option<Vec<(String, String, Option<i64>)>> {
    let raw: &RawValue = serde_json::from_str(body).ok()?;
    let requests = if is_object(raw) {
        object(raw).ok()?.required("request").ok()?
    } else {
        let fields = elements(raw).ok()?;
        if fields.len() != 1 {
            return None;
        }
        fields[0]
    };
    let rows: Vec<&RawValue> = serde_json::from_str(requests.get()).ok()?;
    if rows.is_empty() {
        return None;
    }
    let mut targets = Vec::with_capacity(rows.len());
    for row in rows {
        let target = if is_object(row) {
            let fields = object(row).ok()?;
            if !fields.raw("reduceOnly").ok()?.is_none_or(optional_bool) {
                return None;
            }
            let position_idx = match fields.raw("positionIdx").ok()? {
                Some(raw) => optional_int(raw)?,
                None => None,
            };
            (
                fields.text("symbol").ok()??,
                fields.text("side").ok()??,
                position_idx,
            )
        } else {
            let fields = elements(row).ok()?;
            if fields.len() != 4 || !optional_bool(fields[2]) {
                return None;
            }
            (
                string(fields[0]).ok()?,
                string(fields[1]).ok()?,
                optional_int(fields[3])?,
            )
        };
        targets.push(target);
    }
    Some(targets)
}

fn optional_bool(raw: &RawValue) -> bool {
    matches!(raw.get().trim(), "true" | "false" | "null")
}

/// `Some(None)` for null; `None` when the value is not an integer.
fn optional_int(raw: &RawValue) -> Option<Option<i64>> {
    serde_json::from_str::<Option<i64>>(raw.get()).ok()
}

fn code(raw: &RawValue) -> Result<i64, Malformed> {
    decode_int(raw.get()).ok_or(Malformed)
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

/// A native order ID the engine can admit as evidence.
fn native_id(value: Option<String>) -> Result<String, Malformed> {
    non_empty(value)
        .filter(|id| id.len() <= MAX_ID_BYTES)
        .ok_or(Malformed)
}

/// The envelope: an object with an exact integer `retCode`. A present
/// `result` must be an object (an absent one is a bare success); a present
/// `retExtInfo` must be an object or null.
pub(crate) fn answer(body: &str) -> Result<Answer<'_>, Malformed> {
    let raw: &RawValue = serde_json::from_str(body).map_err(|_| Malformed)?;
    let envelope = object(raw)?;
    let code = code(envelope.required("retCode")?)?;
    let message = envelope.text("retMsg")?;
    let result = envelope.raw("result")?;
    let ext = envelope.raw("retExtInfo")?.filter(|raw| !is_null(raw));
    if code != 0 {
        return Ok(Answer::Refused {
            code,
            message: message.unwrap_or_default(),
            result: result.filter(|raw| !is_null(raw)),
            ext,
        });
    }
    if result.is_some_and(|raw| !is_object(raw)) || ext.is_some_and(|raw| !is_object(raw)) {
        return Err(Malformed);
    }
    Ok(Answer::Success { result, ext })
}

/// The client echo a create may carry: none when no client ID was sent, the
/// sent one (or none) otherwise.
fn echo_matches(echo: Option<String>, sent: Option<&str>) -> bool {
    match non_empty(echo) {
        None => true,
        Some(echo) => sent == Some(echo.as_str()),
    }
}

/// `/v5/order/create`: the native order ID, and the client echo when one was
/// sent. A single create names one order, so an unrequested echo is harmless.
pub(crate) fn created(
    result: Option<&RawValue>,
    order_link_id: Option<&str>,
) -> Result<String, Malformed> {
    let row = Identity::read(result.ok_or(Malformed)?)?;
    if order_link_id.is_some() && !echo_matches(row.order_link_id, order_link_id) {
        return Err(Malformed);
    }
    native_id(row.order_id)
}

/// `/v5/order/amend` and `/v5/order/cancel`: the result must name exactly the
/// targeted native order. Any existing client echo is accepted.
pub(crate) fn targeted(result: Option<&RawValue>, order_id: &str) -> Result<(), Malformed> {
    let row = Identity::read(result.ok_or(Malformed)?)?;
    if native_id(row.order_id)? != order_id {
        return Err(Malformed);
    }
    Ok(())
}

/// A reduce-only order resting before dispatch, and the request rows (same
/// symbol and side) whose fill could have resized it.
#[derive(Debug)]
pub(crate) struct CreatePeer {
    pub(crate) id: String,
    pub(crate) rows: Vec<usize>,
}

fn peer<'a>(peers: &'a [CreatePeer], id: &str) -> Option<&'a CreatePeer> {
    peers.iter().find(|peer| peer.id == id)
}

/// Create-batch rows and statuses stay aligned. A surplus may name only captured
/// reduce-only peers; every requested row must still be uniquely attributable.
/// Native IDs and nonempty client echoes cannot repeat.
pub(crate) fn created_rows(
    result: Option<&RawValue>,
    ext: Option<&RawValue>,
    order_link_ids: &[Option<&str>],
    known_peers: &[CreatePeer],
) -> Result<Vec<Row>, Malformed> {
    let identities = rows_of(list(result.ok_or(Malformed)?)?, Identity::read)?;
    if identities.len() != order_link_ids.len()
        || identities.iter().any(|row| {
            row.order_id
                .as_deref()
                .is_some_and(|id| peer(known_peers, id).is_some())
        })
    {
        let statuses = rows_of(list(ext.ok_or(Malformed)?)?, Status::read)?;
        return created_with_peers(identities, statuses, order_link_ids, known_peers);
    }
    for (index, row) in identities.iter().enumerate() {
        if order_link_ids.get(index) != Some(&None) {
            continue;
        }
        if let Some(echo) = row.order_link_id.as_deref().filter(|echo| !echo.is_empty())
            && (order_link_ids.contains(&Some(echo))
                || identities
                    .iter()
                    .filter(|row| row.order_link_id.as_deref() == Some(echo))
                    .count()
                    != 1)
        {
            return Err(Malformed);
        }
    }
    let rows = rows(
        result,
        ext,
        order_link_ids.len(),
        true,
        true,
        &mut |index, row| {
            let row = row.ok_or(Malformed)?;
            if order_link_ids[index].is_some()
                && !echo_matches(row.order_link_id, order_link_ids[index])
            {
                return Err(Malformed);
            }
            native_id(row.order_id)
        },
    )?;
    let mut ids: Vec<&str> = rows
        .iter()
        .filter_map(|row| match row {
            Row::Accepted(id) => Some(id.as_str()),
            Row::Refused { .. } => None,
        })
        .collect();
    let accepted = ids.len();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() != accepted {
        return Err(Malformed);
    }
    Ok(rows)
}

fn created_with_peers(
    identities: Vec<Identity>,
    statuses: Vec<Status>,
    links: &[Option<&str>],
    peers: &[CreatePeer],
) -> Result<Vec<Row>, Malformed> {
    if links.is_empty() || peers.is_empty() || identities.len() != statuses.len() {
        return Err(Malformed);
    }
    {
        let mut native_ids = Vec::with_capacity(identities.len());
        let mut echoes = Vec::with_capacity(identities.len());
        for identity in &identities {
            if let Some(id) = identity.order_id.as_deref().filter(|id| !id.is_empty()) {
                native_ids.push(id);
            }
            if let Some(echo) = identity
                .order_link_id
                .as_deref()
                .filter(|id| !id.is_empty())
            {
                echoes.push(echo);
            }
        }
        for values in [&mut native_ids, &mut echoes] {
            values.sort_unstable();
            if values.windows(2).any(|pair| pair[0] == pair[1]) {
                return Err(Malformed);
            }
        }
    }
    let mut matched: Vec<Option<Row>> = links.iter().map(|_| None).collect();
    let mut unnamed = Vec::new();
    let mut resized = Vec::new();
    for (identity, status) in identities.into_iter().zip(statuses) {
        let id = identity.order_id.as_deref().filter(|id| !id.is_empty());
        if let Some(id) = id
            && (id.len() > MAX_ID_BYTES || status.code != 0)
        {
            return Err(Malformed);
        }
        let echo = identity
            .order_link_id
            .as_deref()
            .filter(|id| !id.is_empty());
        if let Some(peer) = id.and_then(|id| peer(peers, id)) {
            if status.code != 0 || echo.is_some_and(|echo| links.contains(&Some(echo))) {
                return Err(Malformed);
            }
            resized.push(peer);
            continue;
        }
        let target = echo.and_then(|echo| links.iter().position(|link| *link == Some(echo)));
        let row = if status.code == 0 {
            Row::Accepted(native_id(identity.order_id)?)
        } else {
            Row::Refused {
                code: status.code,
                message: status.msg.unwrap_or_default(),
            }
        };
        match target {
            Some(target) if matched[target].is_none() => matched[target] = Some(row),
            Some(_) => return Err(Malformed),
            None => unnamed.push((identity.order_link_id, row)),
        }
    }
    let remaining: Vec<_> = matched
        .iter()
        .enumerate()
        .filter_map(|(i, row)| row.is_none().then_some(i))
        .collect();
    // Without a caller echo, the new rows are ours in the order sent, as in a reply without peers,
    // but only when exactly as many are left as orders. An unknown peer would make one more (TEAL-1350).
    if unnamed.len() != remaining.len() {
        return Err(Malformed);
    }
    let several = unnamed.len() > 1;
    for ((echo, row), target) in unnamed.into_iter().zip(remaining) {
        let foreign = several && echo.as_deref().is_some_and(|echo| !echo.is_empty());
        if foreign || (links[target].is_some() && !echo_matches(echo, links[target])) {
            return Err(Malformed);
        }
        matched[target] = Some(row);
    }
    let rows: Vec<Row> = matched
        .into_iter()
        .map(|row| row.ok_or(Malformed))
        .collect::<Result<_, _>>()?;
    // Only an accepted row on the peer's own symbol and side can have resized
    // it; a resize beside refusals or other targets contradicts itself.
    if !resized.iter().all(|peer| {
        peer.rows
            .iter()
            .any(|&row| matches!(rows.get(row), Some(Row::Accepted(_))))
    }) {
        return Err(Malformed);
    }
    Ok(rows)
}

/// Bounded shape and native status codes, never identity/message values.
pub(crate) fn create_diagnostic(
    result: Option<&RawValue>,
    ext: Option<&RawValue>,
    links: &[Option<&str>],
) -> String {
    let (result_shape, results) = list_shape(result);
    let (status_shape, statuses) = list_shape(ext);
    format!(
        "targets={}; result.list={result_shape}/{}; retExtInfo.list={status_shape}/{}; {}",
        links.len(),
        results.as_ref().map_or(0, Vec::len),
        statuses.as_ref().map_or(0, Vec::len),
        child_diagnostic(results.as_deref(), statuses.as_deref(), links, &[]),
    )
}

const DIAGNOSTIC_CHILDREN: usize = 8;

fn identity_field_shape(row: Option<&RawValue>, name: &str) -> &'static str {
    match row.map(object) {
        None => "missing-row",
        Some(Err(_)) => "invalid-row",
        Some(Ok(fields)) => match fields.raw(name) {
            Ok(None) => "missing",
            Ok(Some(raw)) if is_null(raw) => "null",
            Ok(Some(raw)) => match string(raw) {
                Ok(text) if text.is_empty() => "empty",
                Ok(_) => "nonempty",
                Err(_) => "invalid",
            },
            Err(_) => "duplicate",
        },
    }
}

fn child_diagnostic(
    results: Option<&[&RawValue]>,
    statuses: Option<&[&RawValue]>,
    links: &[Option<&str>],
    targets: &[&str],
) -> String {
    let total = results
        .map_or(0, <[_]>::len)
        .max(statuses.map_or(0, <[_]>::len))
        .max(links.len())
        .max(targets.len());
    let echoed_links: Vec<_> = results
        .unwrap_or_default()
        .iter()
        .map(|row| Identity::read(row).ok().and_then(|row| row.order_link_id))
        .collect();
    let mut children = Vec::new();
    for index in 0..total.min(DIAGNOSTIC_CHILDREN) {
        let row = results.and_then(|rows| rows.get(index)).copied();
        let identity = row.and_then(|raw| Identity::read(raw).ok());
        let echo = if targets.is_empty() {
            match links.get(index) {
                None => "unmatched",
                Some(None) => match identity.as_ref() {
                    None => "invalid",
                    Some(identity) => match identity.order_link_id.as_deref() {
                        None | Some("") => "absent",
                        Some(echo) if links.contains(&Some(echo)) => "requested-elsewhere",
                        Some(echo)
                            if echoed_links
                                .iter()
                                .filter(|other| other.as_deref() == Some(echo))
                                .count()
                                > 1 =>
                        {
                            "duplicated"
                        }
                        Some(_) => "unrequested",
                    },
                },
                Some(Some(sent)) => match identity.as_ref() {
                    None => "invalid",
                    Some(identity) => match identity.order_link_id.as_deref() {
                        None | Some("") => "absent",
                        Some(echo) if echo == *sent => "matched",
                        Some(_) => "mismatched",
                    },
                },
            }
        } else {
            match identity
                .as_ref()
                .and_then(|identity| identity.order_id.as_deref())
            {
                None | Some("") => "absent",
                Some(id) if targets.contains(&id) => "matched",
                Some(_) => "foreign",
            }
        };
        let (status, code) = match statuses.and_then(|rows| rows.get(index)) {
            None => ("missing", "missing".to_owned()),
            Some(raw) => match Status::read(raw) {
                Ok(status) => ("valid", status.code.to_string()),
                Err(_) => ("invalid", "invalid".to_owned()),
            },
        };
        children.push(format!(
            "{index}:orderId={},orderLinkId={},status={status},code={code},echo={echo}",
            identity_field_shape(row, "orderId"),
            identity_field_shape(row, "orderLinkId"),
        ));
    }
    format!(
        "children=[{}]; omitted={}",
        children.join_with(";"),
        total.saturating_sub(DIAGNOSTIC_CHILDREN)
    )
}

/// Cancel-batch: every status must have a target. Named echoes are matched by
/// native ID, with statuses kept beside their response rows, then restored to
/// request order. A sole target is unambiguous even when its echo is empty.
pub(crate) fn cancelled_rows(
    result: Option<&RawValue>,
    ext: Option<&RawValue>,
    order_ids: &[&str],
) -> Result<Cancelled, Malformed> {
    let echoed = result
        .map(object)
        .transpose()?
        .map(|fields| fields.raw("list"))
        .transpose()?
        .flatten();
    let mut results = echoed
        .map(|rows| rows_of(rows, Identity::read))
        .transpose()?;
    let statuses = rows_of(list(ext.ok_or(Malformed)?)?, Status::read)?;
    let expected = order_ids.len();
    // The one-order partial-stop codec already accepts an empty affected list with one status.
    if expected == 1 && results.as_ref().is_some_and(Vec::is_empty) {
        results = None;
    }
    if let Some(rows) = &results
        && rows.len() > expected
        && rows.len() == statuses.len()
    {
        return over_counted_rows(rows, statuses, order_ids);
    }
    if expected == 0
        || statuses.len() != expected
        || results.as_ref().is_some_and(|rows| rows.len() != expected)
    {
        return Err(Malformed);
    }
    let mut matched = vec![false; expected];
    let mut targets = Vec::with_capacity(expected);
    for index in 0..expected {
        let target = match results.as_ref().map(|rows| &rows[index]) {
            Some(row) => match row.order_id.as_deref().filter(|id| !id.is_empty()) {
                Some(id) if id.len() <= MAX_ID_BYTES => Some(
                    order_ids
                        .iter()
                        .position(|target| *target == id)
                        .ok_or(Malformed)?,
                ),
                Some(_) => return Err(Malformed),
                None => None,
            },
            // Optional echoes do not replace the required complete per-request status list.
            None => Some(index),
        };
        if let Some(target) = target {
            if matched[target] {
                return Err(Malformed);
            }
            matched[target] = true;
        }
        targets.push(target);
    }
    let missing = matched.iter().filter(|matched| !**matched).count();
    for (index, target) in targets.iter_mut().enumerate() {
        if target.is_some() {
            continue;
        }
        // A single unnamed row has exactly one remaining target, including a partial refusal.
        let remaining = if missing == 1 {
            matched
                .iter()
                .position(|matched| !matched)
                .ok_or(Malformed)?
        } else if statuses[index].code != 0 && !matched[index] {
            index
        } else {
            return Err(Malformed);
        };
        matched[remaining] = true;
        *target = Some(remaining);
    }
    let mut rows: Vec<_> = statuses
        .into_iter()
        .zip(targets)
        .map(|(status, target)| {
            let target = target.ok_or(Malformed)?;
            Ok((target, status_row(status, order_ids[target])))
        })
        .collect::<Result<_, Malformed>>()?;
    rows.sort_unstable_by_key(|(target, _)| *target);
    Ok(Cancelled {
        rows: rows.into_iter().map(|(_, row)| row).collect(),
        foreign: Vec::new(),
    })
}

fn status_row(status: Status, order_id: &str) -> Row {
    if status.code == 0 {
        Row::Accepted(order_id.to_owned())
    } else {
        Row::Refused {
            code: status.code,
            message: status.msg.unwrap_or_default(),
        }
    }
}

/// More echoes than targets: every row named, every target judged by its own
/// rows (a repeat needs a success, other rows order-not-found). A non-target row
/// must be a success beside a cancelled target; a failure has no cascade to explain.
fn over_counted_rows(
    results: &[Identity],
    statuses: Vec<Status>,
    order_ids: &[&str],
) -> Result<Cancelled, Malformed> {
    let mut grouped: Vec<Vec<Status>> = order_ids.iter().map(|_| Vec::new()).collect();
    let mut foreign = Vec::new();
    for (row, status) in results.iter().zip(statuses) {
        let id = row
            .order_id
            .as_deref()
            .filter(|id| !id.is_empty() && id.len() <= MAX_ID_BYTES)
            .ok_or(Malformed)?;
        match order_ids.iter().position(|target| *target == id) {
            Some(target) => grouped[target].push(status),
            None if status.code == 0 => foreign.push(id.to_owned()),
            None => return Err(Malformed),
        }
    }
    let rows = grouped
        .into_iter()
        .zip(order_ids)
        .map(|(mut rows, order_id)| match rows.len() {
            0 => Err(Malformed),
            1 => Ok(status_row(rows.remove(0), order_id)),
            _ if rows.iter().any(|status| status.code == 0)
                && rows
                    .iter()
                    .all(|status| status.code == 0 || status.code == ORDER_NOT_FOUND) =>
            {
                Ok(Row::Accepted((*order_id).to_owned()))
            }
            _ => Err(Malformed),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !foreign.is_empty() && !rows.iter().any(|row| matches!(row, Row::Accepted(_))) {
        return Err(Malformed);
    }
    Ok(Cancelled { rows, foreign })
}

/// Counts, field presence and Bybit status codes only: no order IDs, client IDs, native
/// messages or raw response.
pub(crate) fn cancel_diagnostic(
    result: Option<&RawValue>,
    ext: Option<&RawValue>,
    order_ids: &[&str],
) -> String {
    let (result_shape, results) = list_shape(result);
    let (status_shape, statuses) = list_shape(ext);
    let (mut native_fields, mut native_ids, mut target_matches, mut client_fields, mut client_ids) =
        (0, 0, 0, 0, 0);
    let mut echoed_targets = vec![0usize; order_ids.len()];
    for raw in results.iter().flatten() {
        if let Ok(fields) = object(raw) {
            native_fields += usize::from(fields.raw("orderId").ok().flatten().is_some());
            client_fields += usize::from(fields.raw("orderLinkId").ok().flatten().is_some());
            if let Ok(Some(id)) = fields.text("orderId")
                && !id.is_empty()
            {
                native_ids += 1;
                if let Some(target) = order_ids.iter().position(|target| *target == id) {
                    target_matches += 1;
                    echoed_targets[target] += 1;
                }
            }
            if let Ok(Some(id)) = fields.text("orderLinkId")
                && !id.is_empty()
            {
                client_ids += 1;
            }
        }
    }
    let (mut success, mut failed, mut invalid) = (0, 0, 0);
    let mut failure_codes = Vec::new();
    for raw in statuses.iter().flatten() {
        match Status::read(raw) {
            Ok(status) if status.code == 0 => success += 1,
            Ok(status) => {
                failed += 1;
                if failure_codes.len() < DIAGNOSTIC_CHILDREN {
                    failure_codes.push(status.code.to_string());
                }
            }
            Err(_) => invalid += 1,
        }
    }
    let summary = format!(
        "targets={}; result.list={result_shape}/{}; retExtInfo.list={status_shape}/{}; orderId fields/nonempty/matched={native_fields}/{native_ids}/{target_matches}; orderLinkId fields/nonempty={client_fields}/{client_ids}; statuses success/failed/invalid={success}/{failed}/{invalid}; failure codes={}; duplicated targets={}; foreign rows={}",
        order_ids.len(),
        results.as_ref().map_or(0, Vec::len),
        statuses.as_ref().map_or(0, Vec::len),
        failure_codes.join_with(","),
        echoed_targets.iter().filter(|count| **count > 1).count(),
        native_ids - target_matches,
    );
    format!(
        "{summary}; {}",
        child_diagnostic(results.as_deref(), statuses.as_deref(), &[], order_ids)
    )
}

fn list_shape(raw: Option<&RawValue>) -> (&'static str, Option<Vec<&RawValue>>) {
    let Some(raw) = raw else {
        return ("missing", None);
    };
    match object(raw).and_then(|fields| fields.raw("list")) {
        Ok(None) => ("missing", None),
        Ok(Some(raw)) if is_null(raw) => ("null", None),
        Ok(Some(raw)) => match elements(raw) {
            Ok(rows) => ("array", Some(rows)),
            Err(_) => ("invalid", None),
        },
        Err(_) => ("invalid", None),
    }
}

/// A one-order cancel-batch for a partial position stop: exactly one status
/// row; an accepted one may omit the result but never name another order.
pub(crate) fn cancelled_one(
    result: Option<&RawValue>,
    ext: Option<&RawValue>,
    order_id: &str,
) -> Result<Row, Malformed> {
    let mut statuses = rows_of(list(ext.ok_or(Malformed)?)?, Status::read)?;
    if statuses.len() != 1 {
        return Err(Malformed);
    }
    let status = statuses.pop().ok_or(Malformed)?;
    if status.code != 0 {
        return Ok(Row::Refused {
            code: status.code,
            message: status.msg.unwrap_or_default(),
        });
    }
    if let Some(result) = result {
        let echoed = match list(result) {
            Ok(rows) => rows_of(rows, Identity::read)?,
            Err(_) => vec![Identity::read(result)?],
        };
        if echoed.len() > 1
            || echoed
                .into_iter()
                .any(|row| non_empty(row.order_id).is_some_and(|id| id != order_id))
        {
            return Err(Malformed);
        }
    }
    Ok(Row::Accepted(order_id.to_owned()))
}

/// Pair each status with its result row. A refused row may carry an empty
/// identity; an accepted one must prove its target through `accept`. With
/// `required`, the result list must be present; with `anonymous_refusals`, a
/// refused row naming an order contradicts itself (a create that may exist).
fn rows(
    result: Option<&RawValue>,
    ext: Option<&RawValue>,
    expected: usize,
    required: bool,
    anonymous_refusals: bool,
    accept: &mut dyn FnMut(usize, Option<Identity>) -> Result<String, Malformed>,
) -> Result<Vec<Row>, Malformed> {
    let echoed = match result {
        Some(result) => object(result)?.raw("list")?,
        None => None,
    };
    let results = match echoed {
        Some(rows) => Some(rows_of(rows, Identity::read)?),
        None if required => return Err(Malformed),
        None => None,
    };
    let statuses = rows_of(list(ext.ok_or(Malformed)?)?, Status::read)?;
    if expected == 0
        || statuses.len() != expected
        || results.as_ref().is_some_and(|rows| rows.len() != expected)
    {
        return Err(Malformed);
    }
    let mut results = results.map(Vec::into_iter);
    let mut rows = Vec::with_capacity(statuses.len());
    for (index, status) in statuses.into_iter().enumerate() {
        let row = results.as_mut().and_then(Iterator::next);
        rows.push(match status.code {
            0 => Row::Accepted(accept(index, row)?),
            _ if anonymous_refusals && row.is_some_and(|row| non_empty(row.order_id).is_some()) => {
                return Err(Malformed);
            }
            code => Row::Refused {
                code,
                message: status.msg.unwrap_or_default(),
            },
        });
    }
    Ok(rows)
}

/// Cancel-all: the affected native order IDs. `success` must be "1" when
/// present; every row must be an object with a bounded ID.
pub(crate) fn cancelled_all(result: Option<&RawValue>) -> Result<Vec<String>, Malformed> {
    let affected = object(result.ok_or(Malformed)?)?;
    let rows = affected.required("list")?;
    if affected
        .text("success")?
        .is_some_and(|success| success != "1")
    {
        return Err(Malformed);
    }
    let rows = rows_of(rows, Identity::read)?;
    let mut ids = rows
        .into_iter()
        .map(|row| native_id(row.order_id))
        .collect::<Result<Vec<_>, _>>()?;
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// A whole amend refusal that provably names nothing but `order_id`: `result` absent
/// or holding only that `orderId` and a text `orderLinkId`; `retExtInfo` absent or
/// holding only an empty `list`. Duplicate, mistyped or unknown fields are malformed.
pub(crate) fn clean_amend_refusal(
    result: Option<&RawValue>,
    ext: Option<&RawValue>,
    order_id: &str,
) -> Result<(), Malformed> {
    if let Some(result) = result {
        let fields = object(result)?;
        for (key, _) in &fields.0 {
            match key.as_str() {
                "orderId" if fields.text("orderId")?.as_deref() == Some(order_id) => {}
                "orderLinkId" if fields.text("orderLinkId")?.is_some() => {}
                _ => return Err(Malformed),
            }
        }
    }
    if let Some(ext) = ext {
        let fields = object(ext)?;
        for (key, _) in &fields.0 {
            match key.as_str() {
                "list" if elements(fields.required("list")?)?.is_empty() => {}
                _ => return Err(Malformed),
            }
        }
    }
    Ok(())
}

/// A known UID-limit refusal must have no accepted identity or per-item result.
/// Duplicate, mistyped and unknown fields leave the outcome unproven.
pub(crate) fn clean_rate_limit_refusal(
    result: Option<&RawValue>,
    ext: Option<&RawValue>,
) -> Result<(), Malformed> {
    for raw in [result, ext].into_iter().flatten() {
        let fields = object(raw)?;
        for (key, _) in &fields.0 {
            match key.as_str() {
                "orderId" if fields.text("orderId")?.as_deref().is_none_or(str::is_empty) => {}
                "orderLinkId" => {
                    fields.text("orderLinkId")?;
                }
                "list" if elements(fields.required("list")?)?.is_empty() => {}
                _ => return Err(Malformed),
            }
        }
    }
    Ok(())
}

/// Bounded native IDs a malformed or contradictory answer carried, as
/// reconciliation evidence only: the `result` object's own ID or every row of
/// its list, and nothing at all when any row is not a well-formed object.
pub(crate) fn evidence_ids(result: Option<&RawValue>) -> Vec<String> {
    let Some(result) = result.filter(|raw| is_object(raw)) else {
        return Vec::new();
    };
    let rows = match list(result) {
        Ok(rows) => rows_of(rows, Identity::read).unwrap_or_default(),
        Err(_) => Identity::read(result)
            .map(|row| vec![row])
            .unwrap_or_default(),
    };
    rows.into_iter()
        .map(|row| native_id(row.order_id))
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_default()
}

/// Whether a refusal carried any per-item rows (`result.list` or
/// `retExtInfo.list` with at least one element), which contradict a whole one.
pub(crate) fn carries_rows(result: Option<&RawValue>, ext: Option<&RawValue>) -> bool {
    [result, ext].into_iter().flatten().any(|raw| {
        // Anything but an object (an array of rows, a scalar) is no whole refusal.
        !is_object(raw)
            || list(raw).is_ok_and(|rows| {
                serde_json::from_str::<Vec<&RawValue>>(rows.get())
                    .map_or(true, |rows| !rows.is_empty())
            })
    })
}

/// A margin refusal's native reasons, joined, when they are well-formed text.
pub(crate) fn margin_reasons(result: Option<&RawValue>) -> Option<String> {
    let reasons = object(result?).ok()?.raw("reasons").ok()??;
    let text: Vec<String> = rows_of(reasons, margin_reason)
        .ok()?
        .into_iter()
        .filter_map(non_empty)
        .collect();
    (!text.is_empty()).then(|| text.join_with(", "))
}

/// `/v5/account/set-margin-mode`: `true` is proven success (no reasons). A
/// reason row, even with blank text, proves nothing on a retCode-0 answer.
pub(crate) fn margin_applied(result: Option<&RawValue>) -> Result<bool, Malformed> {
    let Some(result) = result else {
        return Ok(true);
    };
    let Some(raw) = object(result)?.raw("reasons")? else {
        return Ok(true);
    };
    Ok(rows_of(raw, margin_reason)?.is_empty())
}

/// `/v5/position/list` for one symbol: hedged (`true`) or one-way. Rows must
/// be objects with an integer `positionIdx`; conflicting or absent modes fail.
pub(crate) fn position_mode(result: Option<&RawValue>, symbol: &str) -> Result<bool, String> {
    let invalid = || "Invalid position mode response".to_owned();
    let rows = list(result.ok_or_else(invalid)?)
        .and_then(|rows| rows_of(rows, position_row))
        .map_err(|_| invalid())?;
    let mut mode = None;
    for (_, position_idx) in rows.into_iter().filter(|(row, _)| row == symbol) {
        let hedged = match position_idx {
            0 => false,
            1 | 2 => true,
            _ => return Err("Invalid position mode".into()),
        };
        if mode
            .replace(hedged)
            .is_some_and(|previous| previous != hedged)
        {
            return Err("Conflicting position modes".into());
        }
    }
    mode.ok_or_else(|| format!("Position mode missing for {symbol}"))
}

/// A margin reason row: its text, with a well-typed (unused) code.
fn margin_reason(raw: &RawValue) -> Result<Option<String>, Malformed> {
    let fields = object(raw)?;
    fields.text("reasonCode")?;
    fields.text("reasonMsg")
}

/// A position row: its symbol and exact integer `positionIdx`.
fn position_row(raw: &RawValue) -> Result<(String, i64), Malformed> {
    let fields = object(raw)?;
    let symbol = string(fields.required("symbol")?)?;
    // A JSON number only, as serde's i64 required (no quoted index).
    let index = fields.required("positionIdx")?;
    if index.get().trim_start().starts_with('"') {
        return Err(Malformed);
    }
    Ok((symbol, code(index)?))
}

#[cfg(test)]
#[path = "acknowledgement_tests.rs"]
mod tests;
