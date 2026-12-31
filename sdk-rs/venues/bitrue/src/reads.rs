//! Candle and trade history. Bitrue answers both only over its WebSocket, so these reads use a
//! connection of their own: hosts keep the public feed closed (the candle server) or shared (hosted
//! accounts), and a rejected history request drops the connection it came in on. One connection
//! serves every read of the engine. It opens with the first and closes once idle.
use super::*;

const READ_TIMEOUT_MS: f64 = 5_000.0;
const IDLE_CLOSE_MS: f64 = 30_000.0;
const MAX_WAITING: usize = 32;
const MAX_ROWS: u32 = 300;

#[derive(Default)]
pub(crate) struct Reads {
    socket: Option<SocketId>,
    open: bool,
    idle: Option<TimerId>,
    /// Answers name only their channel, so each channel has one request out at a time: its first.
    queues: HashMap<String, Vec<SocketRead>>,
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
}

impl Bitrue {
    fn socket_read_policy() -> Policy {
        Policy {
            operation: Operation::Read,
            credential: None,
            timeout_ms: READ_TIMEOUT_MS as u32,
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
        if self.reads.queues.values().map(Vec::len).sum::<usize>() >= MAX_WAITING {
            let _ = cx.fail_context(&context, "Too many Bitrue history requests are waiting");
            return;
        }
        if let Some(idle) = self.reads.idle.take() {
            cx.clear_timer(idle);
        }
        let channel = topic(&symbol, suffix);
        let queue = self.reads.queues.entry(channel.clone()).or_default();
        queue.push(SocketRead {
            context,
            symbol,
            kind,
            timer: cx.set_timer(READ_TIMEOUT_MS),
        });
        let first = queue.len() == 1;
        if self.reads.socket.is_none() {
            self.open_reads(cx);
        } else if first && self.reads.open {
            self.send_first(cx, &channel);
        }
    }
    fn open_reads(&mut self, cx: &mut Cx<'_, Pending>) {
        // Not the public role, which hosts keep closed on engines without a feed of their own.
        let spec = safe_cex_engine::SocketSpec::new(PUBLIC).channel(SocketChannel::Business);
        let socket = cx.connect(spec);
        if socket.0 == 0 {
            self.fail_reads(cx, "Bitrue history is not available on this connection");
            return;
        }
        self.reads.socket = Some(socket);
    }
    fn close_reads(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(socket) = self.reads.socket.take() {
            cx.close(socket);
        }
        self.reads.open = false;
    }
    fn fail_reads(&mut self, cx: &mut Cx<'_, Pending>, reason: &str) {
        for read in self.reads.queues.drain().flat_map(|(_, queue)| queue) {
            cx.clear_timer(read.timer);
            let _ = cx.fail_context(&read.context, reason);
        }
    }
    fn send_first(&self, cx: &mut Cx<'_, Pending>, channel: &str) {
        let (Some(socket), Some(read)) = (
            self.reads.socket,
            self.reads
                .queues
                .get(channel)
                .and_then(|queue| queue.first()),
        ) else {
            return;
        };
        // An expired read stays first until its own timer reports it.
        if cx.validate_http_context(&read.context).is_err() {
            return;
        }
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
        for channel in self.reads.queues.keys().cloned().collect::<Vec<_>>() {
            self.send_first(cx, &channel);
        }
        true
    }
    pub(crate) fn reads_closed(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) -> bool {
        if self.reads.socket != Some(socket) {
            return false;
        }
        self.reads.socket = None;
        self.reads.open = false;
        if let Some(idle) = self.reads.idle.take() {
            cx.clear_timer(idle);
        }
        self.fail_reads(cx, "Bitrue closed the history connection before answering");
        true
    }
    pub(crate) fn reads_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.reads.idle == Some(timer) {
            self.reads.idle = None;
            self.close_reads(cx);
            return true;
        }
        let mut queues = self.reads.queues.values_mut();
        let Some(read) = queues.find_map(|queue| {
            let at = queue.iter().position(|read| read.timer == timer)?;
            Some(queue.remove(at))
        }) else {
            return false;
        };
        let reason = if self.reads.open {
            "Bitrue did not answer the history request within 5 seconds"
        } else {
            "The Bitrue history connection did not open within 5 seconds"
        };
        let _ = cx.fail_context(&read.context, reason);
        // A late answer would pass for the next one on its channel, so the connection goes too.
        self.close_reads(cx);
        self.fail_reads(
            cx,
            "The Bitrue history connection closed: an earlier request got no answer",
        );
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
        let Some(queue) = self.reads.queues.get_mut(message.channel.as_ref()) else {
            return;
        };
        let Some(read) = queue.first() else {
            return;
        };
        if !message.cb_id.is_empty() && message.cb_id != format!("engine-{}", read.timer.0) {
            return;
        }
        if cx.validate_http_context(&read.context).is_err() {
            return;
        }
        let read = queue.remove(0);
        if queue.is_empty() {
            self.reads.queues.remove(message.channel.as_ref());
        }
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
        if self.reads.queues.is_empty() {
            self.reads.idle = Some(cx.set_timer(IDLE_CLOSE_MS));
        } else {
            self.send_first(cx, &message.channel);
        }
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
