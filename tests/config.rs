//! What config files mean, pinned: the config a deployment gets from its
//! defaults alone, and from a file that sets every key and adapter, both
//! compared with snapshots in `tests/fixtures/config/`.
//!
//! A change to a key's name, type or default shows up here as a changed
//! snapshot. When the change is intended, refresh them with:
//!
//! ```sh
//! UPDATE_CONFIG_SNAPSHOTS=1 cargo test --test config
//! ```

use std::path::{Path, PathBuf};

use gnerkulfloot::config::Config;

/// Every section and key, with a value unlike its default, and one of
/// each adapter that has settings. Values are made up: none are secrets.
const EVERY_KEY: &str = r#"
[server]
bind = "127.0.0.1:9000"
log_format = "json"
request_timeout_secs = 12
body_limit_bytes = 2048
json_body_limit_bytes = 1024
cors_origins = ["https://shop.example"]
migrate_on_start = false
trusted_proxies = ["10.0.0.0/8"]
api_docs = false
public_url = "https://api.example"

[database]
url = "postgres://user:not-a-secret@db/shop"
max_connections = 3

[shop]
name = "Kuih Shop"
default_currency = "MYR"

[auth]
session_ttl_hours = 48
min_password_length = 12
max_failed_logins = 3
lockout_minutes = 30
customer_accounts = true
verify_email_url = "https://shop.example/verify?token={token}"
verify_email_ttl_hours = 6

[auth.sign_in_with.google]
adapter = "oidc"
name = "Google"
issuer = "https://accounts.example"
client_id = "oidc-client"
client_secret = "oidc-secret"

[auth.sign_in_with.apple]
adapter = "apple"
name = "Apple ID"
client_id = "example.shop.web"
team_id = "TEAM"
key_id = "KEY"
private_key = "not-a-key"
issuer = "https://appleid.example"

[auth.sign_in_with.github]
adapter = "github"
name = "GitHub Login"
client_id = "gh-client"
client_secret = "gh-secret"
web_base = "https://github.example"
api_base = "https://api.github.example"

[setup]
token = "setup-token"

[rate_limit]
enabled = false
global = { per_minute = 1, burst = 2 }
auth = { per_minute = 3, burst = 4 }
orders = { per_minute = 5, burst = 6 }
quotes = { per_minute = 7, burst = 8 }

[storage]
adapter = "s3"
bucket = "media"
region = "auto"
endpoint = "https://s3.example"
access_key_id = "key-id"
secret_access_key = "key-secret"
public_base_url = "https://cdn.example"
allow_http = true

[checkout]
payment_window_minutes = 30
max_lines = 10
max_quantity = 9
max_unpaid_per_client = 2

[tax]
prices_include_tax = true
default_rate_bp = 600
default_name = "SST"
rounding = "half_even"

[shipping]
adapters = ["flat_rate"]

[shipping.easyparcel]
client_id = "ep-client"
client_secret = "ep-secret"
token_key = "not-a-key"
quote_timeout_secs = 2
api_base = "https://easyparcel.example"

[payments]
adapter = "hitpay"
api_key = "hp-key"
webhook_salt = "hp-salt"
sandbox = true
payment_methods = ["duitnow"]
return_url = "https://shop.example/orders/{order_id}"
api_base = "https://hitpay.example"

[mail.transactional]
adapter = "smtp"
host = "smtp.example"
port = 465
username = "mailer"
password = "mail-password"
security = "tls"
from = "Shop <shop@example.com>"
reply_to = "help@example.com"
timeout_secs = 9
"#;

/// Only what has no default.
const DEFAULTS_ONLY: &str = r#"
[database]
url = "postgres://localhost/shop"
"#;

/// The local-storage and log-mail adapters with every key set.
const OTHER_ADAPTERS: &str = r#"
[database]
url = "postgres://localhost/shop"

[storage]
adapter = "local"
path = "/srv/media"
public_base_url = "https://api.example/media"

[mail.transactional]
adapter = "log"
from = "Test <test@example.com>"
"#;

/// Loads `toml` the way the server does, with no `GNK__` variables set,
/// and shows the result as JSON.
#[expect(
    clippy::result_large_err,
    reason = "figment::Jail's closure signature is fixed by the crate"
)]
fn loaded(toml: &str) -> String {
    let mut json = String::new();
    figment::Jail::expect_with(|jail| {
        // The developer's own GNK__ variables would leak into the result;
        // the jail puts them back afterwards.
        jail.clear_env();
        jail.create_file("config.toml", toml)?;
        let config = Config::load(Path::new("config.toml")).map_err(|e| e.to_string())?;
        json = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())? + "\n";
        Ok(())
    });
    json
}

fn check(name: &str, toml: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/config/{name}.json"));
    let actual = loaded(toml);
    if std::env::var_os("UPDATE_CONFIG_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        actual == expected,
        "{name}: the loaded config no longer matches {}. If that's intended, run\n\n    \
         UPDATE_CONFIG_SNAPSHOTS=1 cargo test --test config\n\nand review the diff.",
        path.display()
    );
}

#[test]
fn defaults_are_unchanged() {
    check("defaults", DEFAULTS_ONLY);
}

#[test]
fn every_key_is_read_as_before() {
    check("every_key", EVERY_KEY);
}

#[test]
fn local_storage_and_log_mail_are_read_as_before() {
    check("other_adapters", OTHER_ADAPTERS);
}
