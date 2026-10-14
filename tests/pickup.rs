//! Picking up from the shop: offered without an address, free, taxed where
//! it's collected, and never shipped.

mod common;

use std::sync::Arc;

use axum::{Router, http::StatusCode};
use common::{admin_token, sellable_sku, send};
use gnerkulfloot::{mail::Log, state::AppState, worker};
use serde_json::{Value, json};
use sqlx::PgPool;

struct Shop {
    app: Router,
    state: AppState,
    admin: String,
    sku: String,
    log: Log,
}

async fn shop(db: PgPool) -> Shop {
    let log = Log::new("shop@shop.test".into());
    let mut state = AppState::new(db.clone(), common::config()).unwrap();
    state.mail = Arc::new(log.clone());
    let app = common::router_for(state.clone());
    let admin = admin_token(&app, &db).await;
    let sku = sellable_sku(&app, &admin).await; // flat "Pos Laju" RM 8 for Malaysia
    Shop {
        app,
        state,
        admin,
        sku,
        log,
    }
}

const POINT: &str = r#"{"name": "Flootshop Padungan", "address_1": "12 Jalan Padungan", "city": "Kuching",
    "state": "Sarawak", "postcode": "93100", "country": "MY", "hours": "Mon–Sat 10am–6pm"}"#;

/// Switches methods (and the pickup point) through the settings, as an admin would.
async fn set_methods(s: &Shop, methods: Value, pickup: Option<&str>) -> common::Res {
    let mut settings = send(&s.app, "GET", "/v1/admin/shipping/settings", Some(&s.admin), None)
        .await
        .json;
    settings["methods"] = methods;
    if let Some(p) = pickup {
        settings["pickup"] = serde_json::from_str(p).unwrap();
    }
    send(
        &s.app,
        "PUT",
        "/v1/admin/shipping/settings",
        Some(&s.admin),
        Some(settings),
    )
    .await
}

async fn quote(s: &Shop, destination: Option<Value>, option: Option<&str>) -> Value {
    let mut body =
        json!({"currency": "MYR", "lines": [{"sku_id": s.sku, "quantity": 1}], "shipping_option_id": option});
    if let Some(d) = destination {
        body["destination"] = d;
    }
    let res = send(&s.app, "POST", "/v1/checkout/quote", None, Some(body)).await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    res.json
}

fn ids(quote: &Value) -> Vec<&str> {
    quote["shipping_options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect()
}

#[sqlx::test]
async fn pickup_needs_an_address_before_it_can_be_offered(db: PgPool) {
    let s = shop(db).await;
    let res = set_methods(&s, json!(["flat_rate", "pickup"]), None).await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    assert!(
        res.json["detail"].as_str().unwrap().contains("pickup point"),
        "{:?}",
        res.json
    );

    assert_eq!(
        set_methods(&s, json!(["flat_rate", "pickup"]), Some(POINT))
            .await
            .status,
        StatusCode::OK
    );
    let saved = send(&s.app, "GET", "/v1/admin/shipping/settings", Some(&s.admin), None)
        .await
        .json;
    assert_eq!(saved["pickup"]["hours"], "Mon–Sat 10am–6pm");
    assert_eq!(saved["methods"], json!(["flat_rate", "pickup"]));
}

#[sqlx::test]
async fn without_an_address_only_pickup_is_offered(db: PgPool) {
    let s = shop(db).await;
    // Before pickup is on, a shopper with no address has nothing to choose.
    assert!(ids(&quote(&s, None, None).await).is_empty());

    set_methods(&s, json!(["flat_rate", "pickup"]), Some(POINT)).await;
    let q = quote(&s, None, None).await;
    assert_eq!(ids(&q), ["pickup:shop"]);
    let option = &q["shipping_options"][0];
    assert_eq!(option["name"], "Pick up at Flootshop Padungan");
    assert_eq!(option["price"]["amount"], 0, "free");
    assert_eq!(option["details"], "12 Jalan Padungan, 93100 Kuching · Mon–Sat 10am–6pm");

    // With an address, it's offered next to delivery, cheapest first.
    let q = quote(
        &s,
        Some(json!({"country": "MY", "state": "Selangor", "postcode": "40000"})),
        None,
    )
    .await;
    assert_eq!(ids(&q)[0], "pickup:shop");
    assert!(ids(&q).iter().any(|id| id.starts_with("flat_rate:")));
    assert_eq!(
        q["shipping"]["adapter"], "flat_rate",
        "an address means delivery: free pickup is a choice, not the default"
    );

    // Switched off, it's gone.
    set_methods(&s, json!(["flat_rate"]), None).await;
    assert!(ids(&quote(&s, None, None).await).is_empty());
}

#[sqlx::test]
async fn collected_orders_are_taxed_where_theyre_collected(db: PgPool) {
    let s = shop(db).await;
    set_methods(&s, json!(["flat_rate", "pickup"]), Some(POINT)).await;
    for rule in [
        json!({"name": "SST", "country": "MY", "rate_bp": 600}),
        json!({"name": "Sarawak relief", "country": "MY", "state": "Sarawak", "rate_bp": 0}),
    ] {
        let res = send(&s.app, "POST", "/v1/admin/tax-rules", Some(&s.admin), Some(rule)).await;
        assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    }
    let selangor = Some(json!({"country": "MY", "state": "Selangor", "postcode": "40000"}));
    let delivered = quote(
        &s,
        selangor.clone(),
        Some(ids(&quote(&s, selangor.clone(), None).await)[1]),
    )
    .await;
    assert_eq!(
        delivered["tax"]["rate_bp"], 600,
        "delivered to Selangor: Selangor's tax"
    );
    let collected = quote(&s, selangor, Some("pickup:shop")).await;
    assert_eq!(collected["tax"]["rate_bp"], 0, "collected in Sarawak: Sarawak's tax");
    assert_eq!(
        quote(&s, None, Some("pickup:shop")).await["tax"]["name"],
        "Sarawak relief"
    );
}

#[sqlx::test]
async fn a_pickup_order_needs_only_a_name_and_phone(db: PgPool) {
    let s = shop(db).await;
    set_methods(&s, json!(["pickup"]), Some(POINT)).await;
    let order = |address: Value| {
        let app = s.app.clone();
        let sku = s.sku.clone();
        async move {
            send(
                &app,
                "POST",
                "/v1/orders",
                None,
                Some(json!({
                    "email": "siti@example.com", "currency": "MYR", "lines": [{"sku_id": sku, "quantity": 1}],
                    "shipping_option_id": "pickup:shop", "shipping_address": address,
                })),
            )
            .await
        }
    };
    let missing = order(json!({"name": "Siti", "line1": "", "city": "", "postcode": "", "country": ""})).await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    assert!(missing.json["detail"].as_str().unwrap().contains("phone"));

    let placed =
        order(json!({"name": "Siti", "phone": "012-345 6789", "line1": "", "city": "", "postcode": "", "country": ""}))
            .await;
    assert_eq!(placed.status, StatusCode::CREATED, "{:?}", placed.json);
    let o = &placed.json["order"];
    assert_eq!(o["shipping"]["adapter"], "pickup");
    assert_eq!(
        o["shipping"]["details"],
        "12 Jalan Padungan, 93100 Kuching · Mon–Sat 10am–6pm"
    );
    assert_eq!(
        (
            o["shipping_address"]["name"].as_str(),
            o["shipping_address"]["country"].as_str()
        ),
        (Some("Siti"), Some("MY"))
    );
    let total = o["total"]["amount"].as_i64().unwrap();
    assert_eq!(total, 1000, "free pickup: just the item");

    // Delivery still needs the whole address.
    let flat = send(&s.app, "POST", "/v1/orders", None, Some(json!({
        "email": "siti@example.com", "currency": "MYR", "lines": [{"sku_id": s.sku, "quantity": 1}],
        "shipping_option_id": "flat_rate:anything", "shipping_address": {"name": "Siti", "phone": "0123", "line1": "", "city": "", "postcode": "", "country": "MY"},
    }))).await;
    assert_eq!(flat.status, StatusCode::BAD_REQUEST);

    // The emails say where to collect, not where it's shipped.
    let id = o["id"].as_str().unwrap();
    send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/mark-paid"),
        Some(&s.admin),
        None,
    )
    .await;
    worker::run_jobs(&s.state).await;
    let paid = s
        .log
        .outbox()
        .into_iter()
        .find(|e| e.subject.starts_with("Payment received"))
        .unwrap();
    assert!(paid.text.contains("Pick up at Flootshop Padungan:"), "{}", paid.text);
    assert!(
        paid.text.contains("Mon–Sat 10am–6pm") && paid.text.contains("collect it"),
        "{}",
        paid.text
    );
    assert!(!paid.text.contains("Shipping to"), "{}", paid.text);

    // Picked up: staff mark it collected the usual way.
    let collected = send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/fulfil"),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(collected.json["status"], "fulfilled");
}

/// A pickup order, placed as a guest. Returns its id.
async fn pickup_order(s: &Shop) -> String {
    let placed = send(
        &s.app,
        "POST",
        "/v1/orders",
        None,
        Some(json!({
            "email": "siti@example.com", "currency": "MYR", "lines": [{"sku_id": s.sku, "quantity": 1}],
            "shipping_option_id": "pickup:shop", "shipping_address": {"name": "Siti", "phone": "012-345 6789"},
        })),
    )
    .await;
    assert_eq!(placed.status, StatusCode::CREATED, "{:?}", placed.json);
    placed.json["order"]["id"].as_str().unwrap().to_owned()
}

async fn ready(s: &Shop, id: &str) -> common::Res {
    send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/ready"),
        Some(&s.admin),
        None,
    )
    .await
}

#[sqlx::test]
async fn customers_are_told_once_when_their_order_is_ready(db: PgPool) {
    let s = shop(db).await;
    set_methods(&s, json!(["flat_rate", "pickup"]), Some(POINT)).await;
    let id = pickup_order(&s).await;
    assert_eq!(ready(&s, &id).await.status, StatusCode::CONFLICT, "not paid yet");
    send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/mark-paid"),
        Some(&s.admin),
        None,
    )
    .await;

    let res = ready(&s, &id).await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    assert_eq!(res.json["status"], "ready_for_pickup");
    assert!(res.json["ready_at"].is_string());
    assert_eq!(ready(&s, &id).await.status, StatusCode::CONFLICT, "already ready");
    let paid_again = send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/mark-paid"),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(paid_again.status, StatusCode::CONFLICT, "a ready order is already paid");

    worker::run_jobs(&s.state).await;
    worker::run_jobs(&s.state).await;
    let told: Vec<_> = s
        .log
        .outbox()
        .into_iter()
        .filter(|e| e.subject.contains("is ready to collect"))
        .collect();
    assert_eq!(told.len(), 1);
    let email = &told[0];
    assert!(
        email.text.contains("ready to collect at Flootshop Padungan"),
        "{}",
        email.text
    );
    assert!(
        email
            .text
            .contains("12 Jalan Padungan, 93100 Kuching · Mon–Sat 10am–6pm"),
        "{}",
        email.text
    );
    assert!(email.html.contains("Bring your order number"), "{}", email.html);

    let listed = send(
        &s.app,
        "GET",
        "/v1/admin/orders?status=ready_for_pickup",
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(listed.json["items"][0]["id"], id.as_str());

    let collected = send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{id}/fulfil"),
        Some(&s.admin),
        None,
    )
    .await;
    assert_eq!(collected.json["status"], "fulfilled");
    assert!(collected.json["fulfilled_at"].is_string() && collected.json["ready_at"].is_string());
}

#[sqlx::test]
async fn only_paid_pickup_orders_can_be_ready(db: PgPool) {
    let s = shop(db.clone()).await;
    set_methods(&s, json!(["flat_rate", "pickup"]), Some(POINT)).await;
    let delivery = common::place_order(&s.app, &s.sku, "siti@example.com", None).await;
    send(
        &s.app,
        "POST",
        &format!("/v1/admin/orders/{delivery}/mark-paid"),
        Some(&s.admin),
        None,
    )
    .await;
    let res = ready(&s, &delivery).await;
    assert_eq!(res.status, StatusCode::CONFLICT);
    assert!(
        res.json["detail"].as_str().unwrap().contains("only pickup orders"),
        "{:?}",
        res.json
    );
    assert_eq!(
        ready(&s, "01a00000-0000-7000-8000-000000000000").await.status,
        StatusCode::NOT_FOUND
    );
}
