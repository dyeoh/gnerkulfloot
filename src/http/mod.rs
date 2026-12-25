//! HTTP routes, one module per resource. Public routes live under `/v1`,
//! admin routes under `/v1/admin`. Health probes sit at the root, outside rate
//! limiting, so load-balancer checks never get throttled.
//!
//! Every route is registered on an `OpenApiRouter`, which records it in the
//! OpenAPI spec as it adds it, so the spec served at `/openapi.json` (and
//! rendered at `/docs`) can't drift from the routes that actually exist.

use axum::{
    Json, Router,
    http::{HeaderValue, header},
    middleware,
    routing::get,
};
use tower_http::{services::ServeDir, set_header::SetResponseHeader};
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_scalar::{Scalar, Servable};

use crate::{
    config::{Quota, RateLimitConfig},
    ratelimit::{self, Limit},
    state::AppState,
    storage,
};

mod admin_catalog;
mod admin_orders;
mod admin_shipping;
mod admin_users;
mod auth;
mod catalog;
mod checkout;
pub mod docs;
mod easyparcel;
mod health;
mod payments;
mod regions;
mod setup;
mod sign_in;

/// Every route the server answers: the API, `/media` for locally stored
/// images, and, when `server.api_docs` is on, `/openapi.json` and `/docs`.
/// Rate limits are already applied per tier; [`crate::app::router`] adds the
/// middleware that applies to everything.
pub fn routes(state: &AppState) -> Router<AppState> {
    let (mut router, spec) = api_routes(Some(state)).split_for_parts();
    if let Some(root) = state.storage.local_root() {
        router = router.nest_service("/media", media(root));
    }
    if !state.config.server.api_docs {
        return router;
    }
    // Served outside every rate limit, like the health probes.
    let json = Json(spec.clone());
    router
        .route("/openapi.json", get(move || async move { json }))
        .merge(Scalar::with_url("/docs", spec))
}

/// The OpenAPI document for every API route, exactly as `/openapi.json`
/// serves it. It's built from the route registrations alone, so it needs no
/// config, database or network: `gnerkulfloot openapi` prints it, and the
/// snapshot in `api/openapi.json` is made from it.
///
/// ```
/// let spec = gnerkulfloot::http::openapi();
/// assert!(spec.paths.paths.contains_key("/v1/products"));
/// ```
#[must_use]
pub fn openapi() -> utoipa::openapi::OpenApi {
    api_routes(None).split_for_parts().1
}

/// The API's routes, with each rate-limit tier applied when `state` is
/// given. Without it (for [`openapi`]) no limits are applied: they don't
/// appear in the spec.
fn api_routes(state: Option<&AppState>) -> OpenApiRouter<AppState> {
    // Endpoints that take passwords or the setup token get a much tighter budget.
    let credentials = OpenApiRouter::new()
        .merge(auth::credential_routes())
        .merge(setup::credential_routes())
        .merge(sign_in::credential_routes())
        .merge(easyparcel::credential_routes());
    let credentials = with_limit(credentials, state, "auth", |rl| rl.auth);
    // Placing an order holds stock, so it gets its own budget.
    let ordering = with_limit(checkout::order_routes(), state, "orders", |rl| rl.orders);
    // Quoting packs the basket, which is CPU work.
    let quoting = with_limit(checkout::quote_routes(), state, "quotes", |rl| rl.quotes);

    let v1 = OpenApiRouter::new()
        .merge(auth::routes())
        .merge(admin_users::routes())
        .merge(admin_catalog::routes())
        .merge(admin_orders::routes())
        .merge(admin_shipping::routes())
        .merge(catalog::routes())
        .merge(checkout::routes())
        .merge(ordering)
        .merge(quoting)
        .merge(regions::routes())
        .merge(setup::routes())
        .merge(sign_in::routes())
        .merge(easyparcel::routes())
        .merge(credentials);
    let v1 = with_limit(v1, state, "global", |rl| rl.global);

    // Provider webhooks sit outside every rate limit; see http/payments.rs.
    let v1 = v1.merge(payments::routes());
    OpenApiRouter::with_openapi(docs::ApiDoc::openapi())
        .nest("/v1", v1)
        .merge(health::routes())
}

/// Serves locally stored images. Files are content-addressed and never
/// change, so browsers may cache them for a year.
fn media(root: &std::path::Path) -> SetResponseHeader<ServeDir, HeaderValue> {
    SetResponseHeader::overriding(
        ServeDir::new(root),
        header::CACHE_CONTROL,
        HeaderValue::from_static(storage::IMMUTABLE_CACHE),
    )
}

/// Applies a rate-limit tier to every route in `router`, with the quota
/// `quota` picks from the config (no-op when rate limiting is disabled, or
/// when there's no state because only the spec is wanted).
fn with_limit(
    router: OpenApiRouter<AppState>,
    state: Option<&AppState>,
    tier: &'static str,
    quota: fn(&RateLimitConfig) -> Quota,
) -> OpenApiRouter<AppState> {
    let Some(state) = state.filter(|s| s.config.rate_limit.enabled) else {
        return router;
    };
    let limit = Limit {
        limiter: state.limiter.clone(),
        tier,
        quota: quota(&state.config.rate_limit),
        trusted_proxies: state.config.server.trusted_proxies.clone().into(),
    };
    router.route_layer(middleware::from_fn_with_state(limit, ratelimit::enforce))
}

#[cfg(test)]
mod tests {
    /// `OpenApiRouter::route` adds a route the spec never hears about, so a
    /// handler registered that way would work but be missing from the docs.
    /// Every resource module must use `.routes(routes!(…))` instead.
    #[test]
    fn resource_routes_are_registered_with_routes_macro() {
        let modules = [
            ("admin_catalog.rs", include_str!("admin_catalog.rs")),
            ("admin_orders.rs", include_str!("admin_orders.rs")),
            ("admin_shipping.rs", include_str!("admin_shipping.rs")),
            ("admin_users.rs", include_str!("admin_users.rs")),
            ("auth.rs", include_str!("auth.rs")),
            ("catalog.rs", include_str!("catalog.rs")),
            ("checkout.rs", include_str!("checkout.rs")),
            ("easyparcel.rs", include_str!("easyparcel.rs")),
            ("health.rs", include_str!("health.rs")),
            ("payments.rs", include_str!("payments.rs")),
            ("setup.rs", include_str!("setup.rs")),
            ("sign_in.rs", include_str!("sign_in.rs")),
        ];
        for (name, source) in modules {
            assert!(
                !source.contains(".route("),
                "src/http/{name} registers a route with `.route(`; use `.routes(routes!(handler))` so it's documented"
            );
        }
    }
}
