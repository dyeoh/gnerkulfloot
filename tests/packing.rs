//! Packing orders into parcels: the shop's flyers and boxes, and the parcels
//! checkout works out from them.

mod common;

use axum::http::StatusCode;
use common::{admin_token, send};
use serde_json::{Value, json};
use sqlx::PgPool;

#[sqlx::test]
async fn staff_manage_flyers_and_boxes(db: PgPool) {
    let app = common::router(db.clone(), common::config());
    let admin = admin_token(&app, &db).await;

    // The shop starts with EasyParcel's two flyers and no boxes.
    let list = send(&app, "GET", "/v1/admin/shipping/packagings", Some(&admin), None).await;
    assert_eq!(list.status, StatusCode::OK);
    let names: Vec<&str> = list
        .json
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Flyer L (A3)", "Flyer XL (A2)"]);
    assert!(list.json.as_array().unwrap().iter().all(|p| p["kind"] == "satchel"));

    let made = send(
        &app,
        "POST",
        "/v1/admin/shipping/packagings",
        Some(&admin),
        Some(json!({
            "kind": "box", "name": "Mug box", "size": {"length_mm": 300, "width_mm": 200, "height_mm": 150},
            "max_weight_g": 10000, "weight_g": 180, "position": 5
        })),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{:?}", made.json);
    assert_eq!(made.json["active"], true);
    let id = made.json["id"].as_str().unwrap().to_owned();

    let changed = send(
        &app,
        "PATCH",
        &format!("/v1/admin/shipping/packagings/{id}"),
        Some(&admin),
        Some(json!({"max_weight_g": null, "active": false})),
    )
    .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.json);
    assert_eq!(changed.json["max_weight_g"], Value::Null);
    assert_eq!(changed.json["active"], false);
    assert_eq!(changed.json["size"]["height_mm"], 150, "left alone");

    for bad in [
        json!({"kind": "box", "name": "Flat", "size": {"length_mm": 300, "width_mm": 200, "height_mm": 0}}),
        json!({"kind": "satchel", "name": "Fat flyer", "size": {"length_mm": 300, "width_mm": 200, "height_mm": 200}}),
        json!({"kind": "box", "name": " ", "size": {"length_mm": 300, "width_mm": 200, "height_mm": 100}}),
        json!({"kind": "box", "name": "Heavy", "size": {"length_mm": 300, "width_mm": 200, "height_mm": 100}, "weight_g": -1}),
    ] {
        let res = send(
            &app,
            "POST",
            "/v1/admin/shipping/packagings",
            Some(&admin),
            Some(bad.clone()),
        )
        .await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{bad}");
    }

    let gone = send(
        &app,
        "DELETE",
        &format!("/v1/admin/shipping/packagings/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    let again = send(
        &app,
        "DELETE",
        &format!("/v1/admin/shipping/packagings/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(again.status, StatusCode::NOT_FOUND);

    let shopper = send(&app, "GET", "/v1/admin/shipping/packagings", None, None).await;
    assert_eq!(shopper.status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn box_sizes_are_suggested_from_the_catalogue_and_past_orders(db: PgPool) {
    let app = common::router(db.clone(), common::config());
    let admin = admin_token(&app, &db).await;
    let kuih = common::sellable_sku(&app, &admin).await; // unmeasured, ships in a flyer
    let mut mug = String::new();
    for (name, packing, size) in [
        ("Enamel mug", "requires_box", [110, 80, 80]),
        ("Canister", "requires_box", [100, 100, 140]),
    ] {
        let p = send(
            &app,
            "POST",
            "/v1/admin/products",
            Some(&admin),
            Some(json!({"name": name, "status": "active", "packing": packing})),
        )
        .await;
        let sku = send(
            &app,
            "POST",
            &format!("/v1/admin/products/{}/skus", p.json["id"].as_str().unwrap()),
            Some(&admin),
            Some(
                json!({"code": name.replace(' ', "-"), "name": "", "stock_available": 10, "weight_g": 200,
                        "size": {"length_mm": size[0], "width_mm": size[1], "height_mm": size[2]},
                        "prices": [{"currency": "MYR", "amount": 2000}]}),
            ),
        )
        .await;
        assert_eq!(sku.status, StatusCode::CREATED, "{:?}", sku.json);
        if mug.is_empty() {
            mug = sku.json["id"].as_str().unwrap().to_owned();
        }
    }
    // Someone bought two mugs.
    let address = json!({"name": "Siti", "line1": "1 Jalan Ampang", "city": "Kuala Lumpur", "state": "Kuala Lumpur",
                         "postcode": "50450", "country": "MY", "phone": "012-345 6789"});
    let quote = send(
        &app,
        "POST",
        "/v1/checkout/quote",
        None,
        Some(json!({"currency": "MYR", "lines": [{"sku_id": mug, "quantity": 2}],
                    "destination": {"country": "MY", "state": "Kuala Lumpur", "postcode": "50450"}})),
    )
    .await;
    let option = quote.json["shipping"]["id"].as_str().unwrap().to_owned();
    let placed = send(
        &app,
        "POST",
        "/v1/orders",
        None,
        Some(json!({
            "email": "siti@example.com", "currency": "MYR", "lines": [{"sku_id": mug, "quantity": 2}],
            "shipping_option_id": option, "shipping_address": address,
        })),
    )
    .await;
    assert_eq!(placed.status, StatusCode::CREATED, "{:?}", placed.json);
    let id = placed.json["order"]["id"].as_str().unwrap();
    send(
        &app,
        "POST",
        &format!("/v1/admin/orders/{id}/mark-paid"),
        Some(&admin),
        None,
    )
    .await;

    use gnerkulfloot::shipping::suggest;
    let baskets = suggest::samples(&mut db.acquire().await.unwrap()).await.unwrap();
    // Three variants alone, six pairs, one order.
    assert_eq!(baskets.len(), 3 + 6 + 1);
    let past = baskets
        .iter()
        .find(|b| b.weight > 1)
        .expect("the order counts for more");
    assert_eq!(past.items.len(), 2);
    assert!(past.items.iter().all(|i| i.sku_id.to_string() == mug));
    assert!(
        baskets
            .iter()
            .any(|b| b.items.iter().any(|i| i.sku_id.to_string() == kuih))
    );

    let s = suggest::suggest(&baskets, 2, 20);
    assert_eq!(s.boxes.len(), 2, "{s:?}");
    assert_eq!(s.unboxed, 0, "every mug and canister has a box: {s:?}");
    assert!(suggest::render(&s).contains("Inside (cm)"));
}
