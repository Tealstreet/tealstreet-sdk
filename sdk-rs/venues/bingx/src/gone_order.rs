//! How an order ended that BingX no longer lists as open (TEAL-1262).
use crate::{Bingx, Pending, managed, trading};
use safe_cex_engine::gone_order::{GoneRead, OrderEnd};
use safe_cex_engine::request_context::Scope;
use safe_cex_engine::selected_read::ReadRole;
use safe_cex_engine::{Cx, Method, Response};

pub struct Read {
    token: u64,
    id: String,
    market: String,
    step: Step,
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    /// The market's open orders, for a cancel whose answer did not say the order is gone.
    OpenOrders,
    /// The order's own row, once those orders did not show it.
    Unlisted,
    /// The order's own row.
    Own,
}

impl Bingx {
    pub(crate) fn start_gone_read(&mut self, cx: &mut Cx<'_, Pending>, read: GoneRead) {
        let Some(market) = cx.store.market(&read.symbol) else {
            cx.gone_order_read(read.token, None);
            return;
        };
        let read = Read {
            token: read.token,
            id: read.id,
            market: market.id.clone(),
            step: if read.doubted {
                Step::OpenOrders
            } else {
                Step::Own
            },
        };
        self.send_gone_read(cx, read);
    }

    fn send_gone_read(&mut self, cx: &mut Cx<'_, Pending>, read: Read) {
        let token = read.token;
        let params = crate::sign::Params::new().str("symbol", &read.market);
        let (path, params) = if read.step == Step::OpenOrders {
            (trading::OPEN_ORDERS, params)
        } else {
            (trading::ORDER, params.str("orderId", &read.id))
        };
        let sent = managed::read(
            cx,
            &self.account.slots,
            managed::Read {
                method: Method::Get,
                path,
                params,
                at: None,
            },
            Pending::GoneOrder(read),
            Scope::Background,
            ReadRole::Read { scope: None },
        );
        if sent.is_err() {
            cx.gone_order_read(token, None);
        }
    }

    pub(crate) fn gone_read_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Read,
        response: Response<'_>,
    ) {
        let (status, body) = (response.status, response.body);
        if read.step == Step::OpenOrders && trading::not_open(status, body, &read.id) {
            let step = Step::Unlisted;
            self.send_gone_read(cx, Read { step, ..read });
            return;
        }
        let end = match read.step {
            Step::OpenOrders => None,
            // Not open, and BingX keeps no record that it filled.
            Step::Unlisted if trading::no_record(status, body) => Some(OrderEnd::Cancelled),
            Step::Unlisted | Step::Own => crate::success(response)
                .ok()
                .and_then(|_| trading::order_end(body, &read.id)),
        };
        cx.gone_order_read(read.token, end);
    }

    pub(crate) fn gone_read_failed(cx: &mut Cx<'_, Pending>, read: &Read) {
        cx.gone_order_read(read.token, None);
    }
}
