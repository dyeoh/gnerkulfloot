//! The `smtp` mail adapter. Works with any SMTP server; for Google Workspace
//! use `smtp.gmail.com:587` with an app password, or Workspace's SMTP relay.

use std::time::Duration;

use async_trait::async_trait;
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Mailbox, MultiPart},
    transport::smtp::authentication::Credentials,
};

use super::{Email, MailAdapter, MailError};
use crate::config::{MailTransportConfig, SmtpSecurity};

/// Sends email through an SMTP server, set up from `[mail.transactional]`
/// with `adapter = "smtp"`. One connection pool, shared by every send.
pub struct Smtp {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
    reply_to: Option<Mailbox>,
    /// The longest one send may take, from connecting to the server's last answer.
    timeout: Duration,
}

fn mailbox(address: &str) -> Result<Mailbox, MailError> {
    address
        .parse()
        .map_err(|_| MailError::InvalidAddress(address.to_owned()))
}

impl Smtp {
    /// # Errors
    /// `Transport` if `cfg` isn't an SMTP config ([`super::from_config`]
    /// never passes one) or the relay address is unusable.
    pub fn new(cfg: &MailTransportConfig) -> Result<Self, MailError> {
        let MailTransportConfig::Smtp {
            host,
            port,
            username,
            password,
            security,
            from,
            reply_to,
            timeout_secs,
        } = cfg
        else {
            return Err(MailError::Transport("Smtp::new needs an smtp config".into()));
        };
        let transport_err = |e: lettre::transport::smtp::Error| MailError::Transport(e.to_string());
        // Zero would fail every send before it started.
        let timeout = Duration::from_secs((*timeout_secs).max(1));
        let mut builder = match security {
            SmtpSecurity::Starttls => {
                AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host).map_err(transport_err)?
            }
            SmtpSecurity::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(host).map_err(transport_err)?,
            SmtpSecurity::None => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host),
        }
        .port(*port)
        // Only bounds connecting; `send` bounds the whole exchange.
        .timeout(Some(timeout));
        if let (Some(user), Some(pass)) = (username, password) {
            builder = builder.credentials(Credentials::new(user.clone(), pass.clone()));
        }
        Ok(Self {
            transport: builder.build(),
            from: mailbox(from)?,
            reply_to: reply_to.as_deref().map(mailbox).transpose()?,
            timeout,
        })
    }
}

#[async_trait]
impl MailAdapter for Smtp {
    fn id(&self) -> &'static str {
        "smtp"
    }

    async fn send(&self, email: &Email) -> Result<(), MailError> {
        let mut builder = Message::builder()
            .from(self.from.clone())
            .to(mailbox(&email.to)?)
            .subject(&email.subject);
        if let Some(reply_to) = &self.reply_to {
            builder = builder.reply_to(reply_to.clone());
        }
        let message = builder
            .multipart(MultiPart::alternative_plain_html(
                email.text.clone(),
                email.html.clone(),
            ))
            .map_err(|e| MailError::Build(e.to_string()))?;
        // lettre's own timeout only covers connecting. A server that accepts
        // the connection and then goes quiet would hold the worker, and every
        // job queued behind this one, for good. Giving up is a failed send
        // like any other: the job is retried later. The server may have taken
        // the email just before going quiet, so a retry can send it twice,
        // which jobs already have to tolerate.
        match tokio::time::timeout(self.timeout, self.transport.send(message)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(MailError::Transport(e.to_string())),
            Err(_) => Err(MailError::Transport(format!(
                "no answer within {} s (mail.transactional.timeout_secs)",
                self.timeout.as_secs()
            ))),
        }
    }
}
