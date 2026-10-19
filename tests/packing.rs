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
