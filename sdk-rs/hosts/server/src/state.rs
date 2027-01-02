//! Process-wide logging and counters. User labels carry a hash and optional
//! validated public chat handle; never a raw user id, URI, token, init or signature.
use serde_json::json;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// One random process incarnation, shared by health and router acknowledgements.
pub fn boot_id() -> &'static str {
    static BOOT_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BOOT_ID.get_or_init(new_boot_id)
}
fn new_boot_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).expect("OS entropy for server boot identity");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let value = u128::from_be_bytes(bytes);
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        value >> 96,
        (value >> 80) & 0xffff,
        (value >> 64) & 0xffff,
        (value >> 48) & 0xffff,
        value & 0xffff_ffff_ffff
    )
}

pub struct Log;

impl Log {
    fn line(level: &str, message: &str) {
        let line =
            json!({"level": level, "service": "exchange-server", "msg": safe_cex_engine::diagnostic::scrub(message)}).to_string();
        if level == "info" {
            println!("{line}");
        } else {
            eprintln!("{line}");
        }
        #[cfg(test)]
        log_capture::record(&line);
    }
    pub fn info(message: &str) {
        Self::line("info", message);
    }
    pub fn warn(message: &str) {
        Self::line("warn", message);
    }
    /// An error the operator reads in the journal; it carries no user's data and alerts nobody.
    pub fn error_line(message: &str) {
        Self::line("error", message);
    }
    /// An alertable condition: the journal line, and a Sentry event built only
    /// from `report` (never from `message`, which may name an account).
    pub fn error(message: &str, report: &crate::telemetry::Report<'_>) {
        let line = json!({"level": "error", "service": "exchange-server", "kind": report.kind, "msg": safe_cex_engine::diagnostic::scrub(message)})
            .to_string();
        eprintln!("{line}");
        #[cfg(test)]
        {
            log_capture::record(&line);
            log_capture::record_report(report);
        }
        crate::telemetry::capture(report);
    }
}

/// Thread-local capture of the actual Log sink, excluded from production builds.
#[cfg(test)]
pub(crate) mod log_capture {
    use std::{cell::RefCell, marker::PhantomData, rc::Rc};

    thread_local! {
        static LINES: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
        /// The Sentry reports `Log::error` captured, as their identifying fields.
        static REPORTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    // Keep the guard on the thread whose sink it captures, including across awaits.
    pub(crate) struct Capture(PhantomData<Rc<()>>);

    pub(crate) fn capture() -> Capture {
        LINES.with(|lines| {
            let mut lines = lines.borrow_mut();
            assert!(lines.is_none(), "log capture must not be nested");
            *lines = Some(Vec::new());
        });
        Capture(PhantomData)
    }

    pub(super) fn record(line: &str) {
        LINES.with(|lines| {
            if let Some(lines) = lines.borrow_mut().as_mut() {
                lines.push(line.to_owned());
            }
        });
    }

    pub(super) fn record_report(report: &crate::telemetry::Report<'_>) {
        if LINES.with(|lines| lines.borrow().is_some()) {
            REPORTS.with(|reports| {
                reports.borrow_mut().push(format!(
                    "kind={} summary={} user_id={:?} user_tag={:?} venue={:?} target={:?} \
                     error_kind={:?} venue_code={:?} startup_unloaded={:?} startup_refused={:?} \
                     route={:?} endpoint_class={:?} cause={:?} running_jobs={:?} \
                     paused_jobs={:?} pending_work={:?}",
                    report.kind,
                    report.summary,
                    report.user_id,
                    report.user_tag,
                    report.venue,
                    report.target,
                    report.error_kind,
                    report.venue_code,
                    report.startup_unloaded,
                    report.startup_refused,
                    report.route,
                    report.endpoint_class,
                    report.cause,
                    report.running_jobs,
                    report.paused_jobs,
                    report.pending_work
                ))
            });
        }
    }

    impl Capture {
        pub(crate) fn finish(self) -> Vec<String> {
            LINES.with(|lines| lines.borrow_mut().take().expect("active log capture"))
        }

        /// The reports sent so far under this capture.
        pub(crate) fn reports(&self) -> Vec<String> {
            REPORTS.with(|reports| reports.borrow().clone())
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            LINES.with(|lines| *lines.borrow_mut() = None);
            REPORTS.with(|reports| reports.borrow_mut().clear());
        }
    }
}

#[derive(Default)]
pub struct Metrics {
    pub connections: AtomicUsize,
    inits: AtomicU64,
    disposes: AtomicU64,
}

impl Metrics {
    pub fn note_init(&self) {
        self.inits.fetch_add(1, Ordering::Relaxed);
    }
    pub fn note_dispose(&self) {
        self.disposes.fetch_add(1, Ordering::Relaxed);
    }
    pub fn snapshot(&self) -> (usize, u64, u64) {
        (
            self.connections.load(Ordering::Relaxed),
            self.inits.load(Ordering::Relaxed),
            self.disposes.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn boot_identity_is_one_process_uuid_v4_and_new_process_ids_are_random() {
        let id = boot_id();
        assert_eq!(id, boot_id());
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!(matches!(&id[19..20], "8" | "9" | "a" | "b"));
        for (i, b) in id.bytes().enumerate() {
            if [8, 13, 18, 23].contains(&i) {
                assert_eq!(b, b'-');
            } else {
                assert!(b.is_ascii_hexdigit());
            }
        }
        assert_ne!(id, new_boot_id());
    }
}

#[cfg(test)]
mod credential_diagnostic_tests {
    #[test]
    fn credential_fields_never_reach_the_log_sink() {
        let key = concat!("fixture-", "log-key");
        let capture = super::log_capture::capture();
        super::Log::warn(&format!("api_key={key} passphrase={key}"));
        let lines = capture.finish();
        assert_eq!(lines.len(), 1);
        assert!(
            !lines[0].contains(key),
            "credential reached the journal sink"
        );
    }
}
