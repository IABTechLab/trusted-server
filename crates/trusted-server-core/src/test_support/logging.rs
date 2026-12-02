//! Thread-local log capture behind the single process-wide test logger.
//!
//! [`WarningCapture`] records `warn` lines only. [`RecordCapture`] records every
//! line from `debug` to `error`, so a test can assert both what a code path logs
//! and that it logs nothing at a given level.

use std::cell::RefCell;
use std::sync::Once;

thread_local! {
    static WARNINGS: RefCell<Option<Vec<CapturedWarning>>> = const { RefCell::new(None) };
    static RECORDS: RefCell<Option<Vec<CapturedRecord>>> = const { RefCell::new(None) };
}

pub(crate) struct CapturedWarning {
    pub target: String,
    pub message: String,
}

/// One captured log line at any level from `debug` to `error`.
#[derive(Debug)]
pub(crate) struct CapturedRecord {
    pub level: log::Level,
    pub message: String,
}

struct TestLogger;

impl log::Log for TestLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Debug
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        if record.level() == log::Level::Warn {
            WARNINGS.with(|warnings| {
                if let Some(warnings) = warnings.borrow_mut().as_mut() {
                    warnings.push(CapturedWarning {
                        target: record.target().to_owned(),
                        message: record.args().to_string(),
                    });
                }
            });
        }
        RECORDS.with(|records| {
            if let Some(records) = records.borrow_mut().as_mut() {
                records.push(CapturedRecord {
                    level: record.level(),
                    message: record.args().to_string(),
                });
            }
        });
    }

    fn flush(&self) {}
}

fn install_test_logger() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        log::set_logger(&TestLogger).expect("should install the shared test logger");
        // Leave the level enabled: restoring it races captures on other threads.
        log::set_max_level(log::LevelFilter::Debug);
    });
}

pub(crate) struct WarningCapture;

impl WarningCapture {
    pub fn start() -> Self {
        install_test_logger();
        WARNINGS.with(|warnings| {
            assert!(
                warnings.borrow().is_none(),
                "should not nest warning captures"
            );
            *warnings.borrow_mut() = Some(Vec::new());
        });
        Self
    }

    pub fn take(&self) -> Vec<CapturedWarning> {
        WARNINGS.with(|warnings| {
            std::mem::take(
                warnings
                    .borrow_mut()
                    .as_mut()
                    .expect("should have an active warning capture"),
            )
        })
    }
}

impl Drop for WarningCapture {
    fn drop(&mut self) {
        WARNINGS.with(|warnings| *warnings.borrow_mut() = None);
    }
}

/// Captures every `debug` to `error` line logged on this thread while it lives.
pub(crate) struct RecordCapture;

impl RecordCapture {
    pub fn start() -> Self {
        install_test_logger();
        RECORDS.with(|records| {
            assert!(
                records.borrow().is_none(),
                "should not nest record captures"
            );
            *records.borrow_mut() = Some(Vec::new());
        });
        Self
    }

    pub fn take(&self) -> Vec<CapturedRecord> {
        RECORDS.with(|records| {
            std::mem::take(
                records
                    .borrow_mut()
                    .as_mut()
                    .expect("should have an active record capture"),
            )
        })
    }
}

impl Drop for RecordCapture {
    fn drop(&mut self) {
        RECORDS.with(|records| *records.borrow_mut() = None);
    }
}
