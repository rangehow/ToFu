//! Thread-local engine log capture helper for unit tests asserting structured
//! `request_error` / `request_cas_conflict` emission without scraping stderr.

use std::cell::RefCell;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CapturedEngineLog {
    pub(crate) level: String,
    pub(crate) target: String,
    pub(crate) message: String,
}

thread_local! {
    static CAPTURED: RefCell<Option<Vec<CapturedEngineLog>>> = const { RefCell::new(None) };
}

pub(crate) fn record(level: &str, target: &str, message: &str) {
    let _ = CAPTURED.try_with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            if let Some(entries) = guard.as_mut() {
                entries.push(CapturedEngineLog {
                    level: level.to_owned(),
                    target: target.to_owned(),
                    message: message.to_owned(),
                });
            }
        }
    });
}

pub(crate) struct LogCaptureGuard {
    previous: Option<Vec<CapturedEngineLog>>,
}

impl LogCaptureGuard {
    pub(crate) fn start() -> Self {
        let previous = CAPTURED.with(|slot| slot.borrow_mut().replace(Vec::new()));
        Self { previous }
    }

    pub(crate) fn take(&self) -> Vec<CapturedEngineLog> {
        CAPTURED.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default()
        })
    }
}

impl Drop for LogCaptureGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        let _ = CAPTURED.try_with(|slot| {
            if let Ok(mut guard) = slot.try_borrow_mut() {
                *guard = previous;
            }
        });
    }
}
