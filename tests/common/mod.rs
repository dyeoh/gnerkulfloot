//! Shared helpers for integration tests: build the real router over a test
//! database and fire JSON requests at it.

#![allow(dead_code, reason = "each test file uses a different subset of these helpers")]

use std::net::SocketAddr;

use axum::{
    Router,
    body::Body,
    extract::connect_info::MockConnectInfo,
    http::{Request, StatusCode, header},
    response::Response,
};
use gnerkulfloot::{
    app,
    config::{
        AuthConfig, CheckoutConfig, Config, DatabaseConfig, MailConfig, PaymentsConfig, RateLimitConfig, ServerConfig,
        SetupConfig, ShippingConfig, ShopConfig, StorageConfig, TaxConfig,
    },
    state::AppState,
};
use http_body_util::BodyExt;
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;

pub fn config() -> Config {
    Config {
        server: ServerConfig::default(),
        database: DatabaseConfig {
            url: String::new(),
            max_connections: 1,
        },
        shop: ShopConfig::default(),
        // Most tests register customers; tests of the default turn this back off.
        auth: AuthConfig {
            customer_accounts: true,
            ..Default::default()
        },
        setup: SetupConfig::default(),
        rate_limit: RateLimitConfig {
            enabled: false,
            ..Default::default()
        },
        // Every test request comes from one mocked address.
        checkout: CheckoutConfig {
            max_unpaid_per_client: 1000,
            ..Default::default()
        },
        tax: TaxConfig::default(),
        shipping: ShippingConfig::default(),
        payments: PaymentsConfig::default(),
        mail: MailConfig::default(),
        // A fresh media directory per test, so tests never see each other's files.
        storage: StorageConfig::Local {
            path: std::env::temp_dir().join(format!("gnk-test-media-{}", uuid::Uuid::new_v4())),
            public_base_url: "/media".into(),
        },
    }
}

/// The router for an already-built state, e.g. one with a test mail adapter swapped in.
pub fn router_for(state: AppState) -> Router {
    app::router(state).layer(MockConnectInfo(SocketAddr::from(([203, 0, 113, 7], 4000))))
}

pub fn router(db: PgPool, config: Config) -> Router {
    // Every request appears to come from the same client IP.
    app::router(AppState::new(db, config).unwrap()).layer(MockConnectInfo(SocketAddr::from(([203, 0, 113, 7], 4000))))
}

pub struct Res {
    pub status: StatusCode,
    pub headers: axum::http::HeaderMap,
    pub json: Value,
}

/// Sends raw bytes, e.g. an image upload.
pub async fn send_bytes(app: &Router, path: &str, token: &str, content_type: &str, body: Vec<u8>) -> Res {
    let req = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .unwrap();
    into_res(app.clone().oneshot(req).await.unwrap()).await
}

/// Creates the admin through first-time setup and returns their session token.
pub async fn admin_token(app: &Router, db: &PgPool) -> String {
    let token = gnerkulfloot::auth::setup::token(db, &SetupConfig::default())
        .await
        .unwrap()
        .unwrap();
    let body = serde_json::json!({"token": token, "email": "admin@shop.test", "password": "correct horse battery"});
    let res = send(app, "POST", "/v1/setup", None, Some(body)).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    res.json["token"].as_str().unwrap().to_owned()
}

/// Like `send`, with extra request headers.
pub async fn send_with_headers(
    app: &Router,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> Res {
    let mut req = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = match body {
        Some(b) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    into_res(app.clone().oneshot(req).await.unwrap()).await
}

pub async fn send(app: &Router, method: &str, path: &str, token: Option<&str>, body: Option<Value>) -> Res {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = match body {
        Some(b) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    into_res(app.clone().oneshot(req).await.unwrap()).await
}

async fn into_res(res: Response) -> Res {
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Res { status, headers, json }
}

/// A product with one SKU (MYR 10.00) and a Malaysian shipping rate, so orders
/// can be placed. Returns the SKU id.
pub async fn sellable_sku(app: &Router, admin: &str) -> String {
    let a = Some(admin);
    let p = send(
        app,
        "POST",
        "/v1/admin/products",
        a,
        Some(serde_json::json!({"name": "Kuih Lapis", "status": "active"})),
    )
    .await;
    let pid = p.json["id"].as_str().unwrap();
    let sku = send(
        app,
        "POST",
        &format!("/v1/admin/products/{pid}/skus"),
        a,
        Some(serde_json::json!({
            "code": "KL-1", "name": "Box of 10", "stock_available": 100, "prices": [{"currency": "MYR", "amount": 1000}]
        })),
    )
    .await;
    let zone = send(
        app,
        "POST",
        "/v1/admin/shipping/zones",
        a,
        Some(serde_json::json!({"name": "MY", "regions": [{"country": "MY"}]})),
    )
    .await;
    let zone = zone.json["id"].as_str().unwrap();
    send(
        app,
        "POST",
        &format!("/v1/admin/shipping/zones/{zone}/rates"),
        a,
        Some(serde_json::json!({"name": "Pos Laju", "currency": "MYR", "amount": 800})),
    )
    .await;
    sku.json["id"].as_str().unwrap().to_owned()
}

/// Places an order for one unit of `sku`, as a guest or (with `token`) a customer. Returns its id.
pub async fn place_order(app: &Router, sku: &str, email: &str, token: Option<&str>) -> String {
    let res = send(app, "POST", "/v1/orders", token, Some(serde_json::json!({
        "email": email, "currency": "MYR", "lines": [{"sku_id": sku, "quantity": 1}],
        "shipping_address": {"name": "Siti", "line1": "1 Jalan Ampang", "city": "Kuala Lumpur", "postcode": "50450", "country": "MY"}
    }))).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    res.json["order"]["id"].as_str().unwrap().to_owned()
}
