//! A durable job queue in Postgres, for work that must happen but not inside
//! the request, like sending emails.
//!
//! Queue a job with [`enqueue`] inside the same transaction as the change
//! that causes it: if that transaction rolls back, the job never existed; if
//! it commits, the job will run even if the server crashes a moment later.
//!
//! Delivery is at least once. A worker that dies after doing a job but before
//! recording it lets the job's lock lapse, and the job runs again; so does a
//! single job that takes longer than its lock. Jobs must tolerate that (a
//! rare duplicate email is acceptable; a duplicate charge would not be, so
//! payments never run as jobs).

use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    auth::verify,
    checkout::orders,
    config::{AuthConfig, CheckoutConfig, ShopConfig},
    mail::{self, MailAdapter, OrderEmail},
};

/// How long a worker owns a claimed job before others may retry it. It's
/// counted from the moment the job starts (see [`run_due`]), so it only has
/// to outlast the slowest single job.
const LOCK_SECS: f64 = 300.0;
/// Retry delays grow 30 s, 1 min, 2 min… up to this.
const MAX_BACKOFF_SECS: f64 = 3600.0;

/// Every kind of job, with what it needs to run. Stored as JSON, so changing
/// a variant's fields must stay compatible with jobs already queued.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Job {
    /// Sends an order email to the customer. Queued at most once per order
    /// and kind of email.
    OrderEmail {
        /// The order the email is about; its current state is loaded when
        /// the job runs.
        order_id: Uuid,
        /// Which email: placed, paid, shipped or ready to collect.
        email: OrderEmail,
    },
    /// Sends a link that confirms the account's email address. The token is
    /// made when the job runs, so it's never stored in the queue in plain text.
    /// Does nothing if the address was confirmed (or the account deleted)
    /// since, or if `auth.verify_email_url` isn't set.
    VerifyEmail {
        /// The account whose current email address gets the link.
        user_id: Uuid,
    },
}

impl Job {
    fn kind(&self) -> &'static str {
        match self {
            Job::OrderEmail { .. } => "order_email",
            Job::VerifyEmail { .. } => "verify_email",
        }
    }

    /// Jobs with the same key are only queued once.
    fn dedupe_key(&self) -> Option<String> {
        match self {
            Job::OrderEmail { order_id, email } => Some(format!(
                "order_email:{order_id}:{}",
                serde_json::to_value(email).ok()?.as_str()?
            )),
            // Every resend is meant to send another link.
            Job::VerifyEmail { .. } => None,
        }
    }
}

/// Queues a job. Call inside the transaction that makes the job necessary.
/// A job whose dedupe key is already queued (or done) is silently skipped.
/// # Errors
/// The database error if the insert fails, or `sqlx::Error::Encode` if the
/// job can't be serialized. Either way the caller's transaction should roll
/// back, so the job and the change that needed it stay together.
pub async fn enqueue(conn: &mut PgConnection, job: &Job) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "INSERT INTO jobs (id, kind, payload, dedupe_key) VALUES ($1, $2, $3, $4)
         ON CONFLICT (dedupe_key) DO NOTHING",
        Uuid::now_v7(),
        job.kind(),
        crate::db::json(job)?,
        job.dedupe_key(),
    )
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum JobError {
    #[error("unreadable job payload: {0}")]
    Payload(#[from] serde_json::Error),
    #[error(transparent)]
    Checkout(#[from] crate::checkout::CheckoutError),
    #[error("template error: {0}")]
    Template(#[from] minijinja::Error),
    #[error(transparent)]
    Mail(#[from] mail::MailError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Claims and runs the jobs that are due, oldest first, until none are left.
/// Safe on any number of workers at once: each job is claimed by exactly one.
/// Returns how many jobs ran.
/// A job that fails is rescheduled with backoff (or marked failed after its
/// last attempt) and doesn't stop the others.
///
/// # Errors
/// Only database errors from claiming or recording jobs; the job's own
/// failure is recorded on its row instead.
pub async fn run_due(
    db: &PgPool,
    mail: &dyn MailAdapter,
    shop: &ShopConfig,
    checkout: &CheckoutConfig,
    auth: &AuthConfig,
) -> Result<usize, sqlx::Error> {
    let mut ran = 0;
    loop {
        // One job per claim, never a batch. A job's lease starts when it's
        // claimed, so claiming several at once starts the clock on jobs that
        // have to wait their turn: when the ones ahead are slow, the lease of
        // a job further back lapses before this worker gets to it, another
        // worker claims it, and both run it. Claimed one at a time, a job is
        // only ever owned while it's running, and a worker that dies gives up
        // (and uses an attempt of) only the job it was on.
        //
        // Oldest first: a customer must get "order received" before "payment
        // received".
        let claimed = sqlx::query!(
            "UPDATE jobs SET locked_until = now() + make_interval(secs => $1), attempts = attempts + 1
             WHERE id = (
                 SELECT id FROM jobs
                 WHERE completed_at IS NULL AND failed_at IS NULL AND run_at <= now()
                   AND (locked_until IS NULL OR locked_until < now())
                 ORDER BY run_at, created_at, id LIMIT 1
                 FOR UPDATE SKIP LOCKED
             )
             RETURNING id, kind, payload, attempts, max_attempts",
            LOCK_SECS
        )
        .fetch_optional(db)
        .await?;
        let Some(job) = claimed else {
            return Ok(ran);
        };
        ran += 1;

        let outcome = match serde_json::from_value::<Job>(job.payload.clone()) {
            Ok(parsed) => run(db, mail, shop, checkout, auth, &parsed).await,
            Err(e) => Err(e.into()),
        };
        match outcome {
            Ok(()) => {
                sqlx::query!(
                    "UPDATE jobs SET completed_at = now(), locked_until = NULL, last_error = NULL WHERE id = $1",
                    job.id
                )
                .execute(db)
                .await?;
            }
            Err(e) if job.attempts >= job.max_attempts => {
                tracing::error!(job_id = %job.id, kind = %job.kind, error = %e, "job failed for good");
                sqlx::query!(
                    "UPDATE jobs SET failed_at = now(), locked_until = NULL, last_error = $2 WHERE id = $1",
                    job.id,
                    e.to_string()
                )
                .execute(db)
                .await?;
            }
            Err(e) => {
                let delay = (30.0 * 2f64.powi(job.attempts - 1)).min(MAX_BACKOFF_SECS);
                tracing::warn!(job_id = %job.id, kind = %job.kind, attempt = job.attempts, retry_in_secs = delay, error = %e, "job failed; will retry");
                sqlx::query!(
                    "UPDATE jobs SET run_at = now() + make_interval(secs => $2), locked_until = NULL, last_error = $3
                     WHERE id = $1",
                    job.id,
                    delay,
                    e.to_string()
                )
                .execute(db)
                .await?;
            }
        }
    }
}

async fn run(
    db: &PgPool,
    mail: &dyn MailAdapter,
    shop: &ShopConfig,
    checkout: &CheckoutConfig,
    auth: &AuthConfig,
    job: &Job,
) -> Result<(), JobError> {
    match job {
        Job::OrderEmail { order_id, email } => {
            let order = orders::load(&mut *db.acquire().await?, *order_id).await?;
            let message = mail::render_order_email(*email, &order, &shop.name, checkout.payment_window_minutes)?;
            mail.send(&message).await?;
            tracing::info!(order_id = %order_id, ?email, "order email sent");
            Ok(())
        }
        Job::VerifyEmail { user_id } => {
            let Some(url) = auth.verify_email_url.as_deref() else {
                tracing::warn!(user_id = %user_id, "no auth.verify_email_url, so no confirmation email");
                return Ok(());
            };
            let mut conn = db.acquire().await?;
            let user = sqlx::query!(
                r#"SELECT email, email_verified_at IS NOT NULL AS "verified!" FROM users WHERE id = $1"#,
                user_id
            )
            .fetch_optional(&mut *conn)
            .await?;
            // Deleted, or confirmed since this was queued.
            let Some(user) = user.filter(|u| !u.verified) else {
                return Ok(());
            };
            let token = verify::issue(&mut conn, *user_id, &user.email, auth.verify_email_ttl_hours).await?;
            let link = url.replace("{token}", &token);
            let message = mail::render_verify_email(&user.email, &link, &shop.name, auth.verify_email_ttl_hours)?;
            mail.send(&message).await?;
            tracing::info!(user_id = %user_id, "confirmation email sent");
            Ok(())
        }
    }
}

/// Deletes finished jobs older than `days`, keeping failed ones for inspection.
/// # Errors
/// The database error if the delete fails.
pub async fn purge_completed(db: &PgPool, days: i32) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query!(
        "DELETE FROM jobs WHERE completed_at < now() - make_interval(days => $1)",
        days
    )
    .execute(db)
    .await?
    .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_round_trip_and_dedupe_by_order_and_email() {
        let id = Uuid::from_u128(1);
        let job = Job::OrderEmail {
            order_id: id,
            email: OrderEmail::Paid,
        };
        let json = serde_json::to_value(&job).unwrap();
        assert_eq!(json["kind"], "order_email");
        assert_eq!(serde_json::from_value::<Job>(json).unwrap(), job);
        assert_eq!(job.dedupe_key().unwrap(), format!("order_email:{id}:paid"));
        let placed = Job::OrderEmail {
            order_id: id,
            email: OrderEmail::Placed,
        };
        assert_ne!(placed.dedupe_key(), job.dedupe_key());
    }

    #[test]
    fn verify_emails_are_never_deduplicated() {
        let job = Job::VerifyEmail {
            user_id: Uuid::from_u128(2),
        };
        let json = serde_json::to_value(&job).unwrap();
        assert_eq!(json["kind"], "verify_email");
        assert_eq!(serde_json::from_value::<Job>(json).unwrap(), job);
        assert_eq!(job.dedupe_key(), None, "each resend sends a new link");
    }
}
