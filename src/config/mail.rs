//! The `[mail]` section: how each kind of email is sent, picked with `adapter`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Outgoing email.
#[derive(Clone, Default, Deserialize, JsonSchema, Serialize)]
#[serde(default)]
pub struct MailConfig {
    /// Order and account emails. (Marketing gets its own transport later, so
    /// bulk mail can't hurt the reputation of the address orders come from.)
    pub transactional: MailTransportConfig,
}

/// How one kind of email is sent, picked with `adapter`. Not `Debug`: holds a password.
#[derive(Clone, Deserialize, JsonSchema, Serialize)]
#[serde(tag = "adapter", rename_all = "snake_case")]
pub enum MailTransportConfig {
    /// Writes emails to the log instead of sending them. For development.
    Log {
        /// The sender written in the log. Default `"Shop <shop@localhost>"`.
        #[serde(default = "default_from")]
        from: String,
    },
    /// Any SMTP server: Google Workspace, Amazon SES, Mailgun, Brevo, your own…
    Smtp {
        /// The SMTP server's hostname, e.g. `smtp.gmail.com`.
        host: String,
        /// Default 587. Use 465 with `security = "tls"`.
        #[serde(default = "default_smtp_port")]
        port: u16,
        /// Login name. Without both `username` and `password`, mail is sent
        /// without logging in.
        username: Option<String>,
        /// Login password. Keep it in an env var.
        password: Option<String>,
        /// `starttls` (default), `tls` or `none`. See [`SmtpSecurity`].
        #[serde(default)]
        security: SmtpSecurity,
        /// e.g. `"Kuih Shop <orders@example.com>"`.
        from: String,
        /// Where replies go, if not to `from`.
        reply_to: Option<String>,
        /// How long one email may take to send, connecting included, before
        /// it counts as failed and is retried.
        #[serde(default = "default_smtp_timeout_secs")]
        timeout_secs: u64,
    },
}

/// How the SMTP connection is encrypted (`security`).
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SmtpSecurity {
    /// Plain connection upgraded to TLS (port 587). What most providers expect.
    #[default]
    Starttls,
    /// TLS from the first byte (port 465).
    Tls,
    /// No encryption. Only for a local test server such as Mailpit.
    None,
}

fn default_from() -> String {
    "Shop <shop@localhost>".into()
}

fn default_smtp_port() -> u16 {
    587
}

fn default_smtp_timeout_secs() -> u64 {
    30
}

impl Default for MailTransportConfig {
    fn default() -> Self {
        MailTransportConfig::Log { from: default_from() }
    }
}
