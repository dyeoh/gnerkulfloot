//! The states the shop knows for each country, for address forms and for
//! the admin's tax rule and zone editors.

use axum::{
    Json,
    http::{HeaderValue, header},
    response::IntoResponse,
};
use serde::Serialize;
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::{regions, state::AppState};

/// The list only changes with a new release, so a day of caching costs at
/// most a day's wait for a renamed state.
const CACHE: &str = "public, max-age=86400";

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(list_regions))
}

/// A country and the states an address in it may name.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(example = json!({"country": "MY", "states": [{"code": "MY-01", "name": "Johor"}]}))]
struct KnownCountry {
    /// ISO 3166-1 alpha-2, e.g. `MY`.
    country: &'static str,
    /// Every state, by ISO 3166-2 code.
    states: Vec<KnownState>,
}

/// One state of a `KnownCountry`.
#[derive(Serialize, utoipa::ToSchema)]
struct KnownState {
    /// ISO 3166-2, e.g. `MY-07`.
    code: &'static str,
    /// The name to show and send, e.g. `Penang`.
    name: &'static str,
}

/// List known states
///
/// The countries whose states the shop checks, each with every state an
/// address, tax rule or delivery zone in it may name. Offer these in a
/// picker and send `name` as the state. Countries not listed take any state.
/// The list changes only between releases, so it may be cached.
#[utoipa::path(
    get,
    path = "/regions",
    tag = "regions",
    responses(
        (status = 200, description = "Every country with a state list, by country code", body = Vec<KnownCountry>,
            headers(("Cache-Control" = String, description = "`public, max-age=86400`"))),
    ),
)]
async fn list_regions() -> impl IntoResponse {
    let body: Vec<KnownCountry> = regions::COUNTRIES
        .iter()
        .map(|c| KnownCountry {
            country: c.code,
            states: c
                .states
                .iter()
                .map(|s| KnownState {
                    code: s.code,
                    name: s.name,
                })
                .collect(),
        })
        .collect();
    ([(header::CACHE_CONTROL, HeaderValue::from_static(CACHE))], Json(body))
}
