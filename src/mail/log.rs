//! The `log` mail adapter: logs emails instead of sending them, and keeps
//! them in memory so tests can read them back.

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use super::{Email, MailAdapter, MailError};

/// Logs each email instead of sending it, and remembers it. For development
/// and tests; clones share one outbox.
#[derive(Clone)]
pub struct Log {
    from: String,
    sent: Arc<Mutex<Vec<Email>>>,
}

impl Log {
    /// An adapter with an empty outbox. `from` only appears in the log line.
    #[must_use]
    pub fn new(from: String) -> Self {
        Self {
            from,
            sent: Arc::default(),
        }
    }

    /// Everything "sent" so far, oldest first.
    pub fn outbox(&self) -> Vec<Email> {
        self.sent.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

#[async_trait]
impl MailAdapter for Log {
    fn id(&self) -> &'static str {
        "log"
    }

    async fn send(&self, email: &Email) -> Result<(), MailError> {
        tracing::info!(from = %self.from, to = %email.to, subject = %email.subject, "email (log adapter, not sent)\n{}", email.text);
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(email.clone());
        Ok(())
    }
}
