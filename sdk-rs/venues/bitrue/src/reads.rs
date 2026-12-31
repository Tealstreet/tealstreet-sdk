//! Candle and trade history. Bitrue answers both only over its WebSocket, so these reads use a
//! connection of their own: hosts keep the public feed closed (the candle server) or shared (hosted
//! accounts), and a rejected history request drops the connection it came in on. One connection
//! serves every read of the engine. The first read opens it, and it closes once idle.
use super::*;
use safe_cex_engine::socket_lifecycle::RetireReason;
use std::collections::VecDeque;

/// How long Bitrue has to answer a request, from when it was sent.
const ANSWER_TIMEOUT_MS: f64 = 5_000.0;
/// How long a read may wait to be sent: for the connection, or behind others on its channel.
const WAIT_LIMIT_MS: f64 = 30_000.0;
const IDLE_CLOSE_MS: f64 = 30_000.0;
const MAX_READS: usize = 32;
const MAX_ROWS: u32 = 300;

#[derive(Default)]
pub(crate) struct Reads {
    socket: Option<SocketId>,
    open: bool,
    /// Channels whose last request got no answer. Answers carry no request ID, so a late one would
    /// pass for the next on its channel: it needs that late answer, or a new connection, first.
    silent: HashSet<String>,
    idle: Option<TimerId>,
    waiting: HashMap<String, VecDeque<SocketRead>>,
    /// The one request each channel has out.
    asked: HashMap<String, SocketRead>,
}
enum SocketReadKind {
    Candles {
        from: Option<f64>,
        to: Option<f64>,
        limit: u32,
    },
    Trades {
        limit: u32,
    },
}
struct SocketRead {
    context: Context,
    symbol: String,
    kind: SocketReadKind,
    timer: TimerId,
    deadline: f64,
}

impl Bitrue {
    fn socket_read_policy() -> Policy {
        Policy {
            operation: Operation::Read,
            credential: None,
            timeout_ms: (WAIT_LIMIT_MS + ANSWER_TIMEOUT_MS) as u32,
            pacing: None,
            retry: RetryPolicy::Never,
        }
    }
    pub(crate) fn fetch_candles(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        i: Interval,
        limit: Option<u32>,
        (from, to): (Option<f64>, Option<f64>),
    ) {
        let Ok(context) = cx.admit_http_command(Self::socket_read_policy()) else {
            return;
        };
        let Some(mapped) = interval(i) else {
            let _ = cx.fail_context(&context, i.unsupported("Bitrue"));
            return;
        };
        if from.is_some_and(|v| !v.is_finite())
            || to.is_some_and(|v| !v.is_finite())
            || matches!((from, to), (Some(f), Some(t)) if f > t)
        {
            let _ = cx.fail_context(&context, "Invalid candle range");
            return;
        }
        let limit = limit.unwrap_or(MAX_ROWS).clamp(1, MAX_ROWS);
        let kind = SocketReadKind::Candles { from, to, limit };
        self.read(cx, context, symbol, &format!("kline_{mapped}"), kind);
    }
    pub(crate) fn public_trades(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        limit: Option<u32>,
    ) {
        let Ok(context) = cx.admit_http_command(Self::socket_read_policy()) else {
            return;
        };
        let limit = limit.unwrap_or(100).clamp(1, MAX_ROWS);
        let kind = SocketReadKind::Trades { limit };
        self.read(cx, context, symbol, "trade_ticker", kind);
    }
    fn read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: Context,
        symbol: &str,
        suffix: &str,
        kind: SocketReadKind,
    ) {
        let Some(symbol) = self.resolve_symbol(cx, symbol) else {
            let _ = cx.fail_context(&context, "Unknown Bitrue market");
            return;
        };
        let waiting: usize = self.reads.waiting.values().map(VecDeque::len).sum();
        if waiting + self.reads.asked.len() >= MAX_READS {
            let _ = cx.fail_context(&context, "Too many Bitrue history requests are waiting");
            return;
        }
        if let Some(idle) = self.reads.idle.take() {
            cx.clear_timer(idle);
        }
        let channel = topic(&symbol, suffix);
        let queue = self.reads.waiting.entry(channel).or_default();
        queue.push_back(SocketRead {
            context,
            symbol,
            kind,
            timer: cx.set_timer(WAIT_LIMIT_MS),
            deadline: cx.now + WAIT_LIMIT_MS,
        });
        self.dial_reads(cx);
        self.advance_reads(cx);
    }
    /// Opens the connection when a read waits for one. Refused during the engine's backoff,
    /// which calls this again when it ends.
    pub(crate) fn dial_reads(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.reads.socket.is_none()
            && !self.reads.waiting.is_empty()
            && let Some(feeds) = self.feeds
            && let Ok(epoch) = cx.connect_socket(feeds.history, PUBLIC)
        {
            self.reads.socket = Some(epoch.socket());
        }
    }
    fn close_reads(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(feeds) = self.feeds {
            cx.retire_socket(feeds.history, RetireReason::Closed);
        }
    }
    /// Sends what can be sent. With nothing out, it then replaces a connection a waiting read
    /// cannot use, or starts the idle time of one with nothing left to do.
    fn advance_reads(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.reads.open {
            return;
        }
        let Reads {
            silent, waiting, ..
        } = &self.reads;
        let blocked = silent.iter().any(|channel| waiting.contains_key(channel));
        if !blocked {
            for channel in waiting.keys().cloned().collect::<Vec<_>>() {
                self.send_next(cx, &channel);
            }
        }
        if !self.reads.asked.is_empty() {
            return;
        }
        if blocked {
            self.close_reads(cx);
        } else if self.reads.waiting.is_empty() && self.reads.idle.is_none() {
            self.reads.idle = Some(cx.set_timer(IDLE_CLOSE_MS));
        }
    }
    fn send_next(&mut self, cx: &mut Cx<'_, Pending>, channel: &str) {
        let Some(socket) = self.reads.socket else {
            return;
        };
        if self.reads.asked.contains_key(channel) {
            return;
        }
        let Some(queue) = self.reads.waiting.get_mut(channel) else {
            return;
        };
        // An expired read stays first until its own timer reports it.
        let Some(mut read) = queue.pop_front_if(|read| cx.now < read.deadline) else {
            return;
        };
        if queue.is_empty() {
            self.reads.waiting.remove(channel);
        }
        cx.clear_timer(read.timer);
        read.timer = cx.set_timer(ANSWER_TIMEOUT_MS);
        read.deadline = cx.now + ANSWER_TIMEOUT_MS;
        let (end_idx, page_size, top) = match read.kind {
            SocketReadKind::Candles { to, limit, .. } => {
                (to.map(|v| (v / 1000.0).floor() as u64), Some(limit), None)
            }
            SocketReadKind::Trades { limit } => (None, None, Some(limit)),
        };
        let request = Subscription {
            event: "req",
            params: Params {
                channel,
                cb_id: &format!("engine-{}", read.timer.0),
                end_idx,
                page_size,
                top,
            },
        };
        self.reads.asked.insert(channel.to_owned(), read);
        cx.send(
            socket,
            ControlFrame::subscription(serde_json::to_string(&request).unwrap()),
        );
    }
    pub(crate) fn reads_opened(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) -> bool {
        if self.reads.socket != Some(socket) {
            return false;
        }
        self.reads.open = true;
        self.advance_reads(cx);
        true
    }
    pub(crate) fn reads_closed(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) -> bool {
        if self.reads.socket != Some(socket) {
            return false;
        }
        let opened = std::mem::take(&mut self.reads.open);
        self.reads.socket = None;
        self.reads.silent.clear();
        if let Some(idle) = self.reads.idle.take() {
            cx.clear_timer(idle);
        }
        for (_, read) in self.reads.asked.drain() {
            cx.clear_timer(read.timer);
            let reason = "Bitrue closed the history connection before answering";
            let _ = cx.fail_context(&read.context, reason);
        }
        // Reads not sent yet go out on the next connection, unless this one never opened.
        if !opened {
            for read in self.reads.waiting.drain().flat_map(|(_, queue)| queue) {
                cx.clear_timer(read.timer);
                let _ =
                    cx.fail_context(&read.context, "The Bitrue history connection did not open");
            }
        }
        true
    }
    pub(crate) fn reads_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.reads.idle == Some(timer) {
            self.reads.idle = None;
            self.close_reads(cx);
            return true;
        }
        let asked = self.reads.asked.iter().find(|(_, r)| r.timer == timer);
        if let Some(channel) = asked.map(|(channel, _)| channel.clone()) {
            let read = self.reads.asked.remove(&channel).unwrap();
            let reason = "Bitrue did not answer the history request within 5 seconds";
            let _ = cx.fail_context(&read.context, reason);
            self.reads.silent.insert(channel);
            self.advance_reads(cx);
            return true;
        }
        let waiting = self.reads.waiting.iter().find_map(|(channel, queue)| {
            let at = queue.iter().position(|read| read.timer == timer)?;
            Some((channel.clone(), at))
        });
        let Some((channel, at)) = waiting else {
            return false;
        };
        let queue = self.reads.waiting.get_mut(&channel).unwrap();
        let read = queue.remove(at).unwrap();
        if queue.is_empty() {
            self.reads.waiting.remove(&channel);
        }
        let reason = "The Bitrue history request waited 30 seconds without being sent";
        let _ = cx.fail_context(&read.context, reason);
        self.advance_reads(cx);
        true
    }
    pub(crate) fn reads_message(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        socket: SocketId,
        text: &str,
    ) -> bool {
        if self.reads.socket != Some(socket) {
            return false;
        }
        let Ok(message) = serde_json::from_str::<Message<'_>>(text) else {
            return true;
        };
        if !answer_ping(cx, socket, &message) && message.event_rep == "rep" {
            self.reply(cx, &message, text);
        }
        true
    }
    fn reply(&mut self, cx: &mut Cx<'_, Pending>, message: &Message<'_>, text: &str) {
        let channel = message.channel.as_ref();
        let Some(read) = self.reads.asked.get(channel) else {
            if self.reads.silent.remove(channel) {
                self.advance_reads(cx);
            }
            return;
        };
        if !message.cb_id.is_empty() && message.cb_id != format!("engine-{}", read.timer.0) {
            return;
        }
        // Too late: the timer that is due reports it.
        if cx.now >= read.deadline || cx.validate_http_context(&read.context).is_err() {
            return;
        }
        let read = self.reads.asked.remove(channel).unwrap();
        cx.clear_timer(read.timer);
        let multiplier = cx
            .store
            .market(&read.symbol)
            .map_or(1.0, |m| m.precision.amount);
        let result = match read.kind {
            SocketReadKind::Trades { limit } => {
                history::trade_result(&read.symbol, multiplier, text, limit)
            }
            SocketReadKind::Candles { from, to, limit } => {
                candle_result(message, multiplier, (from, to), limit)
            }
        };
        match result {
            Ok(data) => {
                let _ = cx.done_context(&read.context, data);
            }
            Err(error) => {
                let _ = cx.fail_context(&read.context, error);
            }
        };
        self.advance_reads(cx);
    }
}
fn candle_result(
    message: &Message<'_>,
    multiplier: f64,
    (from, to): (Option<f64>, Option<f64>),
    limit: u32,
) -> Result<String, String> {
    if !message.status.is_empty() && message.status != "ok" {
        return Err("Bitrue candle request rejected".to_owned());
    }
    let data = message.data.ok_or("Missing Bitrue candle data")?;
    let rows: Vec<CandleWire<'_>> = serde_json::from_str(data.get()).map_err(|e| e.to_string())?;
    let candles = rows
        .iter()
        .map(|row| candle(row, multiplier).ok_or("Malformed Bitrue candle timestamp"))
        .collect::<Result<Vec<_>, _>>()?;
    let mut result: Vec<_> = candles
        .into_iter()
        .filter(|c| {
            from.is_none_or(|f| c.timestamp * 1000.0 >= f)
                && to.is_none_or(|t| c.timestamp * 1000.0 <= t)
        })
        .collect();
    safe_cex_engine::model::sort_candles_by_time(&mut result);
    result.dedup_by(|a, b| a.timestamp == b.timestamp);
    if result.len() > limit as usize {
        result.drain(..result.len() - limit as usize);
    }
    serde_json::to_string(&result).map_err(|e| e.to_string())
}
