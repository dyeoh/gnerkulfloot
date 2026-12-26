//! The list of known states that address forms and the admin offer.

mod common;

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;

#[sqlx::test]
async fn regions_list_malaysias_sixteen_states_for_anyone(db: PgPool) {
    let app = common::router(db, common::config());
    let res = common::send(&app, "GET", "/v1/regions", None, None).await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.headers["cache-control"], "public, max-age=86400");

    let countries = res.json.as_array().unwrap();
    assert_eq!(countries.len(), 1, "{:?}", res.json);
    assert_eq!(countries[0]["country"], "MY");
    let states = countries[0]["states"].as_array().unwrap();
    assert_eq!(states.len(), 16);
    assert_eq!(states[0], json!({"code": "MY-01", "name": "Johor"}));
    assert_eq!(states[6], json!({"code": "MY-07", "name": "Penang"}));
    assert_eq!(states[15], json!({"code": "MY-16", "name": "Putrajaya"}));
}
