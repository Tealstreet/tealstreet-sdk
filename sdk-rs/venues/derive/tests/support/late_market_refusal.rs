//! Hands Derive a market refusal for a request that is live, then for one already retired.
use super::*;
use safe_cex_engine::{Command, SocketId, Venue};

struct Replies {
    derive: Derive,
    retired: bool,
}
impl Venue for Replies {
    type Pending = Pending;
    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        let context = cx.http_context(Scope::Background, policy()).unwrap();
        if self.retired {
            cx.finish_http_context(&context).unwrap();
        }
        let pending = Pending::Markets {
            context,
            page: 1,
            rows: vec![],
            signing: HashMap::new(),
            symbols: HashSet::new(),
            invalid: false,
        };
        let response = Response {
            status: 200,
            headers: "",
            body: r#"{"error":{"code":16000,"message":"You are in a restricted region"}}"#,
        };
        self.derive.on_stream_error(cx, pending, response);
    }
    fn on_open(&mut self, _: &mut Cx<'_, Pending>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: u16) {}
    fn on_timer(&mut self, _: &mut Cx<'_, Pending>, _: TimerId) {}
    fn on_command(&mut self, _: &mut Cx<'_, Pending>, _: Command) {}
    fn on_response(&mut self, _: &mut Cx<'_, Pending>, _: Pending, _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, Pending>, _: Pending, _: &str) {}
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

#[test]
fn only_a_live_requests_refusal_ends_the_account_check() {
    for retired in [false, true] {
        let mut engine = safe_cex_engine::test_support::seeded_engine(Replies {
            derive: Derive::new(Options::default()),
            retired,
        });
        engine.start(1_000.);
        let ended = engine.drain_actions().any(|action| {
            matches!(
                action,
                safe_cex_engine::Action::Notice(safe_cex_engine::Notice::StartupFailed { .. })
            )
        });
        assert_eq!(ended, !retired, "retired: {retired}");
    }
}
