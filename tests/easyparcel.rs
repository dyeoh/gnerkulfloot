//! EasyParcel, end to end against a fake EasyParcel: connecting an account,
//! keeping its login fresh, and the wallet.

mod common;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Form, Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use common::{admin_token, send};
use gnerkulfloot::{
    config::{Config, EasyParcelConfig},
    state::AppState,
};
use reqwest::Url;
use serde_json::{Value, json};
use sqlx::PgPool;

const CLIENT_ID: &str = "shop-client";
const CLIENT_SECRET: &str = "shop-secret";
const ADMIN_SITE: &str = "https://admin.test";

#[derive(Default)]
struct Books {
    /// Codes the login page handed out, each good once.
    codes: Vec<String>,
    /// The one access token and refresh token that currently work.
    access: String,
    refresh: String,
    issued: u32,
    refreshes: u32,
    /// When set, refreshing fails as if the refresh token were revoked.
    refuse_refresh: bool,
}

/// A stand-in for EasyParcel's OAuth server and Open API. Refresh tokens
/// rotate: an old one stops working, as EasyParcel may do.
#[derive(Clone)]
struct FakeEasyParcel {
    base: String,
    books: Arc<Mutex<Books>>,
}

impl FakeEasyParcel {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = FakeEasyParcel {
            base: format!("http://{}", listener.local_addr().unwrap()),
            books: Default::default(),
        };
        let app = Router::new()
            .route("/oauth/token", post(token))
            .route("/open_api/2026-09/wallet", get(wallet))
            .with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        fake
    }

    /// What EasyParcel's login page would send back after the admin allows access.
    fn code(&self) -> String {
        let code = format!("code-{}", uuid::Uuid::new_v4());
        self.books.lock().unwrap().codes.push(code.clone());
        code
    }

    fn refreshes(&self) -> u32 {
        self.books.lock().unwrap().refreshes
    }
}

fn issue(b: &mut Books) -> Value {
    b.issued += 1;
    b.access = format!("access-{}", b.issued);
    b.refresh = format!("refresh-{}", b.issued);
    json!({"access_token": b.access, "refresh_token": b.refresh, "token_type": "Bearer",
           "expires_in": 3600, "refresh_token_expires_in": 31557600})
}

async fn token(
    State(fake): State<FakeEasyParcel>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    let basic = format!("Basic {}", STANDARD.encode(format!("{CLIENT_ID}:{CLIENT_SECRET}")));
    if headers.get(header::AUTHORIZATION).and_then(|h| h.to_str().ok()) != Some(basic.as_str()) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "invalid_client"})));
    }
    let mut b = fake.books.lock().unwrap();
    match form.get("grant_type").map(String::as_str) {
        Some("authorization_code") => {
            let code = form.get("code").cloned().unwrap_or_default();
            let Some(at) = b.codes.iter().position(|c| *c == code) else {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant"})));
            };
            b.codes.remove(at);
            assert_eq!(form["redirect_uri"], "http://api.test/v1/shipping/easyparcel/callback");
            (StatusCode::OK, Json(issue(&mut b)))
        }
        Some("refresh_token") => {
            if b.refuse_refresh || form.get("refresh_token") != Some(&b.refresh) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "invalid_grant", "message": "refresh token is not valid"})),
                );
            }
            b.refreshes += 1;
            (StatusCode::OK, Json(issue(&mut b)))
        }
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "unsupported_grant_type"})),
        ),
    }
}

async fn wallet(State(fake): State<FakeEasyParcel>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    let b = fake.books.lock().unwrap();
    let ok = headers.get(header::AUTHORIZATION).and_then(|h| h.to_str().ok())
        == Some(format!("Bearer {}", b.access).as_str());
    if !ok {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"status_code": 401, "message": "Invalid access token"})),
        );
    }
    (
        StatusCode::OK,
        Json(json!({"status_code": 200, "message": "Success", "data": {
            "wallet": [{"balance": 123.45, "currency": "MYR"}],
            "free_credit_wallet": [{"balance": 0, "currency": "MYR"}],
        }})),
    )
}

fn token_key() -> String {
    STANDARD.encode([7u8; 32])
}

fn config(fake: &FakeEasyParcel) -> Config {
    let mut config = common::config();
    config.server.public_url = Some("http://api.test".into());
    config.server.cors_origins = vec![ADMIN_SITE.into()];
    config.shipping.easyparcel = Some(EasyParcelConfig {
        client_id: CLIENT_ID.into(),
        client_secret: CLIENT_SECRET.into(),
        token_key: token_key(),
        quote_timeout_secs: 5,
        api_base: Some(fake.base.clone()),
    });
    config
}

/// Starts a connect and returns EasyParcel's login URL query.
async fn start(app: &Router, admin: &str) -> HashMap<String, String> {
    let res = send(
        app,
        "POST",
        "/v1/admin/shipping/easyparcel/connect",
        Some(admin),
        Some(json!({"return_to": format!("{ADMIN_SITE}/settings")})),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    let url = Url::parse(res.json["authorize_url"].as_str().unwrap()).unwrap();
    assert!(url.as_str().ends_with(&format!("?{}", url.query().unwrap())));
    assert_eq!(url.path(), "/oauth/login");
    url.query_pairs().into_owned().collect()
}

/// EasyParcel sends the admin back; returns the admin site URL's query.
async fn callback(app: &Router, query: &str) -> common::Res {
    send(
        app,
        "GET",
        &format!("/v1/shipping/easyparcel/callback?{query}"),
        None,
        None,
    )
    .await
}

fn back_to_admin(res: &common::Res) -> HashMap<String, String> {
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{:?}", res.json);
    let url = Url::parse(res.headers[header::LOCATION].to_str().unwrap()).unwrap();
    assert_eq!(
        url.as_str().split('?').next(),
        Some(format!("{ADMIN_SITE}/settings").as_str())
    );
    url.query_pairs().into_owned().collect()
}

async fn connect(app: &Router, admin: &str, fake: &FakeEasyParcel) {
    let params = start(app, admin).await;
    let back = callback(app, &format!("state={}&code={}", params["state"], fake.code())).await;
    assert_eq!(
        back_to_admin(&back).get("easyparcel").map(String::as_str),
        Some("connected")
    );
}

async fn status(app: &Router, admin: &str) -> Value {
    let res = send(app, "GET", "/v1/admin/shipping/easyparcel", Some(admin), None).await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    res.json
}

#[sqlx::test]
async fn an_admin_connects_the_account_and_sees_the_wallet(db: PgPool) {
    let fake = FakeEasyParcel::start().await;
    let app = common::router(db.clone(), config(&fake));
    let admin = admin_token(&app, &db).await;
    assert_eq!(status(&app, &admin).await["connection"], Value::Null);

    let params = start(&app, &admin).await;
    assert_eq!(params["client_id"], CLIENT_ID);
    assert_eq!(
        params["redirect_uri"],
        "http://api.test/v1/shipping/easyparcel/callback"
    );
    let state = params["state"].clone();
    let back = callback(&app, &format!("state={state}&code={}", fake.code())).await;
    assert_eq!(back_to_admin(&back)["easyparcel"], "connected");

    let s = status(&app, &admin).await;
    assert_eq!(s["configured"], true);
    assert_eq!(s["connection"]["connected_by"], "admin@shop.test");
    assert_eq!(s["wallet"], json!([{"amount": 12345, "currency": "MYR"}]));

    // The tokens are stored encrypted, never as they are.
    let row = sqlx::query!("SELECT access_token, refresh_token FROM easyparcel_account")
        .fetch_one(&db)
        .await
        .unwrap();
    for (sealed, plain) in [(&row.access_token, "access-1"), (&row.refresh_token, "refresh-1")] {
        assert!(
            !sealed.windows(plain.len()).any(|w| w == plain.as_bytes()),
            "{plain} is stored in plain text"
        );
    }

    // The state works once.
    let again = callback(&app, &format!("state={state}&code={}", fake.code())).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
}

#[sqlx::test]
async fn connecting_is_for_our_own_sites_and_can_be_cancelled(db: PgPool) {
    let fake = FakeEasyParcel::start().await;
    let app = common::router(db.clone(), config(&fake));
    let admin = admin_token(&app, &db).await;

    let elsewhere = send(
        &app,
        "POST",
        "/v1/admin/shipping/easyparcel/connect",
        Some(&admin),
        Some(json!({"return_to": "https://evil.test/settings"})),
    )
    .await;
    assert_eq!(elsewhere.status, StatusCode::BAD_REQUEST);

    let params = start(&app, &admin).await;
    let back = callback(&app, &format!("state={}&error=access_denied", params["state"])).await;
    let query = back_to_admin(&back);
    assert_eq!(
        (query["easyparcel"].as_str(), query["reason"].as_str()),
        ("error", "cancelled")
    );

    let params = start(&app, &admin).await;
    let back = callback(&app, &format!("state={}&code=made-up", params["state"])).await;
    assert_eq!(back_to_admin(&back)["reason"], "failed");
    assert_eq!(status(&app, &admin).await["connection"], Value::Null);

    assert_eq!(
        callback(&app, "state=never-issued&code=x").await.status,
        StatusCode::BAD_REQUEST
    );
}

#[sqlx::test]
async fn an_expiring_login_is_refreshed_once_however_many_ask(db: PgPool) {
    let fake = FakeEasyParcel::start().await;
    let app = common::router(db.clone(), config(&fake));
    let admin = admin_token(&app, &db).await;
    connect(&app, &admin, &fake).await;
    sqlx::query!("UPDATE easyparcel_account SET access_expires_at = now() - interval '1 minute'")
        .execute(&db)
        .await
        .unwrap();

    let asks = (0..8).map(|_| {
        let (app, admin) = (app.clone(), admin.clone());
        tokio::spawn(async move { status(&app, &admin).await })
    });
    for s in futures_join(asks).await {
        assert_eq!(s["wallet"][0]["amount"], 12345, "{s}");
    }
    assert_eq!(fake.refreshes(), 1, "rotating refresh tokens must be used once");
}

#[sqlx::test]
async fn a_refused_token_is_refreshed_and_the_call_retried(db: PgPool) {
    let fake = FakeEasyParcel::start().await;
    let app = common::router(db.clone(), config(&fake));
    let admin = admin_token(&app, &db).await;
    connect(&app, &admin, &fake).await;
    // EasyParcel revokes the access token early, e.g. after a password change.
    fake.books.lock().unwrap().access = "rotated-elsewhere".into();

    assert_eq!(status(&app, &admin).await["wallet"][0]["amount"], 12345);
    assert_eq!(fake.refreshes(), 1);
}

#[sqlx::test]
async fn a_dead_refresh_token_asks_for_a_reconnect(db: PgPool) {
    let fake = FakeEasyParcel::start().await;
    let app = common::router(db.clone(), config(&fake));
    let admin = admin_token(&app, &db).await;
    connect(&app, &admin, &fake).await;
    fake.books.lock().unwrap().refuse_refresh = true;
    sqlx::query!("UPDATE easyparcel_account SET access_expires_at = now()")
        .execute(&db)
        .await
        .unwrap();

    let s = status(&app, &admin).await;
    assert_eq!(s["wallet"], Value::Null);
    assert!(s["problem"].as_str().unwrap().contains("connect it again"), "{s}");

    let gone = send(&app, "DELETE", "/v1/admin/shipping/easyparcel", Some(&admin), None).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    assert_eq!(status(&app, &admin).await["connection"], Value::Null);
}

#[sqlx::test]
async fn only_admins_and_only_when_configured(db: PgPool) {
    let fake = FakeEasyParcel::start().await;
    let app = common::router(db.clone(), config(&fake));
    admin_token(&app, &db).await;
    let customer = send(
        &app,
        "POST",
        "/v1/auth/register",
        None,
        Some(json!({"email": "c@shop.test", "password": "a long enough password"})),
    )
    .await;
    let customer = customer.json["token"].as_str().unwrap();
    for (method, path) in [
        ("GET", "/v1/admin/shipping/easyparcel"),
        ("POST", "/v1/admin/shipping/easyparcel/connect"),
    ] {
        let res = send(
            &app,
            method,
            path,
            Some(customer),
            Some(json!({"return_to": ADMIN_SITE})),
        )
        .await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{method} {path}");
    }

    let plain = common::router(db.clone(), common::config());
    let admin = common::send(
        &plain,
        "POST",
        "/v1/auth/login",
        None,
        Some(json!({"email": "admin@shop.test", "password": "correct horse battery"})),
    )
    .await;
    let admin = admin.json["token"].as_str().unwrap();
    assert_eq!(status(&plain, admin).await["configured"], false);
    let res = send(
        &plain,
        "POST",
        "/v1/admin/shipping/easyparcel/connect",
        Some(admin),
        Some(json!({"return_to": ADMIN_SITE})),
    )
    .await;
    assert_eq!(res.json["code"], "easyparcel_not_configured");
}

#[sqlx::test]
async fn a_bad_token_key_stops_startup(db: PgPool) {
    let fake = FakeEasyParcel::start().await;
    let mut config = config(&fake);
    config.shipping.easyparcel.as_mut().unwrap().token_key = "too-short".into();
    assert!(AppState::new(db.clone(), config).is_err());

    let mut listed = common::config();
    listed
        .shipping
        .adapters
        .push(gnerkulfloot::config::ShippingAdapterKind::Easyparcel);
    assert!(
        AppState::new(db, listed).is_err(),
        "easyparcel listed without its section"
    );
}

async fn futures_join<T: Send + 'static>(tasks: impl Iterator<Item = tokio::task::JoinHandle<T>>) -> Vec<T> {
    let mut out = Vec::new();
    for t in tasks.collect::<Vec<_>>() {
        out.push(t.await.unwrap());
    }
    out
}
