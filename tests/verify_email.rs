//! Confirming a customer's email, and the guest orders that brings into the account.

mod common;

use std::sync::Arc;

use axum::{Router, http::StatusCode};
use common::{admin_token, place_order, sellable_sku, send};
use gnerkulfloot::{mail::Log, state::AppState, worker};
use serde_json::{Value, json};
use sqlx::PgPool;

struct Shop {
    app: Router,
    state: AppState,
    log: Log,
    sku: String,
}

async fn shop_with(db: PgPool, verify_email_url: Option<&str>) -> Shop {
    let mut config = common::config();
    config.shop.name = "Kuih Shop".into();
    config.auth.verify_email_url = verify_email_url.map(Into::into);
    let log = Log::new("Kuih Shop <orders@shop.test>".into());
    let mut state = AppState::new(db.clone(), config).unwrap();
    state.mail = Arc::new(log.clone());
    let app = common::router_for(state.clone());
    let admin = admin_token(&app, &db).await;
    let sku = sellable_sku(&app, &admin).await;
    Shop { app, state, log, sku }
}

async fn shop(db: PgPool) -> Shop {
    shop_with(db, Some("https://shop.test/account/verify/?token={token}")).await
}

async fn register(s: &Shop, email: &str) -> String {
    let res = send(
        &s.app,
        "POST",
        "/v1/auth/register",
        None,
        Some(json!({"email": email, "password": "a long enough password"})),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    res.json["token"].as_str().unwrap().to_owned()
}

/// Runs the queue and returns the tokens from every confirmation email sent so far.
async fn links(s: &Shop) -> Vec<String> {
    worker::run_jobs(&s.state).await;
    s.log
        .outbox()
        .iter()
        .filter(|e| e.subject.starts_with("Confirm your email"))
        .map(|e| {
            let at = e.text.find("?token=").expect("a link in the email") + "?token=".len();
            e.text[at..].split_whitespace().next().unwrap().to_owned()
        })
        .collect()
}

async fn verify(s: &Shop, token: &str) -> common::Res {
    send(
        &s.app,
        "POST",
        "/v1/auth/verify-email",
        None,
        Some(json!({"token": token})),
    )
    .await
}

async fn my_orders(s: &Shop, session: &str) -> Vec<Value> {
    let res = send(&s.app, "GET", "/v1/me/orders", Some(session), None).await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    res.json["items"].as_array().unwrap().clone()
}

async fn verified(s: &Shop, session: &str) -> bool {
    send(&s.app, "GET", "/v1/auth/me", Some(session), None).await.json["email_verified"]
        .as_bool()
        .unwrap()
}

async fn login(s: &Shop, email: &str) -> String {
    let res = send(
        &s.app,
        "POST",
        "/v1/auth/login",
        None,
        Some(json!({"email": email, "password": "a long enough password"})),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    res.json["token"].as_str().unwrap().to_owned()
}

#[sqlx::test]
async fn guest_orders_join_the_account_once_the_email_is_confirmed(db: PgPool) {
    let s = shop(db.clone()).await;
    let first = place_order(&s.app, &s.sku, "siti@example.com", None).await;
    let second = place_order(&s.app, &s.sku, "SITI@example.com ", None).await;
    let someone_else = place_order(&s.app, &s.sku, "aminah@example.com", None).await;
    // Another customer may order with any email; that order stays theirs.
    let other = register(&s, "other@example.com").await;
    let theirs = place_order(&s.app, &s.sku, "siti@example.com", Some(&other)).await;

    let session = register(&s, "Siti@Example.com").await;
    assert!(!verified(&s, &session).await);
    assert!(
        my_orders(&s, &session).await.is_empty(),
        "registering alone proves nothing"
    );

    let sent = links(&s).await;
    let email = s
        .log
        .outbox()
        .into_iter()
        .find(|e| e.subject == "Confirm your email · Kuih Shop" && e.to == "siti@example.com")
        .expect("a confirmation email, to the normalized address");
    assert!(email.text.contains("This link works for 24 hours"), "{}", email.text);

    let token = sent.iter().find(|t| email.text.contains(t.as_str())).unwrap();
    assert!(
        email
            .text
            .contains(&format!("https://shop.test/account/verify/?token={token}"))
    );
    // Auto-escaped in HTML (`/` becomes `&#x2f;`), which mail clients decode in an href.
    assert!(email.html.contains(&format!("?token={token}\"")), "{}", email.html);
    let res = verify(&s, token).await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "{:?}", res.json);
    assert!(verified(&s, &session).await);
    let mut mine: Vec<_> = my_orders(&s, &session)
        .await
        .iter()
        .map(|o| o["id"].as_str().unwrap().to_owned())
        .collect();
    mine.sort();
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(mine, expected);

    let owner = |id: String| {
        let db = db.clone();
        async move {
            sqlx::query_scalar!(
                "SELECT customer_id FROM orders WHERE id = $1",
                uuid::Uuid::parse_str(&id).unwrap()
            )
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    assert_eq!(owner(someone_else).await, None, "a different email is left alone");
    assert_eq!(my_orders(&s, &other).await.len(), 1);
    assert!(owner(theirs).await.is_some());

    let again = verify(&s, token).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
    assert_eq!(again.json["code"], "invalid_token");
}

#[sqlx::test]
async fn expired_links_say_so_and_a_new_one_works(db: PgPool) {
    let s = shop(db.clone()).await;
    place_order(&s.app, &s.sku, "siti@example.com", None).await;
    let session = register(&s, "siti@example.com").await;
    let old = links(&s).await.pop().unwrap();
    sqlx::query!("UPDATE email_verifications SET expires_at = now() - interval '1 minute'")
        .execute(&db)
        .await
        .unwrap();

    let res = verify(&s, &old).await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    assert_eq!(res.json["code"], "verification_expired");
    assert!(!verified(&s, &session).await);
    assert!(
        my_orders(&s, &session).await.is_empty(),
        "an expired link claims nothing"
    );
    // Asking again gives the same answer, so the storefront keeps offering a new link.
    assert_eq!(verify(&s, &old).await.json["code"], "verification_expired");

    let resend = send(&s.app, "POST", "/v1/auth/verify-email/resend", Some(&session), None).await;
    assert_eq!(resend.status, StatusCode::ACCEPTED);
    let new = links(&s).await.pop().unwrap();
    assert_ne!(new, old);
    assert_eq!(verify(&s, &new).await.status, StatusCode::NO_CONTENT);
    assert_eq!(my_orders(&s, &session).await.len(), 1);

    // Once confirmed, resending sends nothing.
    let before = s.log.outbox().len();
    send(&s.app, "POST", "/v1/auth/verify-email/resend", Some(&session), None).await;
    worker::run_jobs(&s.state).await;
    assert_eq!(s.log.outbox().len(), before);
}

#[sqlx::test]
async fn bad_tokens_are_refused(db: PgPool) {
    let s = shop(db).await;
    for token in ["", "nope", "gnk_not-a-link"] {
        let res = verify(&s, token).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{token:?}");
        assert_eq!(res.json["code"], "invalid_token");
    }
    let anonymous = send(&s.app, "POST", "/v1/auth/verify-email/resend", None, None).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn every_link_works_until_one_is_used(db: PgPool) {
    let s = shop(db).await;
    let session = register(&s, "siti@example.com").await;
    send(&s.app, "POST", "/v1/auth/verify-email/resend", Some(&session), None).await;
    let sent = links(&s).await;
    assert_eq!(sent.len(), 2, "the registration link and the resent one");
    assert_eq!(verify(&s, &sent[0]).await.status, StatusCode::NO_CONTENT);
    assert_eq!(
        verify(&s, &sent[1]).await.json["code"],
        "invalid_token",
        "using one uses them all"
    );
}

#[sqlx::test]
async fn guest_orders_placed_later_join_at_the_next_login(db: PgPool) {
    let s = shop(db).await;
    let session = register(&s, "siti@example.com").await;
    let token = links(&s).await.pop().unwrap();
    verify(&s, &token).await;

    // Checked out as a guest on another device, while signed out.
    let later = place_order(&s.app, &s.sku, "siti@example.com", None).await;
    assert!(my_orders(&s, &session).await.is_empty());
    let session = login(&s, "siti@example.com").await;
    let mine = my_orders(&s, &session).await;
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0]["id"], later.as_str());
}

#[sqlx::test]
async fn unverified_accounts_claim_nothing_at_login(db: PgPool) {
    let s = shop(db).await;
    register(&s, "siti@example.com").await;
    place_order(&s.app, &s.sku, "siti@example.com", None).await;
    let session = login(&s, "siti@example.com").await;
    assert!(my_orders(&s, &session).await.is_empty());
}

#[sqlx::test]
async fn no_link_is_sent_without_a_verify_email_url(db: PgPool) {
    let s = shop_with(db.clone(), None).await;
    register(&s, "siti@example.com").await;
    assert!(links(&s).await.is_empty());
    let done = sqlx::query_scalar!("SELECT completed_at IS NOT NULL FROM jobs WHERE kind = 'verify_email'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(done, Some(true), "the job finishes instead of retrying forever");
}
