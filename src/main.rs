//! The gnerkulfloot binary: API server, migration runner and admin CLI in one.

use std::{
    io::{BufRead, Write},
    net::SocketAddr,
    path::PathBuf,
};

use anyhow::Context;
use clap::{Parser, Subcommand};
use gnerkulfloot::{
    app,
    auth::{Role, password, setup, users},
    config::{Config, LogFormat},
    db, http,
    shipping::{compare, suggest},
    state::AppState,
    worker,
};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(version, about = "Headless shop backend")]
struct Cli {
    /// TOML config file. Optional: everything can come from GNK__* env vars instead.
    #[arg(long, short, env = "GNK_CONFIG", default_value = "gnerkulfloot.toml", global = true)]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the HTTP API and background sweeps (the default when no command is given).
    Serve {
        /// Don't run background sweeps in this process (run `worker` separately).
        #[arg(long)]
        no_worker: bool,
    },
    /// Run only the background sweeps (expiring unpaid orders, cleanup), no HTTP.
    Worker,
    /// Apply pending database migrations and exit.
    Migrate,
    /// Print the first-time setup token (if setup hasn't been completed yet).
    SetupToken,
    /// Manage staff and admin accounts.
    #[command(subcommand)]
    Admin(AdminCommand),
    /// Shipping tools.
    #[command(subcommand)]
    Shipping(ShippingCommand),
    /// Print the OpenAPI document (JSON) the server serves at /openapi.json.
    /// Needs no config, database or network.
    Openapi,
}

#[derive(Subcommand)]
enum ShippingCommand {
    /// Print the flat rates next to EasyParcel's courier prices, from the
    /// ship-from address in the shipping settings. Needs EasyParcel connected.
    Compare {
        /// Weights in grams, comma-separated.
        #[arg(long, value_delimiter = ',', default_value = "300,1000,1500,3000,5000")]
        weights: Vec<i64>,
        /// Destinations as POSTCODE:State, e.g. 50450:Kuala Lumpur. Default: major towns, West and East.
        #[arg(long = "to", value_delimiter = ',')]
        places: Vec<String>,
    },
    /// Suggest box sizes to have made, from the products' sizes and past
    /// orders. Prints each size and how many sample baskets would use it.
    SuggestBoxes {
        /// How many sizes.
        #[arg(long, default_value_t = 3)]
        count: usize,
        /// Room added to each measurement of the box, in cm, so it isn't a
        /// squeeze. Wrapping around fragile things is already allowed for
        /// (`wrap_allowance_mm` in the shipping settings).
        #[arg(long, default_value_t = 1)]
        padding_cm: i32,
    },
}

#[derive(Subcommand)]
enum AdminCommand {
    /// Create an admin or staff account. Prompts for the password.
    Create {
        #[arg(long)]
        email: String,
        #[arg(long, value_enum, default_value_t = AccountRole::Admin)]
        role: AccountRole,
        /// Read the password from stdin instead of prompting (for scripts).
        #[arg(long)]
        password_stdin: bool,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum AccountRole {
    Admin,
    Staff,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Command::Serve { no_worker: false });
    // Describes the code, not a deployment: answered before any config is read.
    if matches!(command, Command::Openapi) {
        return print_openapi();
    }
    let config = Config::load(&cli.config).context("loading config")?;
    init_tracing(config.server.log_format);
    if config.shipping.adapters.is_some() {
        tracing::warn!(
            "shipping.adapters is no longer used: switch shipping methods on and off in the admin (/v1/admin/shipping/settings)"
        );
    }

    match command {
        Command::Serve { no_worker } => serve(config, !no_worker).await,
        Command::Openapi => print_openapi(),
        Command::Worker => {
            let pool = ready_pool(&config).await?;
            let state = AppState::new(pool, config).context("setting up adapters")?;
            tracing::info!("worker running");
            tokio::select! {
                () = worker::run(state) => Ok(()),
                () = shutdown_signal() => Ok(()),
            }
        }
        Command::Migrate => {
            let pool = db::connect(&config.database).await.context("connecting to database")?;
            db::migrate(&pool).await.context("running migrations")?;
            tracing::info!("migrations applied");
            Ok(())
        }
        Command::SetupToken => {
            let pool = ready_pool(&config).await?;
            match setup::token(&pool, &config.setup).await? {
                Some(token) => output(&format!("{token}\n"))?,
                None => output("setup already completed; create more accounts with `gnerkulfloot admin create`\n")?,
            }
            Ok(())
        }
        Command::Admin(AdminCommand::Create {
            email,
            role,
            password_stdin,
        }) => {
            let pool = ready_pool(&config).await?;
            create_account(&pool, &config, &email, role, password_stdin).await
        }
        Command::Shipping(ShippingCommand::Compare { weights, places }) => {
            let pool = ready_pool(&config).await?;
            let state = AppState::new(pool, config).context("setting up adapters")?;
            let easyparcel = state
                .easyparcel
                .as_ref()
                .context("EasyParcel isn't configured: add [shipping.easyparcel]")?;
            let places = if places.is_empty() {
                compare::default_places()
            } else {
                places
                    .iter()
                    .map(|p| {
                        let (postcode, state) = p.split_once(':').context("--to takes POSTCODE:State")?;
                        Ok(compare::Place {
                            label: state.trim().to_owned(),
                            postcode: postcode.trim().to_owned(),
                            state: state.trim().to_owned(),
                        })
                    })
                    .collect::<anyhow::Result<_>>()?
            };
            let rows = compare::compare(&state.db, easyparcel, &places, &weights).await?;
            output(&compare::render(&rows))?;
            Ok(())
        }
        Command::Shipping(ShippingCommand::SuggestBoxes { count, padding_cm }) => {
            anyhow::ensure!((1..=10).contains(&count), "--count must be between 1 and 10");
            anyhow::ensure!((0..=20).contains(&padding_cm), "--padding-cm must be between 0 and 20");
            let pool = ready_pool(&config).await?;
            let baskets = suggest::samples(&mut *pool.acquire().await?).await?;
            let found = tokio::task::spawn_blocking(move || suggest::suggest(&baskets, count, padding_cm * 10)).await?;
            output(&suggest::render(&found))?;
            Ok(())
        }
    }
}

/// Writes a command's answer for whoever ran it: a person, or a script
/// reading stdout (e.g. capturing the setup token). Logs go through
/// `tracing` instead.
fn output(text: &str) -> std::io::Result<()> {
    // `print!` would panic when the reader goes away (`… | head`); a reader
    // that has seen enough isn't an error, anything else is reported.
    match std::io::stdout().lock().write_all(text.as_bytes()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

/// Prints the OpenAPI document, as `/openapi.json` serves it.
fn print_openapi() -> anyhow::Result<()> {
    output(&format!("{}\n", serde_json::to_string_pretty(&http::openapi())?))?;
    Ok(())
}

/// Connects and applies migrations, for CLI commands that need the schema.
async fn ready_pool(config: &Config) -> anyhow::Result<sqlx::PgPool> {
    let pool = db::connect(&config.database).await.context("connecting to database")?;
    db::migrate(&pool).await.context("running migrations")?;
    Ok(pool)
}

async fn create_account(
    pool: &sqlx::PgPool,
    config: &Config,
    email: &str,
    role: AccountRole,
    password_stdin: bool,
) -> anyhow::Result<()> {
    let email = users::normalize_email(email)?;
    let pw = if password_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        let pw = rpassword::prompt_password("Password: ")?;
        anyhow::ensure!(
            pw == rpassword::prompt_password("Repeat password: ")?,
            "passwords don't match"
        );
        pw
    };
    password::validate(&pw, config.auth.min_password_length)?;
    let hash = password::hash(pw).await?;
    let role = match role {
        AccountRole::Admin => Role::Admin,
        AccountRole::Staff => Role::Staff,
    };
    let mut tx = pool.begin().await?;
    let user = users::create(&mut tx, &email, Some(&hash), role).await?;
    // Someone with server access has created an account, so web setup is no longer needed.
    setup::mark_complete(&mut tx).await?;
    tx.commit().await?;
    output(&format!("created {role:?} account {} ({})\n", user.email, user.id))?;
    Ok(())
}

async fn serve(config: Config, with_worker: bool) -> anyhow::Result<()> {
    let pool = db::connect(&config.database).await.context("connecting to database")?;
    if config.server.migrate_on_start {
        db::migrate(&pool).await.context("running migrations")?;
    }
    if let Some(token) = setup::token(&pool, &config.setup).await.context("preparing setup")? {
        tracing::warn!(
            setup_token = %token,
            "first-time setup pending: POST /v1/setup with this token, an email and a password to create the admin account"
        );
    }

    if config.auth.customer_accounts && config.auth.verify_email_url.is_none() {
        tracing::warn!(
            "auth.verify_email_url is not set: customers can't confirm their email, so guest orders won't join their accounts"
        );
    }
    let bind = config.server.bind;
    let state = AppState::new(pool, config).context("setting up adapters")?;
    if with_worker {
        // Sweeps are idempotent and each step commits atomically, so stopping
        // mid-pass on shutdown is safe.
        tokio::spawn(worker::run(state.clone()));
    }
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding {bind}"))?;
    tracing::info!(%bind, "listening");

    // Connect info gives the rate limiter the peer address.
    axum::serve(
        listener,
        app::router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("server error")
}

/// Resolves on Ctrl-C or SIGTERM (what Docker and systemd send), letting
/// in-flight requests finish before the process exits.
async fn shutdown_signal() {
    let ctrl_c = async { tokio::signal::ctrl_c().await.ok() };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => term.recv().await,
            // Still serving beats refusing to start; only Ctrl-C stops it gently.
            Err(e) => {
                tracing::error!(error = %e, "can't listen for SIGTERM; it will stop the server abruptly");
                std::future::pending().await
            }
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<Option<()>>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    tracing::info!("shutting down");
}

fn init_tracing(format: LogFormat) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,sqlx::postgres::notice=warn"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    match format {
        LogFormat::Json => builder.json().init(),
        LogFormat::Text => builder.init(),
    }
}
