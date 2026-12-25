//! Online payments end to end against a fake HitPay, plus staff mark-paid.

mod common;

use std::{
    collections::HashMap,
    fmt::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Form, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use common::{admin_token, send, send_with_headers};
use gnerkulfloot::config::{Config, HitpayConfig, PaymentsConfig};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;
use tower::ServiceExt;

const SALT: &str = "webhook-salt";

/// A stand-in for HitPay's payment-request API.
#[derive(Clone, Default)]
struct FakeHitpay {
    requests: Arc<Mutex<Vec<HashMap<String, String>>>>,
    /// id → (status, amount as HitPay would send it)
    state: Arc<Mutex<HashMap<String, (String, Value)>>>,
    /// How many times we asked HitPay for a payment's status.
    lookups: Arc<AtomicUsize>,
}

impl FakeHitpay {
    async fn start() -> (Self, String) {
        let fake = FakeHitpay::default();
        let app = Router::new()
            .route("/v1/payment-requests", post(create))
            .route("/v1/payment-requests/{id}", get(status))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (fake, format!("http://{addr}"))
    }

    fn set(&self, id: &str, status: &str, amount: Value) {
        self.state.lock().unwrap().insert(id.into(), (status.into(), amount));
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn lookup_count(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }
}

async fn create(
    State(fake): State<FakeHitpay>,
    headers: HeaderMap,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Json<Value>, StatusCode> {
    if headers.get("x-business-api-key").and_then(|v| v.to_str().ok()) != Some("test-key") {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let form: HashMap<String, String> = form.into_iter().collect();
    let id = format!("pr_{}", fake.request_count() + 1);
    // HitPay echoes amounts as strings and currencies in lowercase.
    fake.set(&id, "pending", Value::from(form["amount"].clone()));
    fake.requests.lock().unwrap().push(form);
    Ok(Json(
        json!({"id": id, "url": format!("https://checkout.test/{id}"), "status": "pending"}),
    ))
}

async fn status(State(fake): State<FakeHitpay>, Path(id): Path<String>) -> Result<Json<Value>, StatusCode> {
    fake.lookups.fetch_add(1, Ordering::SeqCst);
    let state = fake.state.lock().unwrap();
    let (status, amount) = state.get(&id).ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(
        json!({"id": id, "status": status, "amount": amount, "currency": "myr"}),
    ))
}

fn sign(body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(SALT.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    mac.finalize().into_bytes().iter().fold(String::new(), |mut hex, b| {
        write!(hex, "{b:02x}").unwrap();
        hex
    })
}

struct Shop {
    app: Router,
    db: PgPool,
    admin: String,
    sku: String,
    fake: FakeHitpay,
    config: Config,
}

async fn shop(db: PgPool, stock: i32) -> Shop {
    let (fake, base) = FakeHitpay::start().await;
    shop_with(db, hitpay_config(base), stock, fake).await
}

fn hitpay_config(base: String) -> Config {
    let mut config = common::config();
    config.payments = PaymentsConfig::Hitpay(HitpayConfig {
        api_key: "test-key".into(),
        webhook_salt: SALT.into(),
        sandbox: true,
        payment_methods: vec!["duitnow".into(), "touch_n_go".into()],
        return_url: Some("https://shop.test/orders/{order_id}".into()),
        api_base: Some(base),
    });
    config
}

async fn shop_with(db: PgPool, config: Config, stock: i32, fake: FakeHitpay) -> Shop {
    let app = common::router(db.clone(), config.clone());
    let admin = admin_token(&app, &db).await;
    let a = Some(admin.as_str());
    let p = send(
        &app,
        "POST",
        "/v1/admin/products",
        a,
        Some(json!({"name": "Kuih Lapis", "status": "active"})),
    )
    .await;
    let pid = p.json["id"].as_str().unwrap();
    let sku = send(
        &app,
        "POST",
        &format!("/v1/admin/products/{pid}/skus"),
        a,
        Some(json!({
            "code": "KL-1", "stock_available": stock, "prices": [{"currency": "MYR", "amount": 1000}]
        })),
    )
    .await;
    let zone = send(
        &app,
        "POST",
        "/v1/admin/shipping/zones",
        a,
        Some(json!({"name": "MY", "regions": [{"country": "MY"}]})),
    )
    .await;
    let zone = zone.json["id"].as_str().unwrap();
    send(
        &app,
        "POST",
        &format!("/v1/admin/shipping/zones/{zone}/rates"),
        a,
        Some(json!({"name": "Std", "currency": "MYR", "amount": 800})),
    )
    .await;
    Shop {
        sku: sku.json["id"].as_str().unwrap().to_owned(),
        app,
        db,
        admin,
        fake,
        config,
    }
}

/// Places an order for `qty` and returns (order id, access token).
async fn order(s: &Shop, qty: i32) -> (String, String) {
    let res = send(&s.app, "POST", "/v1/orders", None, Some(json!({
        "email": "siti@example.com", "currency": "MYR", "lines": [{"sku_id": s.sku, "quantity": qty}],
        "shipping_address": {"name": "Siti", "line1": "1 Jalan Ampang", "city": "KL", "postcode": "50450", "country": "MY"}
    }))).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    (
        res.json["order"]["id"].as_str().unwrap().into(),
        res.json["access_token"].as_str().unwrap().into(),
    )
}

async fn pay(s: &Shop, id: &str, token: &str) -> common::Res {
    send_with_headers(
        &s.app,
        "POST",
        &format!("/v1/orders/{id}/payment"),
        &[("x-order-token", token)],
        None,
    )
    .await
}

async fn webhook(s: &Shop, body: &str, signature: &str) -> StatusCode {
    let req = axum::http::Request::post("/v1/payments/hitpay/webhook")
        .header("content-type", "application/json")
        .header("hitpay-signature", signature)
        .header("hitpay-event-object", "payment_request")
        .body(axum::body::Body::from(body.to_owned()))
        .unwrap();
    s.app.clone().oneshot(req).await.unwrap().status()
}

async fn order_status(s: &Shop, id: &str) -> (String, Option<String>, Option<String>) {
    sqlx::query_as("SELECT status, paid_via, review_reason FROM orders WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(&s.db)
        .await
        .unwrap()
}

async fn stock(db: &PgPool) -> i32 {
    sqlx::query_scalar("SELECT stock_available FROM skus")
        .fetch_one(db)
        .await
        .unwrap()
}

#[sqlx::test]
async fn hitpay_payment_marks_the_order_paid_via_signed_webhook(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, token) = order(&s, 2).await;

    let p = pay(&s, &id, &token).await;
    assert_eq!(p.status, StatusCode::CREATED, "{:?}", p.json);
    assert_eq!(p.json["checkout_url"], "https://checkout.test/pr_1");
    assert_eq!(p.json["amount"], json!({"amount": 2800, "currency": "MYR"}));
    {
        let reqs = s.fake.requests.lock().unwrap();
        let r = &reqs[0];
        assert_eq!(r["amount"], "28.00");
        assert_eq!(r["currency"], "MYR");
        assert_eq!(r["reference_number"], id);
        assert_eq!(r["redirect_url"], format!("https://shop.test/orders/{id}"));
        assert!(r["expires_after"].ends_with(" mins"));
    }

    // Pressing "Pay" again reuses the open checkout.
    let again = pay(&s, &id, &token).await;
    assert_eq!(again.json["id"], p.json["id"]);
    assert_eq!(s.fake.request_count(), 1);

    // A forged webhook is refused and changes nothing.
    let body = r#"{"id":"pr_1","status":"completed"}"#;
    assert_eq!(webhook(&s, body, "deadbeef").await, StatusCode::UNAUTHORIZED);
    assert_eq!(order_status(&s, &id).await.0, "pending_payment");

    s.fake.set("pr_1", "completed", json!(28)); // numeric amount this time
    assert_eq!(webhook(&s, body, &sign(body)).await, StatusCode::OK);
    assert_eq!(
        order_status(&s, &id).await,
        ("paid".into(), Some("hitpay".into()), None)
    );
    assert_eq!(stock(&s.db).await, 3, "paid orders keep their stock");

    // Providers retry webhooks; a repeat changes nothing.
    assert_eq!(webhook(&s, body, &sign(body)).await, StatusCode::OK);
    assert_eq!(order_status(&s, &id).await.0, "paid");
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM payment_events")
        .fetch_one(&s.db)
        .await
        .unwrap();
    assert_eq!(events, 2);

    // Paid orders can't be paid again.
    assert_eq!(pay(&s, &id, &token).await.json["code"], "order_not_payable");

    let admin_view = send(&s.app, "GET", &format!("/v1/admin/orders/{id}"), Some(&s.admin), None).await;
    assert_eq!(admin_view.json["payments"][0]["status"], "succeeded");
    assert_eq!(admin_view.json["paid_via"], "hitpay");
}

#[sqlx::test]
async fn a_genuine_webhook_body_is_not_trusted_over_the_api(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, token) = order(&s, 1).await;
    pay(&s, &id, &token).await;
    // Correctly signed and *claims* completed, but HitPay's API still says pending.
    let body = r#"{"id":"pr_1","status":"completed","amount":"18.00"}"#;
    assert_eq!(webhook(&s, body, &sign(body)).await, StatusCode::OK);
    assert_eq!(order_status(&s, &id).await.0, "pending_payment");
}

#[sqlx::test]
async fn lost_webhooks_are_caught_by_reconciliation(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, token) = order(&s, 1).await;
    pay(&s, &id, &token).await;
    s.fake.set("pr_1", "completed", json!("18.00"));
    sqlx::query("UPDATE payments SET created_at = now() - interval '5 minutes'")
        .execute(&s.db)
        .await
        .unwrap();

    sweep(&s).await;
    assert_eq!(order_status(&s, &id).await.0, "paid");
}

/// The order page's "has my payment gone through?" call.
async fn check(s: &Shop, id: &str, token: &str) -> common::Res {
    send_with_headers(
        &s.app,
        "POST",
        &format!("/v1/orders/{id}/payment/check"),
        &[("x-order-token", token)],
        None,
    )
    .await
}

/// Ages the payments past the on-demand check's throttle (they were just created).
async fn age_payments(s: &Shop) {
    sqlx::query("UPDATE payments SET updated_at = now() - interval '10 seconds'")
        .execute(&s.db)
        .await
        .unwrap();
}

#[sqlx::test]
async fn a_shopper_back_from_paying_sees_it_confirmed_at_once(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, token) = order(&s, 1).await;
    pay(&s, &id, &token).await;
    age_payments(&s).await;

    // Not paid yet: the check returns the order, still waiting.
    let waiting = check(&s, &id, &token).await;
    assert_eq!(waiting.status, StatusCode::OK, "{:?}", waiting.json);
    assert_eq!(waiting.json["status"], "pending_payment");

    // Paid on HitPay, no webhook, well inside reconciliation's two minutes.
    s.fake.set("pr_1", "completed", json!("18.00"));
    age_payments(&s).await;
    let paid = check(&s, &id, &token).await;
    assert_eq!(paid.json["status"], "paid");
    assert_eq!(paid.json["paid_via"], "hitpay");
}

#[sqlx::test]
async fn checks_ask_the_provider_at_most_once_every_few_seconds(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, token) = order(&s, 1).await;
    pay(&s, &id, &token).await;
    age_payments(&s).await;

    for _ in 0..3 {
        assert_eq!(check(&s, &id, &token).await.status, StatusCode::OK);
    }
    assert_eq!(s.fake.lookup_count(), 1, "a polling page mustn't flood HitPay");
}

#[sqlx::test]
async fn only_someone_who_can_see_the_order_can_trigger_a_check(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, token) = order(&s, 1).await;
    pay(&s, &id, &token).await;
    age_payments(&s).await;

    assert_eq!(check(&s, &id, "ord_wrong").await.status, StatusCode::NOT_FOUND);
    let anonymous = send(&s.app, "POST", &format!("/v1/orders/{id}/payment/check"), None, None).await;
    assert_eq!(anonymous.status, StatusCode::NOT_FOUND);
    assert_eq!(s.fake.lookup_count(), 0);
}

#[sqlx::test]
async fn without_online_payments_a_check_just_returns_the_order(db: PgPool) {
    let s = shop_with(db, common::config(), 5, FakeHitpay::default()).await;
    let (id, token) = order(&s, 1).await;

    let res = check(&s, &id, &token).await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    assert_eq!(res.json["status"], "pending_payment");
}

/// Runs one pass of the background sweeps with the shop's config.
async fn sweep(s: &Shop) {
    let state = gnerkulfloot::state::AppState::new(s.db.clone(), s.config.clone()).unwrap();
    gnerkulfloot::worker::run_once(&state).await;
}

/// Lets an order's payment window run out and the sweep release its stock.
async fn lapse(s: &Shop, id: &str) {
    sqlx::query("UPDATE orders SET expires_at = now() - interval '1 minute' WHERE id = $1::uuid")
        .bind(id)
        .execute(&s.db)
        .await
        .unwrap();
    sweep(s).await;
    assert_eq!(order_status(s, id).await.0, "expired");
}

#[sqlx::test]
async fn paid_after_expiry_takes_its_stock_back_if_still_there(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, token) = order(&s, 2).await;
    pay(&s, &id, &token).await;
    lapse(&s, &id).await;
    assert_eq!(stock(&s.db).await, 5);

    s.fake.set("pr_1", "completed", json!("28.00"));
    let body = r#"{"id":"pr_1"}"#;
    assert_eq!(webhook(&s, body, &sign(body)).await, StatusCode::OK);
    assert_eq!(
        order_status(&s, &id).await,
        ("paid".into(), Some("hitpay".into()), None)
    );
    assert_eq!(stock(&s.db).await, 3);
}

#[sqlx::test]
async fn paid_after_expiry_with_stock_gone_is_flagged_for_review(db: PgPool) {
    let s = shop(db, 2).await;
    let (id, token) = order(&s, 2).await;
    pay(&s, &id, &token).await;
    lapse(&s, &id).await;
    order(&s, 2).await; // someone else buys the released stock
    assert_eq!(stock(&s.db).await, 0);

    s.fake.set("pr_1", "completed", json!("28.00"));
    let body = r#"{"id":"pr_1"}"#;
    assert_eq!(webhook(&s, body, &sign(body)).await, StatusCode::OK);
    let (status, _, review) = order_status(&s, &id).await;
    assert_eq!(status, "expired");
    assert!(review.unwrap().contains("sold out"));
    assert_eq!(stock(&s.db).await, 0, "a partial re-hold must not leak");

    let flagged = send(
        &s.app,
        "GET",
        "/v1/admin/orders?needs_review=true",
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(flagged.json["items"].as_array().unwrap().len(), 1);
}

#[sqlx::test]
async fn wrong_amount_is_flagged_not_marked_paid(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, token) = order(&s, 1).await;
    pay(&s, &id, &token).await;
    s.fake.set("pr_1", "completed", json!("1.00"));
    let body = r#"{"id":"pr_1"}"#;
    webhook(&s, body, &sign(body)).await;
    let (status, _, review) = order_status(&s, &id).await;
    assert_eq!(status, "pending_payment");
    assert!(review.unwrap().contains("received 1.00 MYR but asked for 18.00 MYR"));
}

#[sqlx::test]
async fn paying_needs_the_order_token_and_a_configured_adapter(db: PgPool) {
    let s = shop(db.clone(), 5).await;
    let (id, _) = order(&s, 1).await;
    let no_token = send(&s.app, "POST", &format!("/v1/orders/{id}/payment"), None, None).await;
    assert_eq!(no_token.status, StatusCode::NOT_FOUND);
    assert_eq!(s.fake.request_count(), 0);

    // A shop without online payments says so clearly.
    let (fake, _) = FakeHitpay::start().await;
    let plain = Shop {
        app: common::router(db, common::config()),
        ..s
    };
    let (id, token) = order(&plain, 1).await;
    let res = pay(&plain, &id, &token).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(res.json["code"], "payments_disabled");
    assert_eq!(fake.request_count(), 0);
}

#[sqlx::test]
async fn staff_mark_offline_payments(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, _) = order(&s, 1).await;
    let path = format!("/v1/admin/orders/{id}/mark-paid");

    let customer = send(
        &s.app,
        "POST",
        "/v1/auth/register",
        None,
        Some(json!({"email": "c@shop.test", "password": "correct horse battery"})),
    )
    .await;
    let customer = customer.json["token"].as_str().unwrap();
    assert_eq!(
        send(&s.app, "POST", &path, Some(customer), None).await.status,
        StatusCode::FORBIDDEN
    );

    let res = send(&s.app, "POST", &path, Some(&s.admin), None).await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    assert_eq!(res.json["status"], "paid");
    assert_eq!(res.json["paid_via"], "manual");
    assert_eq!(
        send(&s.app, "POST", &path, Some(&s.admin), None).await.json["code"],
        "order_not_payable"
    );
}

#[sqlx::test]
async fn two_people_marking_an_order_paid_at_once_pay_it_once(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, _) = order(&s, 1).await;
    let path = format!("/v1/admin/orders/{id}/mark-paid");

    let attempts: Vec<_> = (0..8)
        .map(|_| {
            let (app, admin, path) = (s.app.clone(), s.admin.clone(), path.clone());
            tokio::spawn(async move { send(&app, "POST", &path, Some(&admin), None).await })
        })
        .collect();
    let mut both = Vec::new();
    for attempt in attempts {
        both.push(attempt.await.unwrap());
    }
    let ok = both.iter().filter(|r| r.status == StatusCode::OK).count();
    assert_eq!(ok, 1, "{:?}", both.iter().map(|r| &r.json).collect::<Vec<_>>());
    assert!(
        both.iter()
            .filter(|r| r.status != StatusCode::OK)
            .all(|r| r.json["code"] == "order_not_payable")
    );
    let (status, via, review) = order_status(&s, &id).await;
    assert_eq!((status.as_str(), via.as_deref()), ("paid", Some("manual")));
    assert_eq!(review, None, "not flagged as paid twice");
}

#[sqlx::test]
async fn a_payment_in_an_unknown_currency_is_flagged_once_not_retried_loudly(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, token) = order(&s, 1).await;
    pay(&s, &id, &token).await;
    // CHAR(3) takes any three letters; QQQ isn't an ISO 4217 code.
    let payment_id: uuid::Uuid = sqlx::query_scalar(
        "UPDATE payments SET currency = 'QQQ', created_at = now() - interval '5 minutes' RETURNING id",
    )
    .fetch_one(&s.db)
    .await
    .unwrap();

    let adapter = gnerkulfloot::payments::from_config(&s.config.payments)
        .unwrap()
        .unwrap();
    let err = gnerkulfloot::payments::refresh(&s.db, adapter.as_ref(), payment_id)
        .await
        .unwrap_err();
    assert!(
        matches!(err, gnerkulfloot::payments::PayError::UnknownCurrency { payment_id: p, ref code } if p == payment_id && code == "QQQ"),
        "{err:?}"
    );
    assert_eq!(
        s.fake.lookup_count(),
        0,
        "no point asking HitPay in a currency we can't read"
    );
    let (status, _, review) = order_status(&s, &id).await;
    assert_eq!(status, "pending_payment");
    let review = review.unwrap();
    assert!(
        review.contains(&format!("payment {payment_id} is stored in an unknown currency")),
        "{review}"
    );

    // Later reconciliation passes still see it pending, but leave the order alone.
    let flagged_at: time::OffsetDateTime = sqlx::query_scalar("SELECT updated_at FROM orders WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&s.db)
        .await
        .unwrap();
    sqlx::query("UPDATE payments SET updated_at = now() - interval '1 minute'")
        .execute(&s.db)
        .await
        .unwrap();
    sweep(&s).await;
    sweep(&s).await;
    let (_, _, again) = order_status(&s, &id).await;
    assert_eq!(again.as_deref(), Some(review.as_str()));
    let updated_at: time::OffsetDateTime = sqlx::query_scalar("SELECT updated_at FROM orders WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&s.db)
        .await
        .unwrap();
    assert_eq!(updated_at, flagged_at, "a retry mustn't re-flag the order");
    let pending: String = sqlx::query_scalar("SELECT status FROM payments")
        .fetch_one(&s.db)
        .await
        .unwrap();
    assert_eq!(
        pending, "pending",
        "the money may have arrived, so it isn't marked failed"
    );
}

#[sqlx::test]
async fn staff_mark_a_lapsed_order_paid_while_its_stock_is_still_there(db: PgPool) {
    let s = shop(db, 5).await;
    let (id, _) = order(&s, 2).await;
    lapse(&s, &id).await;
    assert_eq!(stock(&s.db).await, 5);

    let res = send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/mark-paid"),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    assert_eq!(res.json["status"], "paid");
    assert_eq!(res.json["review_reason"], Value::Null);
    assert_eq!(
        order_status(&s, &id).await,
        ("paid".into(), Some("manual".into()), None)
    );
    assert_eq!(stock(&s.db).await, 3);
}

#[sqlx::test]
async fn staff_cant_mark_a_lapsed_order_paid_once_its_stock_sold_out(db: PgPool) {
    let s = shop(db, 2).await;
    let (id, token) = order(&s, 2).await;
    pay(&s, &id, &token).await;
    lapse(&s, &id).await;
    order(&s, 2).await; // someone else buys the released stock
    assert_eq!(stock(&s.db).await, 0);

    // Staff are told at once, and nothing changes: no status, no flag.
    let res = send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/mark-paid"),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{:?}", res.json);
    assert_eq!(res.json["code"], "stock_sold_out");
    assert!(
        res.json["detail"]
            .as_str()
            .unwrap()
            .contains("Restock the items, or cancel and refund")
    );
    assert_eq!(order_status(&s, &id).await, ("expired".into(), None, None));
    assert_eq!(stock(&s.db).await, 0, "a partial re-hold must not leak");
    let flagged = send(
        &s.app,
        "GET",
        "/v1/admin/orders?needs_review=true",
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(flagged.json["items"].as_array().unwrap().len(), 0);

    // Money arriving online for the same order can't be refused, so it's
    // still accepted and flagged for a person.
    s.fake.set("pr_1", "completed", json!("28.00"));
    let body = r#"{"id":"pr_1"}"#;
    assert_eq!(webhook(&s, body, &sign(body)).await, StatusCode::OK);
    let (status, via, review) = order_status(&s, &id).await;
    assert_eq!((status.as_str(), via), ("expired", None));
    assert!(review.unwrap().contains("sold out"));
}
