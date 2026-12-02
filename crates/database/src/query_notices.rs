//! Run-local capture for PostgreSQL notices emitted by SQLx.
use std::future::Future;
use std::sync::{Arc, Mutex};

const MAX_NOTICES: usize = 256;
const MAX_MESSAGE_BYTES: usize = 4096;

tokio::task_local! {
    static CURRENT: QueryNotices;
}

#[derive(Clone, Default)]
pub struct QueryNotices(Arc<Mutex<(Vec<String>, bool)>>);

impl QueryNotices {
    pub async fn capture<F: Future>(&self, future: F) -> F::Output {
        CURRENT.scope(self.clone(), future).await
    }

    pub fn current() -> Option<Self> {
        CURRENT.try_with(Clone::clone).ok()
    }

    pub fn record(&self, severity: &str, message: &str) {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if state.0.len() == MAX_NOTICES {
            state.1 = true;
            return;
        }
        let end = message.floor_char_boundary(MAX_MESSAGE_BYTES.min(message.len()));
        let suffix = if end < message.len() { "…" } else { "" };
        // SQL line comments also end at a bare carriage return.
        let message = message[..end].replace("\r\n", "\n").replace('\r', "\n");
        state.0.push(format!("{severity}: {message}{suffix}"));
    }

    pub fn drain(&self) -> Vec<String> {
        let (mut messages, overflow) =
            std::mem::take(&mut *self.0.lock().unwrap_or_else(|error| error.into_inner()));
        if overflow {
            messages.push("Additional PostgreSQL messages omitted.".into());
        }
        messages
    }
}
