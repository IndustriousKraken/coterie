//! Dev/test email sender: writes the message to tracing logs instead of
//! actually sending. Useful for local development and for CI.
//!
//! This is also the mode a fresh install runs in until SMTP is
//! configured, so what it logs by default is the envelope only. A body
//! can carry a password-reset or verification link, and is logged at
//! debug level for the developer who asks for it.

use async_trait::async_trait;

use super::{EmailMessage, EmailSender};
use crate::error::Result;

pub struct LogSender {
    pub from_address: String,
    pub from_name: String,
}

impl LogSender {
    pub fn new(from_address: String, from_name: String) -> Self {
        Self {
            from_address,
            from_name,
        }
    }
}

#[async_trait]
impl EmailSender for LogSender {
    async fn send(&self, message: &EmailMessage) -> Result<()> {
        tracing::info!(
            "Email (log mode, not sent) from {} <{}> to {} — subject: {} \
             (body is logged at debug level: RUST_LOG=debug)",
            self.from_name,
            self.from_address,
            message.to,
            message.subject,
        );
        tracing::debug!(
            "---- Text body of the email to {} ----\n{}\n========================",
            message.to,
            message.text_body,
        );
        Ok(())
    }
}
