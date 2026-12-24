//! Sign in with an OpenID Connect provider, Apple and GitHub, end to end against
//! a fake provider that plays all three.

mod common;

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use axum::{
    Form, Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode, header},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use common::{admin_token, send};
use gnerkulfloot::config::{AppleConfig, Config, GithubConfig, OidcConfig, SignInConfig};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, jwk::Jwk};
use reqwest::Url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;

const KEY_PEM: &str = include_str!("fixtures/test-ec-key.pem");
const CLIENT_ID: &str = "shop-client";
const CLIENT_SECRET: &str = "shop-secret";
const SHOP: &str = "https://shop.test";

fn key() -> EncodingKey {
    EncodingKey::from_ec_pem(KEY_PEM.as_bytes()).unwrap()
}

/// What the fake hands out for one authorization code.
#[derive(Clone)]
struct Grant {
    /// The OIDC token endpoint's `id_token`.
    id_token: String,
    /// What the GitHub API reports for the code's access token.
    github: Option<(u64, Value)>,
    /// The PKCE challenge from the authorize URL, checked at the token endpoint.
    challenge: Option<String>,
}

/// A stand-in for an OpenID Connect issuer and GitHub's OAuth + API.
#[derive(Clone)]
struct FakeProvider {
    base: String,
    grants: Arc<Mutex<HashMap<String, Grant>>>,
    /// The client secrets the token endpoint received, newest last.
    secrets: Arc<Mutex<Vec<String>>>,
}

impl FakeProvider {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = FakeProvider {
            base: format!("http://{}", listener.local_addr().unwrap()),
            grants: Arc::default(),
            secrets: Arc::default(),
        };
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/jwks", get(jwks))
            .route("/token", post(token))
            .route("/login/oauth/access_token", post(github_token))
            .route("/user", get(github_user))
            .route("/user/emails", get(github_emails))
            .with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        fake
    }

    fn grant(&self, code: &str, grant: Grant) {
        self.grants.lock().unwrap().insert(code.into(), grant);
    }

    /// An ID token signed by this issuer.
    #[expect(
        clippy::unused_self,
        clippy::needless_pass_by_value,
        reason = "reads as this issuer signing a token, from claims the test is done with"
    )]
    fn id_token(&self, claims: Value) -> String {
        let header = Header {
            kid: Some("test-key".into()),
            ..Header::new(Algorithm::ES256)
        };
        jsonwebtoken::encode(&header, &claims, &key()).unwrap()
    }

    /// Claims a well-behaved issuer would put in a token for this sign-in.
    fn claims(&self, sub: &str, email: &str, verified: bool, nonce: &str) -> Value {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        json!({
            "iss": self.base, "aud": CLIENT_ID, "sub": sub, "iat": now, "exp": now + 300,
            "email": email, "email_verified": verified, "nonce": nonce,
        })
    }
}

async fn discovery(State(fake): State<FakeProvider>) -> Json<Value> {
    let b = &fake.base;
    Json(json!({
        "issuer": b,
        "authorization_endpoint": format!("{b}/authorize"),
        "token_endpoint": format!("{b}/token"),
        "jwks_uri": format!("{b}/jwks"),
    }))
}

async fn jwks() -> Json<Value> {
    let mut jwk = serde_json::to_value(Jwk::from_encoding_key(&key(), Algorithm::ES256).unwrap()).unwrap();
    jwk["kid"] = "test-key".into();
    Json(json!({"keys": [jwk]}))
}

/// Checks the code and the PKCE verifier, like a real token endpoint.
fn redeem(fake: &FakeProvider, form: &HashMap<String, String>) -> Option<Grant> {
    let grant = fake.grants.lock().unwrap().remove(form.get("code")?)?;
    if let Some(challenge) = &grant.challenge {
        let verifier = form.get("code_verifier")?;
        if &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) != challenge {
            return None;
        }
    }
    Some(grant)
}

async fn token(
    State(fake): State<FakeProvider>,
    Form(form): Form<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let refuse = || (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant"})));
    if form.get("client_id").map(String::as_str) != Some(CLIENT_ID) {
        return Err(refuse());
    }
    fake.secrets
        .lock()
        .unwrap()
        .push(form.get("client_secret").cloned().unwrap_or_default());
    let grant = redeem(&fake, &form).ok_or_else(refuse)?;
    Ok(Json(
        json!({"access_token": "at", "token_type": "Bearer", "id_token": grant.id_token}),
    ))
}

async fn github_token(State(fake): State<FakeProvider>, Form(form): Form<HashMap<String, String>>) -> Json<Value> {
    if form.get("client_secret").map(String::as_str) != Some(CLIENT_SECRET) {
        return Json(json!({"error": "incorrect_client_credentials"}));
    }
    let code = form.get("code").cloned().unwrap_or_default();
    match redeem(&fake, &form) {
        // The access token is the code, so the API handlers can find the grant again.
        Some(grant) => {
            fake.grants.lock().unwrap().insert(format!("token:{code}"), grant);
            Json(json!({"access_token": code, "token_type": "bearer"}))
        }
        // GitHub reports a bad code as 200 with an `error`.
        None => Json(json!({"error": "bad_verification_code"})),
    }
}

fn github_grant(fake: &FakeProvider, headers: &HeaderMap) -> Result<(u64, Value), StatusCode> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    fake.grants
        .lock()
        .unwrap()
        .get(&format!("token:{token}"))
        .and_then(|g| g.github.clone())
        .ok_or(StatusCode::UNAUTHORIZED)
}

async fn github_user(State(fake): State<FakeProvider>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let (id, _) = github_grant(&fake, &headers)?;
    Ok(Json(json!({"id": id, "login": "someone"})))
}

async fn github_emails(State(fake): State<FakeProvider>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    Ok(Json(github_grant(&fake, &headers)?.1))
}

fn oidc(fake: &FakeProvider) -> SignInConfig {
    SignInConfig::Oidc(OidcConfig {
        name: "Fake ID".into(),
        issuer: fake.base.clone(),
        client_id: CLIENT_ID.into(),
        client_secret: CLIENT_SECRET.into(),
    })
}

fn config_with(providers: impl IntoIterator<Item = (&'static str, SignInConfig)>, customer_accounts: bool) -> Config {
    let mut config = common::config();
    config.server.public_url = Some("http://api.test".into());
    config.server.cors_origins = vec![SHOP.into()];
    config.auth.customer_accounts = customer_accounts;
    config.auth.sign_in_with = providers
        .into_iter()
        .map(|(id, c)| (id.to_owned(), c))
        .collect::<BTreeMap<_, _>>();
    config
}

/// A sign-in that has been sent to the provider.
struct Started {
    /// The provider's authorize URL's query.
    params: HashMap<String, String>,
}

impl Started {
    fn state(&self) -> &str {
        &self.params["state"]
    }
    fn nonce(&self) -> &str {
        &self.params["nonce"]
    }
    fn challenge(&self) -> Option<String> {
        self.params.get("code_challenge").cloned()
    }
}

async fn start(app: &Router, provider: &str) -> Started {
    let res = send(
        app,
        "GET",
        &format!("/v1/auth/sign-in/{provider}?return_to={SHOP}/signed-in"),
        None,
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{:?}", res.json);
    let url = Url::parse(res.headers[header::LOCATION].to_str().unwrap()).unwrap();
    Started {
        params: url.query_pairs().into_owned().collect(),
    }
}

/// The provider sends the browser back; returns the storefront URL's query.
async fn callback(app: &Router, provider: &str, query: &str) -> HashMap<String, String> {
    let res = send(
        app,
        "GET",
        &format!("/v1/auth/sign-in/{provider}/callback?{query}"),
        None,
        None,
    )
    .await;
    storefront_query(res.status, &res.headers)
}

fn storefront_query(status: StatusCode, headers: &HeaderMap) -> HashMap<String, String> {
    assert_eq!(status, StatusCode::SEE_OTHER);
    let url = Url::parse(headers[header::LOCATION].to_str().unwrap()).unwrap();
    assert_eq!(
        url.as_str().split('?').next(),
        Some(format!("{SHOP}/signed-in").as_str())
    );
    url.query_pairs().into_owned().collect()
}

/// Trades the storefront's code for a session token.
async fn complete(app: &Router, code: &str) -> common::Res {
    send(
        app,
        "POST",
        "/v1/auth/sign-in/complete",
        None,
        Some(json!({"code": code})),
    )
    .await
}

/// A whole OIDC sign-in with the given claims; returns the storefront's query.
async fn sign_in_oidc(
    app: &Router,
    fake: &FakeProvider,
    claims: impl FnOnce(&Started) -> Value,
) -> HashMap<String, String> {
    let started = start(app, "fake").await;
    let code = format!("code-{}", uuid::Uuid::new_v4());
    fake.grant(
        &code,
        Grant {
            id_token: fake.id_token(claims(&started)),
            github: None,
            challenge: started.challenge(),
        },
    );
    callback(app, "fake", &format!("state={}&code={code}", started.state())).await
}

#[sqlx::test]
async fn options_list_the_configured_providers(db: PgPool) {
    let fake = FakeProvider::start().await;
    let github = SignInConfig::Github(GithubConfig {
        name: "GitHub".into(),
        client_id: CLIENT_ID.into(),
        client_secret: CLIENT_SECRET.into(),
        web_base: None,
        api_base: None,
    });
    let app = common::router(db, config_with([("fake", oidc(&fake)), ("github", github)], false));
    let res = send(&app, "GET", "/v1/auth/options", None, None).await;
    assert_eq!(
        res.json,
        json!({"customer_accounts": false, "sign_in_with": [
            {"id": "fake", "name": "Fake ID"}, {"id": "github", "name": "GitHub"},
        ]})
    );
}

#[sqlx::test]
async fn links_a_verified_email_to_the_existing_admin(db: PgPool) {
    let fake = FakeProvider::start().await;
    let app = common::router(db.clone(), config_with([("fake", oidc(&fake))], false));
    admin_token(&app, &db).await;

    let back = sign_in_oidc(&app, &fake, |s| {
        fake.claims("sub-1", "Admin@Shop.test", true, s.nonce())
    })
    .await;
    assert!(!back.contains_key("error"), "{back:?}");
    let session = complete(&app, &back["code"]).await;
    assert_eq!(session.status, StatusCode::OK, "{:?}", session.json);
    assert_eq!(session.json["user"]["email"], "admin@shop.test");
    let token = session.json["token"].as_str().unwrap();
    let me = send(&app, "GET", "/v1/auth/me", Some(token), None).await;
    assert_eq!(me.json["role"], "admin");

    // Next time the provider's id is enough, even if the email there has changed.
    let back = sign_in_oidc(&app, &fake, |s| {
        fake.claims("sub-1", "renamed@elsewhere.test", false, s.nonce())
    })
    .await;
    let again = complete(&app, &back["code"]).await;
    assert_eq!(again.json["user"]["id"], session.json["user"]["id"]);
}

#[sqlx::test]
async fn new_people_get_a_customer_account_only_when_accounts_are_on(db: PgPool) {
    let fake = FakeProvider::start().await;

    let off = common::router(db.clone(), config_with([("fake", oidc(&fake))], false));
    let back = sign_in_oidc(&off, &fake, |s| fake.claims("sub-2", "new@shop.test", true, s.nonce())).await;
    assert_eq!(back.get("error").map(String::as_str), Some("no_account"));

    let on = common::router(db.clone(), config_with([("fake", oidc(&fake))], true));
    let back = sign_in_oidc(&on, &fake, |s| fake.claims("sub-2", "new@shop.test", true, s.nonce())).await;
    let session = complete(&on, &back["code"]).await;
    assert_eq!(session.json["user"]["role"], "customer");
    let hash = sqlx::query_scalar!("SELECT password_hash FROM users WHERE email = 'new@shop.test'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(hash, None, "a provider-only account has no password");

    // Once customer accounts are switched off, that customer can't sign in either.
    let back = sign_in_oidc(&off, &fake, |s| fake.claims("sub-2", "new@shop.test", true, s.nonce())).await;
    assert_eq!(
        back.get("error").map(String::as_str),
        Some("customer_accounts_disabled")
    );
}

#[sqlx::test]
async fn a_verified_provider_email_brings_in_guest_orders(db: PgPool) {
    let fake = FakeProvider::start().await;
    let app = common::router(db.clone(), config_with([("fake", oidc(&fake))], true));
    let admin = admin_token(&app, &db).await;
    let sku = common::sellable_sku(&app, &admin).await;
    let order = common::place_order(&app, &sku, "guest@shop.test", None).await;

    let back = sign_in_oidc(&app, &fake, |s| {
        fake.claims("sub-g", "Guest@Shop.test", true, s.nonce())
    })
    .await;
    let session = complete(&app, &back["code"]).await;
    let token = session.json["token"].as_str().unwrap();
    let me = send(&app, "GET", "/v1/auth/me", Some(token), None).await;
    assert_eq!(me.json["email_verified"], true, "the provider vouched for it");
    let mine = send(&app, "GET", "/v1/me/orders", Some(token), None).await;
    assert_eq!(mine.json["items"][0]["id"], order.as_str());
}

#[sqlx::test]
async fn unverified_emails_are_never_linked(db: PgPool) {
    let fake = FakeProvider::start().await;
    let app = common::router(db.clone(), config_with([("fake", oidc(&fake))], true));
    admin_token(&app, &db).await;

    // Anyone can type the admin's address into some provider account.
    let back = sign_in_oidc(&app, &fake, |s| {
        fake.claims("attacker", "admin@shop.test", false, s.nonce())
    })
    .await;
    assert_eq!(back.get("error").map(String::as_str), Some("email_not_verified"));
    let links = sqlx::query_scalar!("SELECT count(*) FROM user_identities")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(links, Some(0));
}

#[sqlx::test]
async fn id_tokens_are_checked(db: PgPool) {
    type Make<'a> = Box<dyn Fn(&Started) -> String + 'a>;
    let fake = FakeProvider::start().await;
    let app = common::router(db.clone(), config_with([("fake", oidc(&fake))], true));

    let tampered = |s: &Started| {
        let good = fake.id_token(fake.claims("sub", "a@shop.test", true, s.nonce()));
        let forged = fake.id_token(fake.claims("someone-else", "a@shop.test", true, s.nonce()));
        // The forged claims with the good token's signature.
        let (_, sig) = good.rsplit_once('.').unwrap();
        let (body, _) = forged.rsplit_once('.').unwrap();
        format!("{body}.{sig}")
    };
    let hs256 = |s: &Started| {
        let claims = fake.claims("sub", "a@shop.test", true, s.nonce());
        jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(CLIENT_SECRET.as_bytes()).unwrap(),
        )
        .unwrap()
    };
    let cases: Vec<(&str, Make)> = vec![
        (
            "wrong nonce",
            Box::new(|_| fake.id_token(fake.claims("sub", "a@shop.test", true, "other"))),
        ),
        (
            "wrong audience",
            Box::new(|s| {
                let mut c = fake.claims("sub", "a@shop.test", true, s.nonce());
                c["aud"] = "someone-else".into();
                fake.id_token(c)
            }),
        ),
        (
            "wrong issuer",
            Box::new(|s| {
                let mut c = fake.claims("sub", "a@shop.test", true, s.nonce());
                c["iss"] = "https://evil.test".into();
                fake.id_token(c)
            }),
        ),
        (
            "expired",
            Box::new(|s| {
                let mut c = fake.claims("sub", "a@shop.test", true, s.nonce());
                c["exp"] = 1_000_000_000.into();
                fake.id_token(c)
            }),
        ),
        ("tampered", Box::new(tampered)),
        ("signed with the client secret", Box::new(hs256)),
    ];
    for (name, make) in cases {
        let started = start(&app, "fake").await;
        let code = name.replace(' ', "-");
        fake.grant(
            &code,
            Grant {
                id_token: make(&started),
                github: None,
                challenge: started.challenge(),
            },
        );
        let back = callback(&app, "fake", &format!("state={}&code={code}", started.state())).await;
        assert_eq!(back.get("error").map(String::as_str), Some("failed"), "{name}");
    }
    let users = sqlx::query_scalar!("SELECT count(*) FROM users")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(users, Some(0));
}

#[sqlx::test]
async fn states_and_codes_work_once(db: PgPool) {
    let fake = FakeProvider::start().await;
    let app = common::router(db, config_with([("fake", oidc(&fake))], true));

    let started = start(&app, "fake").await;
    fake.grant(
        "c1",
        Grant {
            id_token: fake.id_token(fake.claims("sub", "a@shop.test", true, started.nonce())),
            github: None,
            challenge: started.challenge(),
        },
    );
    let query = format!("state={}&code=c1", started.state());
    let back = callback(&app, "fake", &query).await;
    assert_eq!(complete(&app, &back["code"]).await.status, StatusCode::OK);
    assert_eq!(complete(&app, &back["code"]).await.status, StatusCode::UNAUTHORIZED);

    // Replaying the callback: the attempt is gone, so there's nowhere to send the browser.
    let replay = send(
        &app,
        "GET",
        &format!("/v1/auth/sign-in/fake/callback?{query}"),
        None,
        None,
    )
    .await;
    assert_eq!(replay.status, StatusCode::BAD_REQUEST);
    let made_up = send(
        &app,
        "GET",
        "/v1/auth/sign-in/fake/callback?state=nope&code=c1",
        None,
        None,
    )
    .await;
    assert_eq!(made_up.status, StatusCode::BAD_REQUEST);
    assert_eq!(complete(&app, "made-up").await.status, StatusCode::UNAUTHORIZED);

    // A cancelled sign-in goes back to the storefront with a reason.
    let started = start(&app, "fake").await;
    let back = callback(&app, "fake", &format!("state={}&error=access_denied", started.state())).await;
    assert_eq!(back.get("error").map(String::as_str), Some("cancelled"));
}

#[sqlx::test]
async fn only_known_providers_and_our_own_sites(db: PgPool) {
    let fake = FakeProvider::start().await;
    let app = common::router(db, config_with([("fake", oidc(&fake))], true));

    let started = start(&app, "fake").await;
    assert_eq!(started.params["client_id"], CLIENT_ID);
    assert_eq!(
        started.params["redirect_uri"],
        "http://api.test/v1/auth/sign-in/fake/callback"
    );
    assert_eq!(started.params["code_challenge_method"], "S256");

    for return_to in ["https://evil.test/", "https://shop.test.evil.test/", "/signed-in"] {
        let res = send(
            &app,
            "GET",
            &format!("/v1/auth/sign-in/fake?return_to={return_to}"),
            None,
            None,
        )
        .await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{return_to}");
    }
    let res = send(
        &app,
        "GET",
        &format!("/v1/auth/sign-in/nope?return_to={SHOP}/"),
        None,
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn apple_signs_its_client_secret_and_returns_by_form_post(db: PgPool) {
    let fake = FakeProvider::start().await;
    let apple = SignInConfig::Apple(AppleConfig {
        name: "Apple".into(),
        client_id: CLIENT_ID.into(),
        team_id: "TEAM123".into(),
        key_id: "KEY456".into(),
        private_key: KEY_PEM.into(),
        issuer: Some(fake.base.clone()),
    });
    let app = common::router(db.clone(), config_with([("apple", apple)], true));

    let started = start(&app, "apple").await;
    assert_eq!(started.params["response_mode"], "form_post");
    assert!(started.challenge().is_none(), "Apple doesn't take PKCE");
    // Apple sends `email_verified` as a string.
    let mut claims = fake.claims("apple-sub", "x@privaterelay.appleid.com", true, started.nonce());
    claims["email_verified"] = "true".into();
    fake.grant(
        "apple-code",
        Grant {
            id_token: fake.id_token(claims),
            github: None,
            challenge: None,
        },
    );

    let body = format!("state={}&code=apple-code&user=%7B%7D", started.state());
    let req = Request::builder()
        .method("POST")
        .uri("/v1/auth/sign-in/apple/callback")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let back = storefront_query(res.status(), res.headers());
    let session = complete(&app, &back["code"]).await;
    assert_eq!(session.json["user"]["email"], "x@privaterelay.appleid.com");

    // The client secret was a JWT signed with the Apple key, naming the team and client.
    let secret = fake.secrets.lock().unwrap().last().cloned().unwrap();
    let public = DecodingKey::from_jwk(&Jwk::from_encoding_key(&key(), Algorithm::ES256).unwrap()).unwrap();
    let mut validation = Validation::new(Algorithm::ES256);
    validation.set_audience(&["https://appleid.apple.com"]);
    let claims = jsonwebtoken::decode::<Value>(&secret, &public, &validation)
        .unwrap()
        .claims;
    assert_eq!(
        (claims["iss"].as_str(), claims["sub"].as_str()),
        (Some("TEAM123"), Some(CLIENT_ID))
    );
}

#[sqlx::test]
async fn github_uses_the_primary_verified_email(db: PgPool) {
    let fake = FakeProvider::start().await;
    let github = SignInConfig::Github(GithubConfig {
        name: "GitHub".into(),
        client_id: CLIENT_ID.into(),
        client_secret: CLIENT_SECRET.into(),
        web_base: Some(fake.base.clone()),
        api_base: Some(fake.base.clone()),
    });
    let app = common::router(db.clone(), config_with([("github", github)], false));
    admin_token(&app, &db).await;

    let sign_in = |emails: Value| {
        let (app, fake) = (app.clone(), fake.clone());
        async move {
            let started = start(&app, "github").await;
            assert_eq!(started.params["scope"], "user:email");
            let code = format!("gh-{}", uuid::Uuid::new_v4());
            fake.grant(
                &code,
                Grant {
                    id_token: String::new(),
                    github: Some((4242, emails)),
                    challenge: started.challenge(),
                },
            );
            callback(&app, "github", &format!("state={}&code={code}", started.state())).await
        }
    };

    // The admin's address is on the account but isn't the verified primary one.
    let back = sign_in(json!([
        {"email": "admin@shop.test", "primary": false, "verified": true},
        {"email": "me@users.test", "primary": true, "verified": false},
    ]))
    .await;
    assert_eq!(back.get("error").map(String::as_str), Some("email_not_verified"));

    let back = sign_in(json!([
        {"email": "other@users.test", "primary": false, "verified": true},
        {"email": "Admin@Shop.test", "primary": true, "verified": true},
    ]))
    .await;
    let session = complete(&app, &back["code"]).await;
    assert_eq!(session.json["user"]["role"], "admin");
    let subject = sqlx::query_scalar!("SELECT subject FROM user_identities WHERE provider = 'github'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(subject, "4242");
}
