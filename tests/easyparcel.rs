//! EasyParcel, end to end against a fake EasyParcel that serves answers
//! recorded from the real sandbox: connecting an account, keeping its login
//! fresh, the wallet, and live prices at checkout.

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
use common::{admin_token, send, send_with_headers};
use gnerkulfloot::{
    config::{Config, EasyParcelConfig},
    state::AppState,
    worker,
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
    /// How the quotations endpoint behaves.
    quotes: Quotes,
    /// Quotation requests received, newest last.
    quote_requests: Vec<Value>,
    /// How booking behaves, and the bookings received.
    submits: Submits,
    submit_requests: Vec<Value>,
    /// Whether cancelling succeeds, and the cancellations received.
    cancel_refused: bool,
    cancel_requests: Vec<Value>,
    /// When set, asking for a shipment's details fails with HTTP 500.
    details_down: bool,
    /// The shipments booked here, oldest first.
    parcels: Vec<Parcel>,
}

/// A shipment the fake has booked, and where it is.
#[derive(Clone)]
struct Parcel {
    number: String,
    awb: Option<String>,
    reference: String,
    /// (status code, when), oldest first; the last is the current status.
    log: Vec<(i32, &'static str)>,
}

fn status_text(code: i32) -> &'static str {
    match code {
        0 => "Cancelled",
        2 => "To Be Collected",
        3 => "Collected",
        4 => "Delivery In Transit",
        5 => "Delivered",
        7 => "Schedule In Arrangement",
        _ => "On Hold",
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Submits {
    /// The recorded sandbox booking, with a fresh shipment number each time.
    #[default]
    Booked,
    /// EasyParcel refuses this shipment.
    Refused,
    /// Not enough wallet credit.
    NoCredit,
    /// HTTP 500, and nothing was booked.
    Down,
    /// Booked, but the answer never arrives (HTTP 500).
    LostAnswer,
    /// Booked, with no tracking number assigned yet.
    NoAwbYet,
    /// Books the first parcel asked for and refuses the rest.
    RefuseAfterFirst,
}

const SUBMITTED: &str = include_str!("fixtures/easyparcel/submit_orders.json");
const CANCEL_REFUSED: &str = include_str!("fixtures/easyparcel/cancel_refused.json");

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Quotes {
    /// The recorded sandbox answer.
    #[default]
    Recorded,
    /// HTTP 500.
    Down,
    /// Answers after 3 s.
    Slow,
    /// HTTP 200 with `"status_code": 400` inside, as EasyParcel does for some errors.
    RefusedInside,
}

const QUOTATIONS: &str = include_str!("fixtures/easyparcel/quotations.json");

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
            books: Arc::default(),
        };
        let app = Router::new()
            .route("/oauth/token", post(token))
            .route("/open_api/2026-09/wallet", get(wallet))
            .route("/open_api/2026-09/shipment/quotations", post(quotations))
            .route("/open_api/2026-09/shipment/submit_orders", post(submit_orders))
            .route("/open_api/2026-09/shipment/cancel", post(cancel))
            .route("/open_api/2026-09/shipment/details", post(details))
            .route("/open_api/2026-09/shipment/tracking_status", post(tracking_status))
            .route("/open_api/2026-09/shipment/list", post(list))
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

    fn quote_requests(&self) -> Vec<Value> {
        self.books.lock().unwrap().quote_requests.clone()
    }

    fn set_quotes(&self, mode: Quotes) {
        self.books.lock().unwrap().quotes = mode;
    }
}

async fn submit_orders(
    State(fake): State<FakeEasyParcel>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if !authorized(&fake, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"status_code": 401, "message": "Invalid access token"})),
        );
    }
    // Each parcel asked for: ES-TEST-{request} for the first, then -2, -3…
    let (mode, numbers) = {
        let mut b = fake.books.lock().unwrap();
        let n = b.submit_requests.len() + 1;
        let mut numbers = Vec::new();
        for (k, shipment) in body["shipment"].as_array().unwrap().iter().enumerate() {
            let suffix = if k == 0 {
                n.to_string()
            } else {
                format!("{n}-{}", k + 1)
            };
            let booked = match b.submits {
                Submits::Booked | Submits::LostAnswer | Submits::NoAwbYet => true,
                Submits::RefuseAfterFirst => k == 0,
                _ => false,
            };
            if booked {
                let awb = (b.submits != Submits::NoAwbYet).then(|| format!("EPTEST{suffix}"));
                b.parcels.push(Parcel {
                    number: format!("ES-TEST-{suffix}"),
                    awb,
                    reference: shipment["reference"].as_str().unwrap_or_default().to_owned(),
                    log: vec![(7, "2026-10-14T04:44:02.786Z")],
                });
            }
            numbers.push((suffix, booked));
        }
        b.submit_requests.push(body);
        (b.submits, numbers)
    };
    let refusal = |reason: &str| json!({"status": "error", "errors": [reason]});
    let refused = |reason: &str| {
        json!({"status_code": 200, "message": "0 request success, 1 request error.", "data": [
            {"order_details": null, "shipments": [refusal(reason)]}]})
    };
    match mode {
        Submits::Booked | Submits::NoAwbYet | Submits::RefuseAfterFirst => {
            let recorded: Value = serde_json::from_str(SUBMITTED).unwrap();
            let shipments: Vec<Value> = numbers
                .iter()
                .map(|(suffix, booked)| {
                    if !booked {
                        return refusal("Parcel exceeds the courier's size limit");
                    }
                    let mut text = recorded["data"][0]["shipments"][0]
                        .to_string()
                        .replace("ES-2610-KAKWV", &format!("ES-TEST-{suffix}"));
                    if mode == Submits::NoAwbYet {
                        text = text.replace("\"EPSAMPLE17919530427797680350\"", "null");
                    }
                    let text = text.replace("EPSAMPLE17919530427797680350", &format!("EPTEST{suffix}"));
                    serde_json::from_str(&text).unwrap()
                })
                .collect();
            let mut answer = recorded;
            answer["data"][0]["shipments"] = json!(shipments);
            (StatusCode::OK, Json(answer))
        }
        Submits::LostAnswer => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"message": "gateway timeout"})),
        ),
        Submits::Refused => (StatusCode::OK, Json(refused("Receiver postcode is not serviceable"))),
        Submits::NoCredit => (StatusCode::OK, Json(refused("Insufficient credit balance"))),
        Submits::Down => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"message": "oops"}))),
    }
}

async fn cancel(
    State(fake): State<FakeEasyParcel>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if !authorized(&fake, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"status_code": 401, "message": "Invalid access token"})),
        );
    }
    let refused = {
        let mut b = fake.books.lock().unwrap();
        let numbers: Vec<Value> = body["cancel_list"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["shipment_number"].clone())
            .collect();
        b.cancel_requests.push(body);
        if !b.cancel_refused {
            let data: Vec<Value> = numbers
                .iter()
                .map(|n| json!({"status": "success", "message": "Shipment Cancelled", "shipment_number": n}))
                .collect();
            return (
                StatusCode::OK,
                Json(json!({"status_code": 200, "message": "requests success", "data": data})),
            );
        }
        serde_json::from_str::<Value>(CANCEL_REFUSED).unwrap()
    };
    (StatusCode::OK, Json(refused))
}

async fn details(
    State(fake): State<FakeEasyParcel>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if !authorized(&fake, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"status_code": 401, "message": "Invalid access token"})),
        );
    }
    let b = fake.books.lock().unwrap();
    if b.details_down {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"status_code": 500, "message": "Server Error"})),
        );
    }
    let number = body["shipment_number"].as_str().unwrap_or_default();
    let Some(p) = b.parcels.iter().find(|p| p.number == number) else {
        // As EasyParcel does: HTTP 200, the refusal inside.
        return (
            StatusCode::OK,
            Json(
                json!({"status_code": 400, "message": format!("No Order with shipment_number {number} found from this account"), "data": []}),
            ),
        );
    };
    let code = p.log.last().unwrap().0;
    (
        StatusCode::OK,
        Json(json!({"status_code": 200, "message": "success", "data": [{
            "shipment_number": p.number, "order_number": "EI-TEST",
            "shipment_details": {"shipment_status_code": code, "shipment_status": status_text(code), "awb_number": p.awb,
                "awb_url": p.awb.as_ref().map(|_| format!("https://app.easyparcel.com/label/{}", p.number)),
                "tracking_url": p.awb.as_ref().map(|a| format!("https://app.easyparcel.com/tools/easytrack/details?awb={a}")),
                "reference": p.reference},
            "courier": {"courier_name": "J&T Express (Malaysia) Sdn. Bhd.", "service_id": "EP-CS050"},
        }]})),
    )
}

async fn tracking_status(
    State(fake): State<FakeEasyParcel>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if !authorized(&fake, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"status_code": 401, "message": "Invalid access token"})),
        );
    }
    let b = fake.books.lock().unwrap();
    let results: Vec<Value> = body["awb_numbers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|awb| match b.parcels.iter().find(|p| p.awb.as_deref() == awb.as_str()) {
            None => json!({"awb_number": awb, "status": "not_found", "message": "AWB number not found"}),
            Some(p) => {
                let (code, at) = *p.log.last().unwrap();
                json!({"status": "success", "awb_number": awb, "shipment_number": p.number,
                    "latest_shipment_status_code": code, "latest_tracking_status": status_text(code), "latest_event_date": at,
                    "status_log": p.log.iter().map(|(c, at)| json!({"event_date": at, "shipment_status_code": c,
                        "tracking_status": status_text(*c), "location": if *c == 4 { json!("Kuching hub") } else { Value::Null }})).collect::<Vec<_>>()})
            }
        })
        .collect();
    (
        StatusCode::OK,
        Json(json!({"status_code": 200, "message": "ok", "data": {"results": results}})),
    )
}

async fn list(State(fake): State<FakeEasyParcel>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if !authorized(&fake, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"status_code": 401, "message": "Invalid access token"})),
        );
    }
    let b = fake.books.lock().unwrap();
    // Like EasyParcel's: newest first, and no reference.
    let data: Vec<Value> = b
        .parcels
        .iter()
        .rev()
        .map(|p| json!({"shipment_number": p.number, "awb_number": p.awb}))
        .collect();
    (
        StatusCode::OK,
        Json(json!({"status_code": 200, "message": "success", "data": data, "pagination": {"has_more": false}})),
    )
}

fn authorized(fake: &FakeEasyParcel, headers: &HeaderMap) -> bool {
    let b = fake.books.lock().unwrap();
    headers.get(header::AUTHORIZATION).and_then(|h| h.to_str().ok()) == Some(format!("Bearer {}", b.access).as_str())
}

async fn quotations(
    State(fake): State<FakeEasyParcel>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if !authorized(&fake, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"status_code": 401, "message": "Invalid access token"})),
        );
    }
    let mode = {
        let mut b = fake.books.lock().unwrap();
        b.quote_requests.push(body.clone());
        b.quotes
    };
    match mode {
        Quotes::Recorded => (StatusCode::OK, Json(quoted(&body))),
        Quotes::Down => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"message": "oops"}))),
        Quotes::Slow => {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            (StatusCode::OK, Json(quoted(&body)))
        }
        Quotes::RefusedInside => (
            StatusCode::OK,
            Json(json!({"status_code": 400, "message": "Invalid postcode", "data": []})),
        ),
    }
}

/// The recorded answer for each parcel asked about, in order, RM 2 dearer
/// for every kilo it's charged over the first: by its weight or its
/// volumetric weight (cm³ ÷ 5000), whichever is more, as couriers do.
fn quoted(body: &Value) -> Value {
    let recorded: Value = serde_json::from_str(QUOTATIONS).unwrap();
    let data: Vec<Value> = body["shipment"]
        .as_array()
        .unwrap()
        .iter()
        .map(|parcel| {
            let side = |k: &str| parcel[k].as_f64().unwrap();
            let kg = parcel["weight"]
                .as_f64()
                .unwrap()
                .max(side("length") * side("width") * side("height") / 5000.0);
            let extra = (kg.ceil() - 1.0).max(0.0) * 2.0;
            let mut result = recorded["data"][0].clone();
            for q in result["quotations"].as_array_mut().unwrap() {
                for k in ["shipment_price", "total_amount"] {
                    let v = q["pricing"][k].as_f64().unwrap() + extra;
                    q["pricing"][k] = json!(format!("{v:.2}"));
                }
            }
            result
        })
        .collect();
    json!({"status_code": 200, "message": "ok", "data": data})
}

fn issue(b: &mut Books) -> Value {
    b.issued += 1;
    b.access = format!("access-{}", b.issued);
    b.refresh = format!("refresh-{}", b.issued);
    json!({"access_token": b.access, "refresh_token": b.refresh, "token_type": "Bearer",
           "expires_in": 3600, "refresh_token_expires_in": 31_557_600})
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
    let admin = send(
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
}

async fn futures_join<T: Send + 'static>(tasks: impl Iterator<Item = tokio::task::JoinHandle<T>>) -> Vec<T> {
    let mut out = Vec::new();
    for t in tasks.collect::<Vec<_>>() {
        out.push(t.await.unwrap());
    }
    out
}

// --- Live prices at checkout -------------------------------------------------

const KUCHING: &str = r#"{"name": "Flootshop", "phone": "+60 82-123 456", "address_1": "1 Jalan Padungan",
    "city": "Kuching", "postcode": "93000", "subdivision": "MY-13", "country": "MY"}"#;

struct Shop {
    app: Router,
    state: AppState,
    admin: String,
    sku: String,
    fake: FakeEasyParcel,
    log: gnerkulfloot::mail::Log,
}

/// A connected shop with EasyParcel and flat rates switched on, shipping from Kuching.
async fn shop(db: PgPool, timeout_secs: u64) -> Shop {
    let fake = FakeEasyParcel::start().await;
    let mut config = config(&fake);
    config.shipping.easyparcel.as_mut().unwrap().quote_timeout_secs = timeout_secs;
    let mut state = AppState::new(db.clone(), config).unwrap();
    let log = gnerkulfloot::mail::Log::new("shop@shop.test".into());
    state.mail = Arc::new(log.clone());
    let app = common::router_for(state.clone());
    let admin = admin_token(&app, &db).await;
    connect(&app, &admin, &fake).await;
    let sku = common::sellable_sku(&app, &admin).await; // also a flat "Pos Laju" RM 8 for Malaysia
    let s = Shop {
        app,
        state,
        admin,
        sku,
        fake,
        log,
    };
    set(&s, json!({})).await;
    s
}

/// Saves settings: flat rates and EasyParcel on, Kuching origin, drop-off, 3
/// options, no markup, then `changes`.
async fn set(s: &Shop, changes: Value) -> common::Res {
    let mut body = json!({
        "methods": ["flat_rate", "easyparcel"],
        "origin": serde_json::from_str::<Value>(KUCHING).unwrap(),
        "service_method": "dropoff", "max_options": 3, "couriers": [],
        "markup": {"percent_bp": 0, "fixed": {"amount": 0, "currency": "MYR"}, "round_up_to": {"amount": 0, "currency": "MYR"}},
    });
    for (k, v) in changes.as_object().unwrap() {
        body[k] = v.clone();
    }
    send(&s.app, "PUT", "/v1/admin/shipping/settings", Some(&s.admin), Some(body)).await
}

async fn options(s: &Shop, state: &str, postcode: &str) -> Vec<(String, i64)> {
    let res = send(
        &s.app,
        "POST",
        "/v1/checkout/quote",
        None,
        Some(json!({
            "currency": "MYR", "lines": [{"sku_id": s.sku, "quantity": 1}],
            "destination": {"country": "MY", "state": state, "postcode": postcode},
        })),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    res.json["shipping_options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| {
            (
                o["id"].as_str().unwrap().to_owned(),
                o["price"]["amount"].as_i64().unwrap(),
            )
        })
        .collect()
}

fn ids(options: &[(String, i64)]) -> Vec<&str> {
    options.iter().map(|(id, _)| id.as_str()).collect()
}

#[sqlx::test]
async fn checkout_offers_the_cheapest_couriers_next_to_flat_rates(db: PgPool) {
    let s = shop(db, 5).await;
    let got = options(&s, "Kuala Lumpur", "50450").await;
    // Cheapest first across adapters; drop-off services only, three of them.
    let flat = got.iter().find(|(id, _)| id.starts_with("flat_rate:")).unwrap().clone();
    assert_eq!(flat.1, 800);
    let ep: Vec<_> = got
        .iter()
        .filter(|(id, _)| id.starts_with("easyparcel:"))
        .cloned()
        .collect();
    assert_eq!(
        ep,
        vec![
            ("easyparcel:EP-CS05R".into(), 1675),
            ("easyparcel:EP-CS050".into(), 1738),
            ("easyparcel:EP-CS093".into(), 1982)
        ],
        "City-Link, J&T, DHLeC drop-off, at shipping + SST"
    );
    assert!(got.windows(2).all(|w| w[0].1 <= w[1].1), "cheapest first: {got:?}");

    let sent = s.fake.quote_requests();
    assert_eq!(sent.len(), 1);
    let shipment = &sent[0]["shipment"][0];
    assert_eq!(
        shipment["sender"],
        json!({"postcode": "93000", "subdivision_code": "MY-13", "country": "MY"})
    );
    assert_eq!(
        shipment["receiver"],
        json!({"postcode": "50450", "subdivision_code": "MY-14", "country": "MY"})
    );
    assert_eq!(
        (shipment["weight"].as_f64(), shipment["length"].as_i64()),
        (Some(0.1), Some(2)),
        "an unmeasured item that weighs nothing: 100 g, in a flyer hugging it"
    );

    // The same route again comes from the cache.
    options(&s, "Kuala Lumpur", "50450").await;
    assert_eq!(s.fake.quote_requests().len(), 1);
}

#[sqlx::test]
async fn settings_choose_services_couriers_and_markup(db: PgPool) {
    let s = shop(db, 5).await;
    let ep = |got: Vec<(String, i64)>| {
        got.into_iter()
            .filter(|(id, _)| id.starts_with("easyparcel:"))
            .collect::<Vec<_>>()
    };

    // Pickup: Best Express collects; services needing several parcels are left out.
    assert_eq!(
        set(&s, json!({"service_method": "pickup", "max_options": 20}))
            .await
            .status,
        StatusCode::OK
    );
    let pickup = ep(options(&s, "Kuala Lumpur", "50450").await);
    assert_eq!(pickup[0], ("easyparcel:EP-CS05M".into(), 1452));
    assert!(
        !ids(&pickup).contains(&"easyparcel:EP-CS09C"),
        "DHLeC pickup needs 3 parcels: {pickup:?}"
    );

    // Only J&T, +10% and RM 1, rounded up to the ringgit: 17.38 → 19.12 → 20.12 → 21.00.
    let courier_id = serde_json::from_str::<Value>(QUOTATIONS).unwrap()["data"][0]["quotations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["courier"]["service_id"] == "EP-CS050")
        .map(|q| q["courier"]["courier_id"].as_str().unwrap().to_owned())
        .unwrap();
    set(&s, json!({"couriers": [courier_id], "max_options": 1,
        "markup": {"percent_bp": 1000, "fixed": {"amount": 100, "currency": "MYR"}, "round_up_to": {"amount": 100, "currency": "MYR"}}})).await;
    assert_eq!(
        ep(options(&s, "Kuala Lumpur", "50450").await),
        vec![("easyparcel:EP-CS050".into(), 2100)]
    );
}

#[sqlx::test]
async fn placing_an_order_keeps_the_chosen_courier_and_price(db: PgPool) {
    let s = shop(db, 5).await;
    let res = send(&s.app, "POST", "/v1/orders", None, Some(json!({
        "email": "siti@example.com", "currency": "MYR", "lines": [{"sku_id": s.sku, "quantity": 1}],
        "shipping_option_id": "easyparcel:EP-CS050",
        "shipping_address": {"name": "Siti", "line1": "1 Jalan Ampang", "city": "Kuala Lumpur", "state": "Kuala Lumpur",
                             "postcode": "50450", "country": "MY", "phone": "+60 12-345 6789"},
    }))).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    assert_eq!(res.json["order"]["shipping"]["id"], "easyparcel:EP-CS050");
    assert_eq!(res.json["order"]["shipping"]["price"]["amount"], 1738);
    assert_eq!(res.json["order"]["shipping"]["name"], "J&T Express");
}

#[sqlx::test]
async fn no_easyparcel_options_when_it_cant_price(db: PgPool) {
    let s = shop(db.clone(), 5).await;
    let only_flat = |got: &[(String, i64)]| got.iter().all(|(id, _)| id.starts_with("flat_rate:")) && !got.is_empty();

    // A state EasyParcel has no code for never reaches it: checkout refuses it first.
    let unknown = send(
        &s.app,
        "POST",
        "/v1/checkout/quote",
        None,
        Some(json!({
            "currency": "MYR", "lines": [{"sku_id": s.sku, "quantity": 1}],
            "destination": {"country": "MY", "state": "Atlantis", "postcode": "50450"},
        })),
    )
    .await;
    assert_eq!(unknown.json["code"], "unknown_state", "{:?}", unknown.json);
    assert!(only_flat(&options(&s, "Kuala Lumpur", "5045").await), "bad postcode");

    sqlx::query!("UPDATE shipping_settings SET origin_postcode = ''")
        .execute(&db)
        .await
        .unwrap();
    assert!(
        only_flat(&options(&s, "Kuala Lumpur", "50450").await),
        "no ship-from address"
    );
    set(&s, json!({})).await;

    send(&s.app, "DELETE", "/v1/admin/shipping/easyparcel", Some(&s.admin), None).await;
    assert!(only_flat(&options(&s, "Selangor", "40000").await), "not connected");
    assert!(s.fake.quote_requests().is_empty());
}

#[sqlx::test]
async fn a_failing_or_slow_easyparcel_never_blocks_checkout(db: PgPool) {
    let s = shop(db, 1).await;
    for (mode, postcode) in [
        (Quotes::Down, "50450"),
        (Quotes::RefusedInside, "50460"),
        (Quotes::Slow, "50470"),
    ] {
        s.fake.set_quotes(mode);
        let started = std::time::Instant::now();
        let got = options(&s, "Kuala Lumpur", postcode).await;
        assert!(
            got.len() == 1 && got[0].0.starts_with("flat_rate:"),
            "{mode:?}: {got:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(2500),
            "{mode:?} waited too long"
        );
    }
}

#[sqlx::test]
async fn settings_are_checked_and_staff_only(db: PgPool) {
    let s = shop(db, 5).await;
    for (change, why) in [
        (
            json!({"origin": {"name": "x", "phone": "x", "address_1": "x", "city": "x", "postcode": "93000", "subdivision": "MY-99", "country": "MY"}}),
            "unknown state",
        ),
        (
            json!({"origin": {"name": "x", "phone": "x", "address_1": "x", "city": "x", "postcode": "9300", "subdivision": "MY-13", "country": "MY"}}),
            "short postcode",
        ),
        (json!({"max_options": 0}), "no options"),
        (
            json!({"markup": {"percent_bp": 0, "fixed": {"amount": 100, "currency": "SGD"}, "round_up_to": {"amount": 0, "currency": "MYR"}}}),
            "other currency",
        ),
    ] {
        assert_eq!(set(&s, change).await.status, StatusCode::BAD_REQUEST, "{why}");
    }
    let got = send(&s.app, "GET", "/v1/admin/shipping/settings", Some(&s.admin), None).await;
    assert_eq!(got.json["origin"]["postcode"], "93000");

    let customer = send(
        &s.app,
        "POST",
        "/v1/auth/register",
        None,
        Some(json!({"email": "c@shop.test", "password": "a long enough password"})),
    )
    .await;
    let customer = customer.json["token"].as_str().unwrap();
    assert_eq!(
        send(&s.app, "GET", "/v1/admin/shipping/settings", Some(customer), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
}

#[sqlx::test]
async fn compare_prints_flat_rates_against_couriers(db: PgPool) {
    let s = shop(db, 5).await;
    let places = vec![gnerkulfloot::shipping::compare::Place {
        label: "Kuala Lumpur".into(),
        postcode: "50450".into(),
        state: "Kuala Lumpur".into(),
    }];
    let rows = gnerkulfloot::shipping::compare::compare(
        &s.state.db,
        s.state.easyparcel.as_ref().unwrap(),
        &places,
        &[1000, 3000],
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].flat.as_ref().unwrap().1.amount, 800);
    // 1 kg and its flyer is charged as 2 kg: RM 2 more at the fake.
    assert_eq!(rows[0].courier.as_ref().unwrap().1.amount, 1875);
    let table = gnerkulfloot::shipping::compare::render(&rows);
    assert!(
        table.contains("Kuala Lumpur") && table.contains("18.75") && table.contains("-10.75"),
        "{table}"
    );
}

// --- Booking -----------------------------------------------------------------

struct Placed {
    id: String,
    /// The guest's order access token.
    token: String,
}

/// A paid order to Kuala Lumpur, shipped with `option` (an option id from checkout).
async fn paid_order(s: &Shop, option: &str) -> Placed {
    let res = send(&s.app, "POST", "/v1/orders", None, Some(json!({
        "email": "siti@example.com", "currency": "MYR", "lines": [{"sku_id": s.sku, "quantity": 2}],
        "shipping_option_id": option,
        "shipping_address": {"name": "Siti Aminah", "line1": "1 Jalan Ampang", "line2": "Unit 3", "city": "Kuala Lumpur",
                             "state": "Kuala Lumpur", "postcode": "50450", "country": "MY", "phone": "012-345 6789"},
    }))).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    let id = res.json["order"]["id"].as_str().unwrap().to_owned();
    let paid = send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/mark-paid"),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(paid.status, StatusCode::OK, "{:?}", paid.json);
    Placed {
        id,
        token: res.json["access_token"].as_str().unwrap().to_owned(),
    }
}

async fn book(s: &Shop, order: &str, body: Value) -> common::Res {
    send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{order}/shipment"),
        Some(&s.admin),
        Some(body),
    )
    .await
}

fn submits(s: &Shop) -> Vec<Value> {
    s.fake.books.lock().unwrap().submit_requests.clone()
}

#[sqlx::test]
async fn staff_book_the_shoppers_courier_and_get_the_label(db: PgPool) {
    let s = shop(db, 5).await;
    let order = paid_order(&s, "easyparcel:EP-CS050").await;

    let res = book(&s, &order.id, json!({"collection_date": "2099-01-02"})).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    assert_eq!(res.json["status"], "fulfilled", "booking marks the order sent");
    let shipment = &res.json["shipments"][0];
    assert_eq!(shipment["status"], "booked");
    assert_eq!(shipment["service_id"], "EP-CS050");
    assert_eq!(shipment["shipment_number"], "ES-TEST-1");
    assert_eq!(shipment["tracking_number"], "EPTEST1");
    assert!(shipment["label_url"].as_str().unwrap().contains("/label/"));
    assert_eq!(shipment["cost"], json!({"amount": 604, "currency": "MYR"}));
    assert_eq!(shipment["booked_by"], "admin@shop.test");

    // What EasyParcel was asked for.
    let sent = &submits(&s)[0]["shipment"][0];
    assert_eq!(sent["service_id"], "EP-CS050");
    assert_eq!(sent["collection_date"], "2099-01-02");
    assert_eq!(sent["reference"], shipment["id"], "our shipment's id, to find it again");
    assert_eq!(sent["feature"], json!({}), "no paid extras");
    assert_eq!(sent["sender"]["postcode"], "93000");
    assert_eq!(
        (
            sent["sender"]["phone_number_country_code"].as_str(),
            sent["sender"]["phone_number"].as_str()
        ),
        (Some("60"), Some("82123456"))
    );
    assert_eq!(
        (
            sent["receiver"]["phone_number"].as_str(),
            sent["receiver"]["address_2"].as_str()
        ),
        (Some("123456789"), Some("Unit 3"))
    );
    assert_eq!(sent["item"][0]["content"], "Kuih Lapis (Box of 10)");
    assert_eq!(sent["item"][0]["quantity"], 2);
    assert_eq!(sent["item"][0]["value"], 10.0);

    // The shopper sees the courier and tracking, not the label or the cost.
    let mine = send_with_headers(
        &s.app,
        "GET",
        &format!("/v1/orders/{}", order.id),
        &[("x-order-token", &order.token)],
        None,
    )
    .await;
    assert_eq!(mine.status, StatusCode::OK, "{:?}", mine.json);
    assert_eq!(mine.json["shipment"]["courier"], "J&T Express");
    assert_eq!(mine.json["shipment"]["tracking_number"], "EPTEST1");
    assert!(
        mine.json.get("shipments").is_none() && !mine.json.to_string().contains("label"),
        "{}",
        mine.json
    );

    // And gets an email with it.
    worker::run_jobs(&s.state).await;
    let shipped = s
        .log
        .outbox()
        .into_iter()
        .find(|e| e.subject.contains("is on its way"))
        .expect("a shipped email");
    assert!(
        shipped.text.contains("J&T Express") && shipped.text.contains("EPTEST1"),
        "{}",
        shipped.text
    );
}

#[sqlx::test]
async fn an_order_is_only_ever_booked_once(db: PgPool) {
    let s = shop(db, 5).await;
    let order = paid_order(&s, "easyparcel:EP-CS050").await;
    let attempts = (0..6).map(|_| {
        let (app, admin, id) = (s.app.clone(), s.admin.clone(), order.id.clone());
        tokio::spawn(async move {
            send(
                &app,
                "POST",
                &format!("/v1/admin/orders/{id}/shipment"),
                Some(&admin),
                Some(json!({})),
            )
            .await
        })
    });
    let mut created = 0;
    for res in futures_join(attempts).await {
        match res.status {
            StatusCode::CREATED => created += 1,
            StatusCode::CONFLICT => assert!(
                ["already_booked", "not_paid"].contains(&res.json["code"].as_str().unwrap()),
                "{:?}",
                res.json
            ),
            other => panic!("{other}: {:?}", res.json),
        }
    }
    assert_eq!(created, 1);
    assert_eq!(submits(&s).len(), 1, "EasyParcel charged once");

    // A retry with the same Idempotency-Key does nothing more.
    let other = paid_order(&s, "easyparcel:EP-CS050").await;
    for _ in 0..2 {
        let res = send_with_headers(
            &s.app,
            "POST",
            &format!("/v1/admin/orders/{}/shipment", other.id),
            &[
                ("authorization", &format!("Bearer {}", s.admin)),
                ("idempotency-key", "book-1"),
            ],
            Some(json!({})),
        )
        .await;
        assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    }
    assert_eq!(submits(&s).len(), 2);
}

#[sqlx::test]
async fn only_paid_orders_with_a_service_and_an_origin(db: PgPool) {
    let s = shop(db.clone(), 5).await;
    let unpaid = send(&s.app, "POST", "/v1/orders", None, Some(json!({
        "email": "siti@example.com", "currency": "MYR", "lines": [{"sku_id": s.sku, "quantity": 1}],
        "shipping_option_id": "easyparcel:EP-CS050",
        "shipping_address": {"name": "Siti", "line1": "1 Jalan Ampang", "city": "Kuala Lumpur", "state": "Kuala Lumpur",
                             "postcode": "50450", "country": "MY", "phone": "0123456789"},
    }))).await;
    let res = book(&s, unpaid.json["order"]["id"].as_str().unwrap(), json!({})).await;
    assert_eq!(res.json["code"], "not_paid");
    assert_eq!(
        res.json["detail"],
        "only paid orders can be shipped; this one is pending_payment"
    );

    // The shopper picked a flat rate: staff choose the courier.
    let flat_option = options(&s, "Kuala Lumpur", "50450")
        .await
        .into_iter()
        .find(|(id, _)| id.starts_with("flat_rate:"))
        .unwrap()
        .0;
    let flat = paid_order(&s, &flat_option).await;
    assert_eq!(book(&s, &flat.id, json!({})).await.json["code"], "service_required");
    let quotes = send(
        &s.app,
        "GET",
        &format!("/v1/admin/orders/{}/shipment/quotes", flat.id),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(quotes.json[0]["service_id"], "EP-CS05R", "{:?}", quotes.json);
    assert_eq!(quotes.json[0]["cost"]["amount"], 1675);
    assert!(
        quotes
            .json
            .as_array()
            .unwrap()
            .iter()
            .all(|q| q["chosen_at_checkout"] == false)
    );

    assert_eq!(
        book(
            &s,
            &flat.id,
            json!({"service_id": "EP-CS05R", "collection_date": "yesterday"})
        )
        .await
        .json["code"],
        "invalid_collection_date"
    );
    sqlx::query!("UPDATE shipping_settings SET origin_phone = ''")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        book(&s, &flat.id, json!({"service_id": "EP-CS05R"})).await.json["code"],
        "origin_incomplete"
    );
    set(&s, json!({})).await;
    assert_eq!(
        book(&s, &flat.id, json!({"service_id": "EP-CS05R"})).await.status,
        StatusCode::CREATED
    );
    assert!(submits(&s).len() == 1, "only the last one reached EasyParcel");
}

#[sqlx::test]
async fn refusals_can_be_retried_but_a_lost_answer_is_not_booked_again(db: PgPool) {
    let s = shop(db, 5).await;
    let order = paid_order(&s, "easyparcel:EP-CS050").await;

    s.fake.books.lock().unwrap().submits = Submits::Refused;
    let res = book(&s, &order.id, json!({})).await;
    assert_eq!(
        (res.status, res.json["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("easyparcel_rejected")),
        "{:?}",
        res.json
    );
    assert!(res.json["detail"].as_str().unwrap().contains("not serviceable"));

    s.fake.books.lock().unwrap().submits = Submits::NoCredit;
    assert_eq!(
        book(&s, &order.id, json!({})).await.json["code"],
        "insufficient_balance"
    );

    s.fake.books.lock().unwrap().submits = Submits::Booked;
    let res = book(&s, &order.id, json!({})).await;
    assert_eq!(res.status, StatusCode::CREATED);
    let statuses: Vec<_> = res.json["shipments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["status"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        statuses,
        ["booked", "failed", "failed"],
        "newest first, with the refusals kept"
    );

    // EasyParcel's answer is lost: it may have booked, so nobody books again.
    let lost = paid_order(&s, "easyparcel:EP-CS050").await;
    s.fake.books.lock().unwrap().submits = Submits::Down;
    assert_eq!(book(&s, &lost.id, json!({})).await.json["code"], "booking_unconfirmed");
    s.fake.books.lock().unwrap().submits = Submits::Booked;
    assert_eq!(book(&s, &lost.id, json!({})).await.json["code"], "already_booked");
}

#[sqlx::test]
async fn cancelling_refunds_and_reopens_the_order(db: PgPool) {
    let s = shop(db, 5).await;
    let order = paid_order(&s, "easyparcel:EP-CS050").await;
    assert_eq!(book(&s, &order.id, json!({})).await.status, StatusCode::CREATED);

    s.fake.books.lock().unwrap().cancel_refused = true;
    let res = send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{}/shipment/cancel", order.id),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(res.json["code"], "easyparcel_rejected");
    assert!(
        res.json["detail"].as_str().unwrap().contains("Already Delivered"),
        "{:?}",
        res.json
    );

    s.fake.books.lock().unwrap().cancel_refused = false;
    let res = send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{}/shipment/cancel", order.id),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    assert_eq!(res.json["status"], "paid");
    assert_eq!(res.json["shipments"][0]["status"], "cancelled");
    assert_eq!(res.json["shipment"], Value::Null);
    let asked = s.fake.books.lock().unwrap().cancel_requests.clone();
    assert_eq!(asked.last().unwrap()["cancel_list"][0]["shipment_number"], "ES-TEST-1");

    // Booked again, with a new shipment.
    assert_eq!(
        book(&s, &order.id, json!({})).await.json["shipments"][0]["shipment_number"],
        "ES-TEST-2"
    );
    let none = send(
        &s.app,
        "POST",
        &format!(
            "/v1/admin/orders/{}/shipment/cancel",
            paid_order(&s, "easyparcel:EP-CS050").await.id
        ),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(none.json["code"], "no_shipment");
}

// --- Tracking ----------------------------------------------------------------

/// Moves a booked parcel along at the fake EasyParcel.
fn progress(s: &Shop, number: &str, code: i32, at: &'static str) {
    let mut b = s.fake.books.lock().unwrap();
    b.parcels
        .iter_mut()
        .find(|p| p.number == number)
        .unwrap()
        .log
        .push((code, at));
}

async fn sweep(s: &Shop) -> usize {
    s.state.easyparcel.as_ref().unwrap().refresh_due().await.unwrap()
}

async fn webhook(s: &Shop, body: Value) {
    let res = send(&s.app, "POST", "/v1/shipping/easyparcel/webhook", None, Some(body)).await;
    assert_eq!(res.status, StatusCode::OK);
}

async fn shopper_view(s: &Shop, order: &Placed) -> Value {
    let res = send_with_headers(
        &s.app,
        "GET",
        &format!("/v1/orders/{}", order.id),
        &[("x-order-token", &order.token)],
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    res.json["shipment"].clone()
}

#[sqlx::test]
async fn shipments_are_tracked_until_delivered_and_webhooks_are_only_hints(db: PgPool) {
    let s = shop(db.clone(), 5).await;
    let order = paid_order(&s, "easyparcel:EP-CS050").await;
    book(&s, &order.id, json!({})).await;
    assert_eq!(sweep(&s).await, 0, "first check is half an hour after booking");

    // A webhook claims it's delivered. Unsigned, so it only makes us ask.
    progress(&s, "ES-TEST-1", 4, "2026-10-15T09:00:00Z");
    webhook(&s, json!({"topic": "shipment.status.update", "data": {"shipment_number": "ES-TEST-1", "shipment_status_code": 5, "shipment_status": "Delivered"}})).await;
    assert_eq!(sweep(&s).await, 1);
    let view = shopper_view(&s, &order).await;
    assert_eq!(
        view["status"], "Delivery In Transit",
        "what EasyParcel's API says, not the webhook: {view}"
    );
    assert_eq!(view["delivered_at"], Value::Null);
    assert_eq!(view["events"].as_array().unwrap().len(), 2);
    assert_eq!(view["events"][1]["location"], "Kuching hub");

    // Delivered: recorded, and never asked about again.
    progress(&s, "ES-TEST-1", 5, "2026-10-16T14:30:00Z");
    webhook(&s, json!({"awb_number": "EPTEST1"})).await;
    assert_eq!(sweep(&s).await, 1);
    let view = shopper_view(&s, &order).await;
    assert_eq!(view["status"], "Delivered");
    assert_eq!(view["delivered_at"], "2026-10-16T14:30:00Z");
    assert_eq!(
        view["events"].as_array().unwrap().len(),
        3,
        "events are kept once: {view}"
    );
    webhook(&s, json!({"shipment_number": "ES-TEST-1"})).await;
    sqlx::query!("UPDATE shipments SET next_check_at = now() WHERE next_check_at IS NOT NULL")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(sweep(&s).await, 0, "a delivered shipment can't change");

    // Webhooks about nothing we know are fine.
    webhook(&s, json!({"shipment_number": "ES-NOT-OURS"})).await;
    webhook(&s, json!({})).await;
}

#[sqlx::test]
async fn a_late_tracking_number_is_picked_up_and_emailed_once(db: PgPool) {
    let s = shop(db.clone(), 5).await;
    let order = paid_order(&s, "easyparcel:EP-CS050").await;
    s.fake.books.lock().unwrap().submits = Submits::NoAwbYet;
    let res = book(&s, &order.id, json!({})).await;
    assert_eq!(res.json["shipments"][0]["tracking_number"], Value::Null);
    worker::run_jobs(&s.state).await;
    let shipped = |s: &Shop| {
        s.log
            .outbox()
            .iter()
            .filter(|e| e.subject.contains("on its way"))
            .count()
    };
    assert_eq!(shipped(&s), 0, "nothing to track yet");

    s.fake.books.lock().unwrap().parcels[0].awb = Some("EPLATE1".into());
    for _ in 0..2 {
        sqlx::query!("UPDATE shipments SET next_check_at = now()")
            .execute(&db)
            .await
            .unwrap();
        sweep(&s).await;
        worker::run_jobs(&s.state).await;
    }
    assert_eq!(shopper_view(&s, &order).await["tracking_number"], "EPLATE1");
    assert_eq!(shipped(&s), 1);
}

#[sqlx::test]
async fn a_lost_booking_answer_is_found_or_given_up_on(db: PgPool) {
    let s = shop(db.clone(), 5).await;

    // It went through: found by our order id, and recorded as booked.
    let order = paid_order(&s, "easyparcel:EP-CS050").await;
    s.fake.books.lock().unwrap().submits = Submits::LostAnswer;
    assert_eq!(book(&s, &order.id, json!({})).await.json["code"], "booking_unconfirmed");
    sweep(&s).await;
    let status = |order: String| {
        let db = db.clone();
        async move {
            sqlx::query_scalar!(
                "SELECT status FROM shipments WHERE order_id = $1::TEXT::UUID ORDER BY created_at DESC LIMIT 1",
                order
            )
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    assert_eq!(status(order.id.clone()).await, "booking", "too soon to tell");
    sqlx::query!("UPDATE shipments SET updated_at = now() - interval '6 minutes'")
        .execute(&db)
        .await
        .unwrap();
    sweep(&s).await;
    assert_eq!(status(order.id.clone()).await, "booked");
    assert_eq!(shopper_view(&s, &order).await["tracking_number"], "EPTEST1");

    // It never arrived: given up on after half an hour, so it can be booked again.
    let other = paid_order(&s, "easyparcel:EP-CS050").await;
    s.fake.books.lock().unwrap().submits = Submits::Down;
    assert_eq!(book(&s, &other.id, json!({})).await.json["code"], "booking_unconfirmed");
    sqlx::query!("UPDATE shipments SET updated_at = now() - interval '6 minutes', created_at = now() - interval '31 minutes' WHERE status = 'booking'")
        .execute(&db)
        .await
        .unwrap();
    sweep(&s).await;
    assert_eq!(status(other.id.clone()).await, "failed");
    s.fake.books.lock().unwrap().submits = Submits::Booked;
    assert_eq!(book(&s, &other.id, json!({})).await.status, StatusCode::CREATED);
}

#[sqlx::test]
async fn a_lost_booking_isnt_given_up_on_while_easyparcel_cant_be_read(db: PgPool) {
    let s = shop(db.clone(), 5).await;
    let order = paid_order(&s, "easyparcel:EP-CS050").await;
    // EasyParcel booked it, and the answer was lost.
    s.fake.books.lock().unwrap().submits = Submits::LostAnswer;
    assert_eq!(book(&s, &order.id, json!({})).await.json["code"], "booking_unconfirmed");
    let age = || async {
        sqlx::query!("UPDATE shipments SET updated_at = now() - interval '6 minutes', created_at = now() - interval '31 minutes' WHERE status = 'booking'")
            .execute(&db)
            .await
            .unwrap();
    };
    let status = || async {
        sqlx::query_scalar!("SELECT status FROM shipments ORDER BY created_at DESC LIMIT 1")
            .fetch_one(&db)
            .await
            .unwrap()
    };

    // Half an hour on, the shipment that might be ours can't be read. Giving
    // up now would let staff book, and pay for, the parcel a second time.
    age().await;
    s.fake.books.lock().unwrap().details_down = true;
    sweep(&s).await;
    assert_eq!(status().await, "booking", "not proven missing");
    s.fake.books.lock().unwrap().submits = Submits::Booked;
    assert_eq!(book(&s, &order.id, json!({})).await.json["code"], "already_booked");

    age().await;
    s.fake.books.lock().unwrap().details_down = false;
    sweep(&s).await;
    assert_eq!(status().await, "booked");
    assert_eq!(submits(&s).len(), 1, "EasyParcel charged once");
}

#[sqlx::test]
async fn the_same_key_books_a_parcel_that_was_refused(db: PgPool) {
    let s = shop(db, 5).await;
    let order = paid_order(&s, "easyparcel:EP-CS050").await;
    let book_with_key = || async {
        send_with_headers(
            &s.app,
            "POST",
            &format!("/v1/admin/orders/{}/shipment", order.id),
            &[
                ("authorization", &format!("Bearer {}", s.admin)),
                ("idempotency-key", "one-form"),
            ],
            Some(json!({})),
        )
        .await
    };

    s.fake.books.lock().unwrap().submits = Submits::NoCredit;
    assert_eq!(book_with_key().await.json["code"], "insufficient_balance");

    // The wallet is topped up and staff press Book again on the same form.
    s.fake.books.lock().unwrap().submits = Submits::Booked;
    let res = book_with_key().await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    assert_eq!(res.json["shipments"][0]["status"], "booked", "{:?}", res.json);
    assert_eq!(submits(&s).len(), 2, "the second press reached EasyParcel");

    // And once booked, the key replays without booking again.
    assert_eq!(book_with_key().await.status, StatusCode::CREATED);
    assert_eq!(submits(&s).len(), 2);
}

#[sqlx::test]
async fn a_cancellation_whose_answer_was_lost_is_learned_from_tracking(db: PgPool) {
    let s = shop(db.clone(), 5).await;
    let order = paid_order(&s, "easyparcel:EP-CS050").await;
    assert_eq!(book(&s, &order.id, json!({})).await.status, StatusCode::CREATED);

    // EasyParcel cancelled and refunded it, but we never heard: still booked here.
    progress(&s, "ES-TEST-1", 0, "2026-10-15T09:00:00Z");
    sqlx::query!("UPDATE shipments SET next_check_at = now()")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(sweep(&s).await, 1);

    let (shipment, order_status) = sqlx::query!(
        "SELECT s.status AS shipment, o.status AS order_status FROM shipments s JOIN orders o ON o.id = s.order_id"
    )
    .fetch_one(&db)
    .await
    .map(|r| (r.shipment, r.order_status))
    .unwrap();
    assert_eq!((shipment.as_str(), order_status.as_str()), ("cancelled", "paid"));
    assert_eq!(
        book(&s, &order.id, json!({})).await.json["shipments"][0]["shipment_number"],
        "ES-TEST-2",
        "the parcel can be booked again"
    );
}

// --- Switching methods -------------------------------------------------------

#[sqlx::test]
async fn admins_switch_methods_and_off_means_never_asked(db: PgPool) {
    let s = shop(db, 5).await;
    let adapters = |got: &[(String, i64)]| {
        let mut a: Vec<String> = got
            .iter()
            .map(|(id, _)| id.split(':').next().unwrap().to_owned())
            .collect();
        a.dedup();
        a.sort();
        a
    };
    assert_eq!(
        adapters(&options(&s, "Kuala Lumpur", "50450").await),
        ["easyparcel", "flat_rate"]
    );

    assert_eq!(set(&s, json!({"methods": ["flat_rate"]})).await.status, StatusCode::OK);
    assert_eq!(adapters(&options(&s, "Selangor", "40000").await), ["flat_rate"]);
    assert_eq!(
        s.fake.quote_requests().len(),
        1,
        "EasyParcel isn't asked while it's off"
    );

    assert_eq!(set(&s, json!({"methods": ["easyparcel"]})).await.status, StatusCode::OK);
    assert_eq!(adapters(&options(&s, "Selangor", "40000").await), ["easyparcel"]);

    // Nothing on: no way to get the order, so no options.
    set(&s, json!({"methods": []})).await;
    assert!(options(&s, "Kuala Lumpur", "50450").await.is_empty());
    let saved = send(&s.app, "GET", "/v1/admin/shipping/settings", Some(&s.admin), None).await;
    assert_eq!(saved.json["methods"], json!([]));
}

#[sqlx::test]
async fn easyparcel_can_only_be_switched_on_where_it_is_set_up(db: PgPool) {
    let app = common::router(db.clone(), common::config());
    let admin = admin_token(&app, &db).await;
    let settings = send(&app, "GET", "/v1/admin/shipping/settings", Some(&admin), None)
        .await
        .json;
    assert_eq!(
        settings["methods"],
        json!(["flat_rate"]),
        "flat rates by default, as before"
    );
    let mut on = settings.clone();
    on["methods"] = json!(["flat_rate", "easyparcel"]);
    let res = send(&app, "PUT", "/v1/admin/shipping/settings", Some(&admin), Some(on)).await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    assert!(
        res.json["detail"].as_str().unwrap().contains("isn't set up"),
        "{:?}",
        res.json
    );
}

#[sqlx::test]
async fn admins_see_the_couriers_they_can_choose_from(db: PgPool) {
    let s = shop(db.clone(), 5).await;
    let res = send(
        &s.app,
        "GET",
        "/v1/admin/shipping/easyparcel/couriers",
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    let names: Vec<&str> = res
        .json
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    // The recorded answer prices both routes the same, so each courier once.
    assert_eq!(
        names,
        [
            "Best Express",
            "City-Link Express",
            "DHLeC",
            "J&T Express",
            "Pos MELPlus",
            "Poslaju",
            "Skynet"
        ]
    );
    let jnt = res
        .json
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "J&T Express")
        .unwrap();
    assert!(jnt["courier_id"].as_str().unwrap().starts_with("EP-CR"));

    // Ticking one limits checkout to it.
    set(&s, json!({"couriers": [jnt["courier_id"]]})).await;
    let ep: Vec<_> = options(&s, "Kuala Lumpur", "50450")
        .await
        .into_iter()
        .filter(|(id, _)| id.starts_with("easyparcel:"))
        .collect();
    assert_eq!(ep, vec![("easyparcel:EP-CS050".to_owned(), 1738)]);

    sqlx::query!("UPDATE shipping_settings SET origin_postcode = ''")
        .execute(&db)
        .await
        .unwrap();
    let res = send(
        &s.app,
        "GET",
        "/v1/admin/shipping/easyparcel/couriers",
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(res.json["code"], "origin_incomplete");
}

#[sqlx::test]
async fn pickup_orders_are_never_booked(db: PgPool) {
    let s = shop(db, 5).await;
    let point = json!({"name": "Shop", "address_1": "12 Jalan Padungan", "city": "Kuching", "state": "Sarawak",
                       "postcode": "93100", "country": "MY", "hours": ""});
    assert_eq!(
        set(&s, json!({"methods": ["easyparcel", "pickup"], "pickup": point}))
            .await
            .status,
        StatusCode::OK
    );
    let placed = send(
        &s.app,
        "POST",
        "/v1/orders",
        None,
        Some(json!({
            "email": "siti@example.com", "currency": "MYR", "lines": [{"sku_id": s.sku, "quantity": 1}],
            "shipping_option_id": "pickup:shop", "shipping_address": {"name": "Siti", "phone": "0123456789"},
        })),
    )
    .await;
    assert_eq!(placed.status, StatusCode::CREATED, "{:?}", placed.json);
    let id = placed.json["order"]["id"].as_str().unwrap();
    send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/mark-paid"),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(
        book(&s, id, json!({"service_id": "EP-CS050"})).await.json["code"],
        "not_shippable"
    );
    let quotes = send(
        &s.app,
        "GET",
        &format!("/v1/admin/orders/{id}/shipment/quotes"),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(quotes.json["code"], "not_shippable");
    assert!(submits(&s).is_empty());
}

// --- Several parcels ---------------------------------------------------------

/// An active product that ships as `packing`, with one variant of this size and weight.
async fn product(s: &Shop, name: &str, packing: &str, size: [i32; 3], weight_g: i32) -> String {
    let p = send(
        &s.app,
        "POST",
        "/v1/admin/products",
        Some(&s.admin),
        Some(json!({"name": name, "status": "active", "packing": packing})),
    )
    .await;
    assert_eq!(p.status, StatusCode::CREATED, "{:?}", p.json);
    let sku = send(
        &s.app,
        "POST",
        &format!("/v1/admin/products/{}/skus", p.json["id"].as_str().unwrap()),
        Some(&s.admin),
        Some(json!({
            "code": name.to_uppercase().replace(' ', "-"), "name": "", "stock_available": 50, "weight_g": weight_g,
            "size": {"length_mm": size[0], "width_mm": size[1], "height_mm": size[2]},
            "prices": [{"currency": "MYR", "amount": 5000}],
        })),
    )
    .await;
    assert_eq!(sku.status, StatusCode::CREATED, "{:?}", sku.json);
    sku.json["id"].as_str().unwrap().to_owned()
}

/// The quote for one wok and two mugs to Kuala Lumpur.
async fn wok_and_mugs(s: &Shop, wok: &str, mug: &str) -> Value {
    let res = send(
        &s.app,
        "POST",
        "/v1/checkout/quote",
        None,
        Some(json!({
            "currency": "MYR", "lines": [{"sku_id": wok, "quantity": 1}, {"sku_id": mug, "quantity": 2}],
            "destination": {"country": "MY", "state": "Kuala Lumpur", "postcode": "50450"},
        })),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    res.json
}

fn option<'a>(quote: &'a Value, id: &str) -> &'a Value {
    quote["shipping_options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == id)
        .unwrap_or_else(|| panic!("no {id} in {quote}"))
}

fn kinds(parcels: &Value) -> Vec<&str> {
    parcels
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["kind"].as_str().unwrap())
        .collect()
}

#[sqlx::test]
async fn baskets_are_priced_booked_and_cancelled_as_the_parcels_they_go_in(db: PgPool) {
    let s = shop(db, 5).await;
    // A boxed wok too big for any flyer, and enamel mugs that need a box.
    let wok = product(&s, "Wok", "pre_boxed", [400, 400, 140], 2000).await;
    let mug = product(&s, "Enamel mug", "requires_box", [110, 80, 80], 150).await;

    // No boxes yet: three parcels, each in its own box. J&T's RM 17.38 a
    // parcel, and RM 8 more for the wok, charged as 5 kg for its size. The
    // two mugs measure the same, so EasyParcel is asked about two parcels.
    let quote = wok_and_mugs(&s, &wok, &mug).await;
    let jt = option(&quote, "easyparcel:EP-CS050");
    assert_eq!(jt["price"]["amount"], 1738 * 3 + 800);
    assert_eq!(kinds(&jt["parcels"]), ["own_box", "own_box", "own_box"]);
    let asked = s.fake.quote_requests();
    assert_eq!(asked.len(), 1, "one request for every parcel");
    assert_eq!(asked[0]["shipment"].as_array().unwrap().len(), 2);
    let mut sizes: Vec<(i64, f64)> = asked[0]["shipment"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["length"].as_i64().unwrap(), p["weight"].as_f64().unwrap()))
        .collect();
    sizes.sort_by_key(|(l, _)| *l);
    // The mug with 1 cm of wrapping all round: 11 cm becomes 13.
    assert_eq!(sizes, [(13, 0.15), (40, 2.0)], "a mug, and the wok");

    // With a box, the mugs share it: charged as 4 kg (31 × 26 × 21 cm), RM 6 more.
    let made = send(
        &s.app,
        "POST",
        "/v1/admin/shipping/packagings",
        Some(&s.admin),
        Some(
            json!({"kind": "box", "name": "Box M", "size": {"length_mm": 300, "width_mm": 250, "height_mm": 200},
                    "max_weight_g": 10000, "weight_g": 200}),
        ),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json);
    let quote = wok_and_mugs(&s, &wok, &mug).await;
    let jt = option(&quote, "easyparcel:EP-CS050");
    assert_eq!(jt["price"]["amount"], (1738 + 800) + (1738 + 600));
    assert_eq!(kinds(&jt["parcels"]), ["box", "own_box"]);
    let mugs_box = &jt["parcels"][0];
    assert_eq!(
        (mugs_box["name"].as_str(), mugs_box["weight_g"].as_i64()),
        (Some("Box M"), Some(500))
    );
    assert_eq!(mugs_box["contents"], json!([{"sku_id": mug, "quantity": 2}]));
    // Flat rates don't price parcels, but still say what it'd be sent in.
    let flat = quote["shipping_options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["adapter"] == "flat_rate")
        .unwrap();
    assert_eq!(kinds(&flat["parcels"]), ["box", "own_box"]);

    // The order keeps those parcels.
    let placed = send(&s.app, "POST", "/v1/orders", None, Some(json!({
        "email": "siti@example.com", "currency": "MYR",
        "lines": [{"sku_id": wok, "quantity": 1}, {"sku_id": mug, "quantity": 2}],
        "shipping_option_id": "easyparcel:EP-CS050",
        "shipping_address": {"name": "Siti", "line1": "1 Jalan Ampang", "city": "Kuala Lumpur", "state": "Kuala Lumpur",
                             "postcode": "50450", "country": "MY", "phone": "012-345 6789"},
    }))).await;
    assert_eq!(placed.status, StatusCode::CREATED, "{:?}", placed.json);
    let order = &placed.json["order"];
    assert_eq!(order["shipping"]["price"]["amount"], 4876);
    assert!(order["shipping"].get("parcels").is_none(), "kept as the order's own");
    assert_eq!(kinds(&order["parcels"]), ["box", "own_box"]);
    assert_eq!(order["parcels"][1]["name"], "Wok");
    let id = order["id"].as_str().unwrap().to_owned();
    let order = Placed {
        id: id.clone(),
        token: placed.json["access_token"].as_str().unwrap().to_owned(),
    };
    send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/mark-paid"),
        Some(&s.admin),
        None,
    )
    .await;

    // Staff are quoted for both parcels, at cost.
    let quotes = send(
        &s.app,
        "GET",
        &format!("/v1/admin/orders/{id}/shipment/quotes"),
        Some(&s.admin),
        None,
    )
    .await;
    let jt = quotes
        .json
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["service_id"] == "EP-CS050")
        .unwrap();
    assert_eq!(jt["cost"]["amount"], 4876);

    // EasyParcel takes the mugs' box and refuses the wok: the order isn't sent yet.
    s.fake.books.lock().unwrap().submits = Submits::RefuseAfterFirst;
    let res = book(&s, &id, json!({})).await;
    assert_eq!(res.json["code"], "easyparcel_rejected", "{:?}", res.json);
    let sent = &submits(&s)[0]["shipment"];
    assert_eq!(sent.as_array().unwrap().len(), 2, "both parcels in one request");
    assert_eq!(
        (sent[0]["length"].as_i64(), sent[0]["item"][0]["quantity"].as_i64()),
        (Some(31), Some(2))
    );
    assert_eq!(sent[1]["item"][0]["content"], "Wok");
    assert_ne!(sent[0]["reference"], sent[1]["reference"]);
    let admin = send(&s.app, "GET", &format!("/v1/admin/orders/{id}"), Some(&s.admin), None).await;
    assert_eq!(admin.json["status"], "paid");
    let mut statuses: Vec<&str> = admin.json["shipments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["status"].as_str().unwrap())
        .collect();
    statuses.sort_unstable();
    assert_eq!(statuses, ["booked", "failed"]);

    // Booking again books only the wok, and then the order is sent.
    s.fake.books.lock().unwrap().submits = Submits::Booked;
    let res = book(&s, &id, json!({})).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    assert_eq!(res.json["status"], "fulfilled");
    let again = &submits(&s)[1]["shipment"];
    assert_eq!(again.as_array().unwrap().len(), 1);
    assert_eq!(again[0]["item"][0]["content"], "Wok");
    assert_eq!(
        book(&s, &id, json!({})).await.json["code"],
        "not_paid",
        "sent, so nothing to book"
    );

    // The shopper sees each parcel's tracking.
    let mine = send_with_headers(
        &s.app,
        "GET",
        &format!("/v1/orders/{}", order.id),
        &[("x-order-token", &order.token)],
        None,
    )
    .await;
    let tracking: Vec<&str> = mine.json["parcels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["shipment"]["tracking_number"].as_str().unwrap())
        .collect();
    assert_eq!(tracking, ["EPTEST1", "EPTEST2"]);
    assert_eq!(mine.json["shipment"]["tracking_number"], "EPTEST1");
    worker::run_jobs(&s.state).await;
    let shipped = s
        .log
        .outbox()
        .into_iter()
        .find(|e| e.subject.contains("is on its way"))
        .expect("a shipped email");
    assert!(
        shipped.text.contains("in 2 parcels") && shipped.text.contains("EPTEST1") && shipped.text.contains("EPTEST2"),
        "{}",
        shipped.text
    );

    // Cancelling cancels both.
    let res = send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/shipment/cancel"),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    assert_eq!(res.json["status"], "paid");
    let asked = s.fake.books.lock().unwrap().cancel_requests.clone();
    assert_eq!(asked[0]["cancel_list"].as_array().unwrap().len(), 2);
}

#[sqlx::test]
async fn big_baskets_are_priced_as_full_boxes(db: PgPool) {
    let s = shop(db, 5).await;
    let mug = product(&s, "Enamel mug", "requires_box", [110, 80, 80], 150).await;
    let res = send(
        &s.app,
        "POST",
        "/v1/admin/shipping/packagings",
        Some(&s.admin),
        Some(
            json!({"kind": "box", "name": "Box M", "size": {"length_mm": 300, "width_mm": 250, "height_mm": 200},
                    "max_weight_g": 10000, "weight_g": 200, "active": true}),
        ),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    let quote = |quantity: i32| {
        let (app, mug) = (s.app.clone(), mug.clone());
        async move {
            let res = send(
                &app,
                "POST",
                "/v1/checkout/quote",
                None,
                Some(json!({
                    "currency": "MYR", "lines": [{"sku_id": mug, "quantity": quantity}],
                    "destination": {"country": "MY", "state": "Kuala Lumpur", "postcode": "50450"},
                })),
            )
            .await;
            assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
            option(&res.json, "easyparcel:EP-CS050").clone()
        }
    };

    // 30 mugs, wrapped (13 × 10 × 10 cm): three full boxes of 8 stacked mugs,
    // and the last 6 in a fourth.
    let o = quote(30).await;
    let parcels = o["parcels"].as_array().unwrap();
    let mut counts: Vec<i64> = parcels
        .iter()
        .map(|p| {
            assert_eq!(p["name"], "Box M", "{p}");
            p["contents"][0]["quantity"].as_i64().unwrap()
        })
        .collect();
    counts.sort_unstable();
    assert_eq!(counts, [6, 8, 8, 8]);
    assert_eq!(o["check_parcels"], true, "a big order is checked before booking");

    // Without wrapping, 12 bare mugs fit a box.
    let res = set(&s, json!({"wrap_allowance_mm": 0})).await;
    assert_eq!(res.json["wrap_allowance_mm"], 0, "{:?}", res.json);
    let o = quote(30).await;
    let mut counts: Vec<i64> = o["parcels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["contents"][0]["quantity"].as_i64().unwrap())
        .collect();
    counts.sort_unstable();
    assert_eq!(counts, [6, 12, 12]);
    assert_eq!(
        set(&s, json!({"wrap_allowance_mm": 101})).await.status,
        StatusCode::BAD_REQUEST
    );

    // A few mugs aren't flagged.
    assert_eq!(quote(3).await["check_parcels"], false);

    // The shop's heaviest parcel splits them further, and many parcels are flagged.
    let res = set(&s, json!({"max_parcel_weight_g": 1000, "check_parcels_over": 3})).await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    assert_eq!(res.json["max_parcel_weight_g"], 1000);
    let o = quote(10).await;
    let parcels = o["parcels"].as_array().unwrap();
    assert!(parcels.len() >= 2, "{parcels:?}");
    assert!(
        parcels.iter().all(|p| p["weight_g"].as_i64().unwrap() <= 1000),
        "{parcels:?}"
    );
    assert_eq!(o["check_parcels"], parcels.len() > 3);

    for (bad, why) in [
        (json!({"max_parcel_weight_g": 500}), "too light"),
        (json!({"check_parcels_over": 0}), "never"),
    ] {
        assert_eq!(set(&s, bad).await.status, StatusCode::BAD_REQUEST, "{why}");
    }
}

#[sqlx::test]
async fn staff_change_parcels_until_they_are_booked(db: PgPool) {
    let s = shop(db, 5).await;
    let wok = product(&s, "Wok", "pre_boxed", [400, 400, 140], 2000).await;
    let mug = product(&s, "Enamel mug", "requires_box", [110, 80, 80], 150).await;
    send(
        &s.app,
        "POST",
        "/v1/admin/shipping/packagings",
        Some(&s.admin),
        Some(
            json!({"kind": "box", "name": "Box M", "size": {"length_mm": 300, "width_mm": 250, "height_mm": 200},
                    "max_weight_g": 10000, "weight_g": 200}),
        ),
    )
    .await;
    let placed = send(&s.app, "POST", "/v1/orders", None, Some(json!({
        "email": "siti@example.com", "currency": "MYR",
        "lines": [{"sku_id": wok, "quantity": 1}, {"sku_id": mug, "quantity": 2}],
        "shipping_option_id": "easyparcel:EP-CS050",
        "shipping_address": {"name": "Siti", "line1": "1 Jalan Ampang", "city": "Kuala Lumpur", "state": "Kuala Lumpur",
                             "postcode": "50450", "country": "MY", "phone": "012-345 6789"},
    }))).await;
    let id = placed.json["order"]["id"].as_str().unwrap().to_owned();
    send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/mark-paid"),
        Some(&s.admin),
        None,
    )
    .await;
    let box_id = placed.json["order"]["parcels"][0]["id"].as_str().unwrap().to_owned();
    let parcel = |p: &str| format!("/v1/admin/orders/{id}/parcels/{p}");

    // Packed in a smaller box on the day: sides in any order, kept longest first.
    let res = send(
        &s.app,
        "PATCH",
        &parcel(&box_id),
        Some(&s.admin),
        Some(
            json!({"size": {"length_mm": 200, "width_mm": 300, "height_mm": 250}, "weight_g": 650,
                    "packaging_id": null, "name": "Shoebox"}),
        ),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    let changed = &res.json["parcels"][0];
    assert_eq!(
        changed["size"],
        json!({"length_mm": 300, "width_mm": 250, "height_mm": 200})
    );
    assert_eq!(
        (changed["name"].as_str(), changed["packaging_id"].as_str()),
        (Some("Shoebox"), None)
    );
    // Staff are quoted for it as it is now: 3 kg by size, RM 4 more.
    let quotes = send(
        &s.app,
        "GET",
        &format!("/v1/admin/orders/{id}/shipment/quotes"),
        Some(&s.admin),
        None,
    )
    .await;
    let jt = quotes
        .json
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["service_id"] == "EP-CS050")
        .unwrap();
    assert_eq!(jt["cost"]["amount"], (1738 + 400) + (1738 + 800));

    for (bad, why) in [
        (
            json!({"contents": [{"sku_id": s.sku, "quantity": 1}]}),
            "not on the order",
        ),
        (json!({"contents": [{"sku_id": mug, "quantity": 0}]}), "no mugs"),
        (json!({"size": {"length_mm": 0, "width_mm": 1, "height_mm": 1}}), "flat"),
        (json!({"weight_g": -1}), "negative"),
        (json!({"name": " "}), "no name"),
        (json!({"packaging_id": uuid::Uuid::new_v4()}), "not the shop's"),
    ] {
        let res = send(&s.app, "PATCH", &parcel(&box_id), Some(&s.admin), Some(bad)).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{why}: {:?}", res.json);
    }

    // A third parcel, then not after all.
    let res = send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/parcels"),
        Some(&s.admin),
        Some(
            json!({"kind": "satchel", "name": "Lid", "size": {"length_mm": 300, "width_mm": 300, "height_mm": 20},
                    "weight_g": 100, "contents": [{"sku_id": wok, "quantity": 1}]}),
        ),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    assert_eq!(kinds(&res.json["parcels"]), ["box", "own_box", "satchel"]);
    let lid = res.json["parcels"][2]["id"].as_str().unwrap().to_owned();
    let res = send(&s.app, "DELETE", &parcel(&lid), Some(&s.admin), None).await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    assert_eq!(res.json["parcels"].as_array().unwrap().len(), 2);

    // Booked: no more changes.
    assert_eq!(book(&s, &id, json!({})).await.status, StatusCode::CREATED);
    assert_eq!(submits(&s)[0]["shipment"][0]["length"], 30, "booked as changed");
    for (method, body) in [("PATCH", Some(json!({"weight_g": 700}))), ("DELETE", None)] {
        let res = send(&s.app, method, &parcel(&box_id), Some(&s.admin), body).await;
        assert_eq!(res.status, StatusCode::CONFLICT, "{method}: {:?}", res.json);
    }

    // Cancelled: it can change again, but its bookings are kept, so it stays.
    send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/shipment/cancel"),
        Some(&s.admin),
        None,
    )
    .await;
    let res = send(
        &s.app,
        "PATCH",
        &parcel(&box_id),
        Some(&s.admin),
        Some(json!({"weight_g": 700})),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    let res = send(&s.app, "DELETE", &parcel(&box_id), Some(&s.admin), None).await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{:?}", res.json);
    assert_eq!(
        send(
            &s.app,
            "DELETE",
            &parcel(&uuid::Uuid::new_v4().to_string()),
            Some(&s.admin),
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
}

#[sqlx::test]
async fn adding_a_parcel_again_with_the_same_key_adds_it_once(db: PgPool) {
    let s = shop(db, 5).await;
    let wok = product(&s, "Wok", "pre_boxed", [400, 400, 140], 2000).await;
    let order = |email: &'static str| {
        send(
            &s.app,
            "POST",
            "/v1/orders",
            None,
            Some(json!({
                "email": email, "currency": "MYR", "lines": [{"sku_id": wok, "quantity": 1}],
                "shipping_option_id": "easyparcel:EP-CS050",
                "shipping_address": {"name": "Siti", "line1": "1 Jalan Ampang", "city": "Kuala Lumpur", "state": "Kuala Lumpur",
                                     "postcode": "50450", "country": "MY", "phone": "012-345 6789"},
            })),
        )
    };
    let placed = order("siti@example.com").await;
    assert_eq!(placed.status, StatusCode::CREATED, "{:?}", placed.json);
    let id = placed.json["order"]["id"].as_str().unwrap().to_owned();
    assert_eq!(placed.json["order"]["parcels"].as_array().unwrap().len(), 1);
    let lid = json!({"kind": "satchel", "name": "Lid", "size": {"length_mm": 300, "width_mm": 300, "height_mm": 20},
                     "weight_g": 100, "contents": [{"sku_id": wok, "quantity": 1}]});
    let add = |order: String, key: Option<&'static str>, body: Value| {
        let app = s.app.clone();
        let auth = format!("Bearer {}", s.admin);
        async move {
            let mut headers = vec![("authorization", auth.as_str())];
            if let Some(k) = key {
                headers.push(("idempotency-key", k));
            }
            send_with_headers(
                &app,
                "POST",
                &format!("/v1/admin/orders/{order}/parcels"),
                &headers,
                Some(body),
            )
            .await
        }
    };

    // The answer to the first try is lost, so the admin app sends it again.
    let first = add(id.clone(), Some("add-lid"), lid.clone()).await;
    assert_eq!(first.status, StatusCode::CREATED, "{:?}", first.json);
    assert!(!first.headers.contains_key("idempotent-replayed"));
    assert_eq!(kinds(&first.json["parcels"]), ["own_box", "satchel"]);
    let retry = add(id.clone(), Some("add-lid"), lid.clone()).await;
    assert_eq!(retry.status, StatusCode::CREATED, "{:?}", retry.json);
    assert_eq!(retry.json["parcels"], first.json["parcels"], "a retry adds nothing");
    assert_eq!(retry.headers["idempotent-replayed"], "true");

    // The key belongs to that parcel on that order.
    let mut heavier = lid.clone();
    heavier["weight_g"] = json!(200);
    let other = order("aminah@example.com").await.json["order"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for (order, body) in [(id.clone(), heavier), (other, lid.clone())] {
        let reused = add(order, Some("add-lid"), body).await;
        assert_eq!(reused.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", reused.json);
        assert_eq!(reused.json["code"], "idempotency_key_reused");
    }
    assert_eq!(
        add(id.clone(), Some(""), lid.clone()).await.status,
        StatusCode::BAD_REQUEST
    );

    // Two at once (a double click): one parcel.
    let both = futures_join((0..2).map(|_| tokio::spawn(add(id.clone(), Some("double-click"), lid.clone())))).await;
    assert!(both.iter().all(|r| r.status == StatusCode::CREATED));
    assert_eq!(
        both.iter()
            .filter(|r| r.headers.contains_key("idempotent-replayed"))
            .count(),
        1
    );

    // Without a key, each request is a parcel, as before.
    let res = add(id.clone(), None, lid.clone()).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    assert_eq!(
        kinds(&res.json["parcels"]),
        ["own_box", "satchel", "satchel", "satchel"]
    );

    // A retry still gets its answer once the order has been sent; a new parcel doesn't.
    for path in ["mark-paid", "shipment"] {
        let res = send(
            &s.app,
            "POST",
            &format!("/v1/admin/orders/{id}/{path}"),
            Some(&s.admin),
            (path == "shipment").then(|| json!({})),
        )
        .await;
        assert!(res.status.is_success(), "{path}: {:?}", res.json);
    }
    let late = add(id.clone(), Some("add-lid"), lid.clone()).await;
    assert_eq!(late.status, StatusCode::CREATED, "{:?}", late.json);
    assert_eq!(late.json["parcels"].as_array().unwrap().len(), 4);
    assert_eq!(
        add(id.clone(), Some("too-late"), lid).await.status,
        StatusCode::CONFLICT
    );
}
