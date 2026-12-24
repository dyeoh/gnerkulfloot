//! The handles the HTTP layer and the background worker share: the database
//! pool, config and the adapters chosen from it. Built once at startup in
//! `main.rs`; services take the pieces they need, not the whole state.

use std::sync::Arc;

use sqlx::PgPool;

use crate::{
    auth::sign_in::{self, SignInAdapters},
    checkout::Pricing,
    config::Config,
    mail::{self, MailAdapter},
    payments::{self, PaymentAdapter},
    ratelimit::{MemoryRateLimiter, RateLimiter},
    shipping::{self, EasyParcel, ShippingAdapter},
    storage::Storage,
};

/// Everything a handler may need. Cheap to clone: every field is a handle.
#[derive(Clone)]
pub struct AppState {
    /// The connection pool. Services take it (or a connection from it), not
    /// the whole state.
    pub db: PgPool,
    /// The loaded config, fixed for the life of the process.
    pub config: Arc<Config>,
    /// Counts requests for the rate-limit middleware.
    pub limiter: Arc<dyn RateLimiter>,
    /// Where product images are kept.
    pub storage: Storage,
    /// Every shipping adapter this server can quote with. Which ones checkout
    /// offers is the `methods` shipping setting.
    pub shipping: Arc<[Arc<dyn ShippingAdapter>]>,
    /// `None` unless `[shipping.easyparcel]` is configured.
    pub easyparcel: Option<Arc<EasyParcel>>,
    /// `None` when online payments aren't configured.
    pub payments: Option<Arc<dyn PaymentAdapter>>,
    /// Order and account emails.
    pub mail: Arc<dyn MailAdapter>,
    /// "Sign in with …" options by id; empty when none are configured.
    pub sign_in: Arc<SignInAdapters>,
}

impl AppState {
    /// Builds the state, choosing adapters from config.
    ///
    /// # Errors
    /// Fails if an adapter can't be set up, e.g. the media directory can't be created.
    pub fn new(db: PgPool, config: Config) -> anyhow::Result<Self> {
        // Redis-backed limiting arrives with the Redis adapter; until then each
        // instance limits on its own.
        let limiter: Arc<dyn RateLimiter> = MemoryRateLimiter::new();
        let storage = Storage::from_config(&config.storage)?;
        let shipping::Shipping { easyparcel, adapters } =
            shipping::from_config(&config.shipping, &db, config.server.public_url.as_deref())?;
        let shipping = adapters.into();
        let payments = payments::from_config(&config.payments)?;
        let mail = mail::from_config(&config.mail.transactional)?;
        let sign_in = Arc::new(sign_in::from_config(&config)?);
        Ok(Self {
            db,
            config: Arc::new(config),
            limiter,
            storage,
            shipping,
            easyparcel,
            payments,
            mail,
            sign_in,
        })
    }

    /// The config and adapters that pricing a basket needs.
    #[must_use]
    pub fn pricing(&self) -> Pricing<'_> {
        Pricing {
            shop: &self.config.shop,
            checkout: &self.config.checkout,
            tax: &self.config.tax,
            shipping: &self.shipping,
        }
    }
}
