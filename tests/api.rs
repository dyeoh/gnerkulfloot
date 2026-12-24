//! The public surface, as committed snapshots: `api/openapi.json` (the HTTP
//! API) and `api/config.json` (every config key, its type and default).
//! CI's `api-compat` job compares them with the base branch to catch
//! breaking changes (AGENTS.md, "The public surface and the semver gate"),
//! so they must match the code. After changing an endpoint, a request or
//! response type, or a config key, refresh them and commit the result:
//!
//! ```sh
//! just api-update   # UPDATE_API=1 cargo test --test api
//! ```

use std::path::PathBuf;

use gnerkulfloot::{config::Config, http};
use serde_json::Value;

fn path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("api").join(name)
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap() + "\n"
}

/// The spec as snapshotted. The version is left out: release-plz bumps it
/// in Cargo.toml without touching the snapshot, and it's not an API change.
fn openapi_snapshot() -> String {
    let mut spec = serde_json::to_value(http::openapi()).unwrap();
    spec["info"]["version"] = Value::String("(see Cargo.toml)".into());
    pretty(&spec)
}

fn check(name: &str, actual: &str) {
    let path = path(name);
    if std::env::var_os("UPDATE_API").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        committed == actual,
        "api/{name} doesn't match the code. Refresh it with `just api-update` \
         (UPDATE_API=1 cargo test --test api), review the diff, and commit it. \
         If it shows a breaking change, the pull request title needs a `!`."
    );
}

#[test]
fn openapi_snapshot_is_current() {
    check("openapi.json", &openapi_snapshot());
}

#[test]
fn config_snapshot_is_current() {
    check("config.json", &pretty(&Config::schema()));
}

/// Every key in the schema, with its schema, walking into `$defs`.
fn properties<'a>(schema: &'a Value, path: &str, out: &mut Vec<(String, &'a Value)>) {
    match schema {
        Value::Object(map) => {
            if let Some(Value::Object(props)) = map.get("properties") {
                for (name, prop) in props {
                    let key = format!("{path}.{name}");
                    out.push((key.clone(), prop));
                    properties(prop, &key, out);
                }
            }
            for (name, child) in map {
                if name != "properties" {
                    properties(child, &format!("{path}/{name}"), out);
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|i| properties(i, path, out)),
        _ => {}
    }
}

/// The schema is published, so no secret may have a default worth leaking:
/// secrets come from the deployment, never from the code.
#[test]
fn no_secret_has_a_default() {
    // Every key holding a credential, by name.
    const SECRETS: &[&str] = &[
        "url",
        "password",
        "client_secret",
        "secret_access_key",
        "private_key",
        "api_key",
        "webhook_salt",
        "token_key",
        "token",
    ];
    let schema = Config::schema();
    let mut keys = Vec::new();
    properties(&schema, "", &mut keys);
    let secret = |key: &str| SECRETS.contains(&key.rsplit('.').next().unwrap_or(key));
    let mut checked = 0;
    for (key, prop) in keys.iter().filter(|(k, _)| secret(k)) {
        checked += 1;
        let default = prop.get("default").unwrap_or(&Value::Null);
        assert!(
            default.is_null(),
            "{key} has a default ({default}); secrets must come from the deployment"
        );
    }
    assert!(
        checked >= SECRETS.len(),
        "only {checked} secret keys found; has the schema's shape changed?"
    );
}
