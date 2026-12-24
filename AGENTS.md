# Working on gnerkulfloot

This guide is for anyone changing the code, human or AI agent. It explains *why* the
system is shaped the way it is, how we name things, which patterns we stick to,
and how we write docs. If you're only trying to *run* the shop, read
[README.md](README.md) instead.

Short version: **keep it simple, keep Postgres in charge, put every external
service behind a trait, and never use floats for money.**

---

## 1. Design considerations

### Keep it simple (one crate, one binary)
gnerkulfloot is one Cargo crate that builds one binary. The binary is the API server,
the background worker, the migration runner and the admin CLI. No microservices,
no workspace, no message broker. When something feels like it needs a new
service, it probably needs a new module.

### Postgres is the source of truth
Every fact the shop depends on lives in Postgres: stock, orders, payments,
sessions, jobs. Each app instance is stateless and disposable, so you can run one
or ten behind a load balancer and they all agree.

**Redis is optional and never what guarantees correctness.** When configured, it
does three things:

1. shares rate-limit counters between instances,
2. hands out distributed locks so only one instance runs singleton jobs (the
   payment reconciliation, the campaign sender),
3. optionally sheds excess traffic for a "hot" SKU during a flash sale before it
   reaches the database.

If Redis disappears, the shop still sells correctly. It just rate-limits per
instance instead of globally.

### Inventory: how we never sell the last item twice
Stock is reserved inside the order-creation transaction with one conditional
update:

```sql
UPDATE skus SET stock_available = stock_available - $qty
WHERE id = $sku AND stock_available >= $qty
RETURNING stock_available;
```

Postgres row locking makes this atomic. If two requests race for the last unit,
one updates a row and the other updates zero rows and gets "out of stock". This
holds no matter how many app instances are running. With multiple lines in an
order, we update SKUs in ascending id order so two orders can't deadlock each
other.

An order waiting for payment holds its stock until `expires_at`. So that
nobody can hold a product's stock with orders they never pay for, a variant
can cap how many one order takes (`max_per_order`), and one client may only
have `checkout.max_unpaid_per_client` unpaid orders at once. Clients are told
apart by `orders.client_hash`, a SHA-256 of their rate-limit bucket: never
store the address itself. A background job
releases expired reservations. A payment that confirms *after* expiry is flagged
for an admin to review, never silently accepted.

### Adapters behind traits
Anything that talks to an outside vendor sits behind an **adapter trait**. The
trait is our vendor-neutral contract. Each implementation is an adapter for one
vendor or method.

We say *adapter*, not *provider*, on purpose: the "provider" is the vendor itself
(Touch 'n Go, EasyParcel, Cloudflare). The adapter is our code that speaks to it.
Keeping the words separate keeps the code vendor-agnostic in spirit as well as
in structure.

| Concern              | Trait                 | Adapters                                   |
|----------------------|-----------------------|--------------------------------------------|
| Payments             | `PaymentAdapter`      | `Hitpay` (more gateways, or TnG direct, later) |
| Shipping             | `ShippingAdapter`     | `FlatRate`, `EasyParcel`, `Pickup` (collected from the shop) |
| Mail                 | `MailAdapter`         | `Smtp`, `Log` (dev/tests)                  |
| Sign-in              | `SignInAdapter`       | `Oidc` (any OpenID Connect issuer; Apple is `Oidc` with a signed client secret), `Github` |

Two deliberate exceptions:

- **Image storage** uses the `object_store` crate directly. It's already a
  vendor-neutral abstraction over S3, R2, DO Spaces, MinIO and local disk, so
  wrapping it again would add nothing.
- **Infrastructure mechanisms** (`RateLimiter`, `DistLock`) aren't vendor
  integrations, so they keep plain role names. Their implementations are
  `MemoryRateLimiter`/`RedisRateLimiter` and `RedisLock`/`PgAdvisoryLock`.

Config picks the adapter with an `adapter` key, e.g. `[storage] adapter = "s3"`.
Shipping is the exception, because several adapters are active at once
(checkout merges their options) and the shop owner chooses which: config only
makes an adapter available (e.g. `[shipping.easyparcel]` with its credentials),
and the `methods` shipping setting, switched in the admin, says which ones
checkout asks.
**To add an adapter:**

1. write a struct implementing the trait, in its own file next to the trait;
2. add a variant to that section's config enum in `src/config/<section>.rs`;
3. construct it in the factory function next to that enum;
4. document its config keys in the README adapter table.

Nothing else in the codebase should need to know it exists.

### Money is currency-agnostic
All money is `Money { amount: i64, currency: Currency }`, where `amount` is in the
currency's *minor units* (sen, cents, or whole yen, since JPY has none). The
currency carries its own exponent, so rounding is always correct for that
currency.

- There are no floats anywhere money is involved.
- Adding two amounts in different currencies returns an error. It never
  silently converts.
- Every money column is stored as a pair: `<name>_amount BIGINT` and
  `<name>_currency CHAR(3)`. The exception is a table whose amounts must all
  share one currency, like `orders`: it has a single `currency` column, so a
  mismatch can't even be written down.
- A SKU has one price per currency (`sku_prices`). There's no automatic FX.
- An order is in exactly one currency, and every line, fee, tax and payment
  on it uses that currency.
- Adapters say which currencies they support, and checkout only offers
  compatible ones.

### Payments and how confirmation works
Online payments go through a payment gateway behind `PaymentAdapter`. The first
is **HitPay**: its hosted checkout offers DuitNow QR (payable from Touch 'n Go
and any Malaysian banking app), cards and more, and it tells us about payments
by signed webhook. We chose a gateway because a plain merchant QR has no API
that says "this money arrived"; only the acquirer or a licensed gateway can.

An order is marked paid by exactly two things:

1. **The provider's API.** A webhook is only a signed hint that something
   changed. We check its signature, then ask the provider's API for the
   payment's real state and act on that. We never act on the webhook body:
   HitPay's payload shapes vary, and a body can't be trusted just because its
   signature is right. A reconciliation sweep asks the API again for payments
   still pending after two minutes, in case a webhook was lost.
2. **A staff member**, for money taken outside the shop (cash, bank transfer),
   via `POST /v1/admin/orders/{id}/mark-paid`.

The shopper being redirected back from the checkout page proves nothing and
never changes an order.

When money arrives for an order that can't simply be marked paid, we don't
guess: a lapsed (expired or cancelled) order tries to hold its stock again and
is paid if it can, and anything else (stock sold out meanwhile, wrong amount,
paid twice) sets `orders.review_reason` for a person to resolve. Applying a
provider's verdict is idempotent: a payment leaves `pending` only once.

**We never scrape for payment status.** Parsing notification emails, forwarding
phone notifications, or screen-scraping apps are all off the table. They break
silently when the wording changes, and they're easy to spoof. A payment is
confirmed by a person or by an authenticated API, nothing else.

### Shipping bookings and tracking
Booking a parcel with EasyParcel charges the shop's wallet, so it follows the
same rules as payments:

- **Only when staff ask**, never as a job. A `booking` row is written for each
  parcel before the carrier is called, and a partial unique index allows one
  live shipment per parcel, so a double click or two people at once can't pay
  twice. An order is sent once every one of its parcels is booked.
- **A lost answer is resolved by asking**, never by booking again: the row stays
  `booking` until the sweep finds the shipment at the carrier (by the
  shipment id sent as its reference) or gives up after half an hour. It only
  gives up in a pass that read every recent shipment: marking a booking
  failed lets staff pay for the parcel again, so "not found" has to be proven.
- **A cancellation is learned from tracking too.** The carrier is called
  before our row changes, so a lost answer leaves a refunded shipment
  `booked`; the sweep cancels it when the carrier reports it cancelled.
- **Webhooks are hints.** EasyParcel doesn't sign them, so one only brings the
  shipment's next check forward; tracking is recorded from the carrier's API.

### Packing orders into parcels
Couriers charge each parcel by the greater of its weight and its volumetric
weight (L × W × H in cm ÷ 5000), plus a fee per parcel. So the cheapest way to
send an order isn't always one parcel, or the smallest box.

- Each product says how it travels (`packing`: `satchel`, `pre_boxed`,
  `requires_box`); each variant how big it is as sold. Staff keep a list of
  the flyers and boxes the shop has (`packagings`).
- `shipping::packing` is pure: items and packagings in, a few candidate
  **plans** out (flyers and boxes kept apart, flyers taking what they can,
  everything in boxes…). Every plan puts every item in exactly one parcel. We
  don't guess which is cheapest: the carrier's prices decide. EasyParcel
  prices every distinct parcel in one request and offers each service at its
  cheapest plan. Adapters that don't price parcels get `best_guess`.
- The chosen option's parcels become the order's (`order_parcels`), and each
  parcel is booked on its own. Packing is CPU work, so checkout runs it in
  `spawn_blocking`, at most one quote per core at a time (`PACKING` in
  `checkout::quote`): anyone can ask for a quote. The 3D packer's time grows
  steeply with the number of items, so past `GROUP_OVER` units each SKU is
  stacked in a grid into full containers first (`fill_many`), and only the
  stragglers go through the packer, `PACK_BATCH` at a time and trying one
  order. `no_basket_is_slow_to_pack` guards the worst case; keep it passing. Never invent a parcel the shop
  doesn't have: every parcel is a real flyer or box, or an item in its own.
- Containers never exceed the shop's `max_parcel_weight_g`: couriers refuse
  heavier parcels.
- Fragile items are measured bare and packed with `wrap_allowance_mm` on every
  side (`packing::wrap`). Anything that builds items to pack (checkout,
  `suggest-boxes`) wraps them first, so they agree on what fits.
- A flyer is tried at a few thicknesses, as a box that loses that much off its
  length and width, and it's measured by what's in it. A box is measured from
  outside.
- `shipping::packing::fit` is the only code that knows the `binpack-3d`
  crate. That crate drops an item that doesn't fit the way it's handed in
  before trying to turn it, so `fit` turns each item to match the container
  first. Keep packing deterministic: the same basket must give the same plans
  at quote time and when the order is placed.

### Tax
Tax is resolved in order:

1. the payment provider, if it calculates tax;
2. the most specific matching rule in `tax_rules` (country → state → postcode
   prefix);
3. the configured flat default rate.

Tax is calculated per line in minor units and snapshotted onto the order, so
editing a rule later never changes past orders.

### Security posture
- Passwords are hashed with **argon2id**.
- Session tokens are random and opaque. Only their SHA-256 is stored, so a
  database leak doesn't leak live sessions.
- The client IP is taken from `X-Forwarded-For` **only** when the request comes
  from a configured trusted proxy. Otherwise anyone could spoof their IP to dodge
  rate limits.
- Rate limits are tiered: tight on login, setup and order creation, looser
  elsewhere.
- Webhooks are signature-verified and de-duplicated by event id. Unsubscribe
  links are signed.
- First-time setup uses a one-time token and switches itself off permanently once
  an admin exists.
- "Sign in with …" (`auth::sign_in`) uses `state` (single-use, hashed in the
  database), PKCE and a `nonce`. ID tokens are checked for signature (asymmetric
  algorithms only), issuer, audience, expiry and nonce. The browser only ever
  carries a one-time, two-minute `code` back to the storefront, never a session
  token. `return_to` must be on an origin in `server.cors_origins`, so sign-ins
  can't be bounced to other sites. A provider login is linked to an existing
  account by email **only** when the provider says the email is verified.
- Customer accounts are off by default (`auth.customer_accounts`): customers
  can't register, log in or use old sessions until a shop turns them on.
- Guest orders join an account by email **only** once that email is verified:
  by a confirmation link (`auth::verify`, hashed single-use token with an
  expiry) or by a provider that says it's verified. Registering with a
  password proves nothing about the address.

---

## 2. Naming conventions

**Rust code**
- Standard Rust casing: `snake_case` functions and modules, `PascalCase` types,
  `SCREAMING_SNAKE_CASE` constants.
- Modules are named after domain nouns: `catalog`, `checkout`, `payments`,
  `shipping`, `mail`.
- Vendor-facing traits are `<Concern>Adapter`: `PaymentAdapter`,
  `ShippingAdapter`, `MailAdapter`. Use "provider" only for the vendor itself,
  never for our types.
- Adapter structs are named after the vendor or method, with no suffix, and live
  in the concern's module: `payments::Hitpay`, `shipping::EasyParcel`,
  `mail::Smtp`.
- HTTP handlers are `verb_noun`: `create_order`, `list_products`, `mark_order_paid`.
- Error enum variants are `PascalCase` nouns describing what went wrong:
  `OutOfStock`, `CurrencyMismatch`, `NotFound`.

**Database**
- Tables are plural `snake_case`: `orders`, `order_lines`, `sku_prices`.
- Primary keys are `id UUID`. Foreign keys are `<singular>_id`, e.g. `order_id`.
- Money is a column pair: `total_amount BIGINT`, `total_currency CHAR(3)`, or
  `<name>_amount` columns sharing one `currency` column when they must match.
- Timestamps are `<event>_at TIMESTAMPTZ`: `created_at`, `paid_at`, `expires_at`.
- Status columns use Postgres text with a `CHECK` constraint, mirrored by a Rust
  enum.
- Migrations live in `migrations/` as `YYYYMMDDHHMM_short_description.sql`. Never
  edit a migration that has been released; add a new one.

**Config**
- Keys are `snake_case`, grouped by section: `[storage]`, `[mail.marketing]`.
- Every section that selects an adapter has an `adapter` key.
- Any key can be overridden by an env var: `GNK__SECTION__KEY` (double
  underscores).

**HTTP**
- Paths are plural nouns under a version: `/v1/products/{slug}`.
- Admin routes live under `/v1/admin/...`.
- JSON fields are `snake_case`.

---

## 3. Patterns

**Request flow: handler → service → query.**
Handlers parse input, check auth, call a service function and shape the response.
Business rules live in service functions, which take a `&mut PgConnection` or a
transaction, so tests can call them without HTTP.

- A service that calls an adapter over the network (a payment provider, a
  shipping quote) takes `&PgPool` instead and opens its own transactions
  around the call, never across it. A transaction held open during an HTTP
  call holds its row locks for as long as the provider takes to answer.
- Services take the config sections and adapters they use (`&TaxConfig`,
  `Option<&dyn PaymentAdapter>`, `checkout::Pricing`), never `AppState`.
  `AppState` (`state.rs`) belongs to handlers, the worker and `main`.

**SQL.**
- Use `sqlx::query!` / `query_as!` by default. They're checked against the real
  schema at compile time. After changing a query, run `cargo sqlx prepare` and
  commit `.sqlx/`, so builds (including Docker) don't need a database.
- Use `sqlx::QueryBuilder` only for genuinely dynamic queries (filters, sorting,
  admin search). Always `push_bind` values. **Never** format user input into SQL.

**Transactions.** One use-case = one transaction. Create order, reserve stock and
record idempotency key all commit together or not at all.

**Background work goes through the `jobs` table**, not `tokio::spawn`. A spawned
task dies with its instance; a job row survives restarts and is picked up by
whichever instance is free (`FOR UPDATE SKIP LOCKED`).

- **Queue jobs inside the transaction that causes them**
  (`jobs::enqueue(&mut tx, &Job::…)`). The job then exists exactly when the
  change does: no email for an order that rolled back, no lost email when the
  process dies right after commit.
- **Add a job** by adding a `Job` variant (its fields are stored as JSON, so
  keep them backward compatible with jobs already queued), a `dedupe_key` if it
  must only happen once, and a match arm in `jobs::run`.
- **Jobs run at least once.** A worker that dies after doing the work but before
  recording it means the job runs again. Make jobs harmless to repeat (an
  occasional duplicate email is fine). Anything that moves money must not be a
  job.
- **Order is per worker, not global.** One worker runs due jobs in queue
  order, but two workers can each claim a job at the same instant. Don't rely on
  strict ordering between jobs.
- **A worker claims one job at a time**, never a batch. A claim is a lease
  (`locked_until`) that starts at once, so a job claimed ahead of its turn can
  outlive its lease while it waits behind slow ones, be claimed by another
  worker, and run twice.

Two things deliberately don't use the queue:

- **Periodic sweeps** in `worker.rs` (expiring unpaid orders, purging old
  sessions and idempotency keys). They're idempotent, each step commits
  atomically, and they claim rows with `SKIP LOCKED`, so running them on every
  instance is safe and losing a pass to a restart costs nothing.
- **Housekeeping of in-memory state** that dies with the process anyway, like
  the in-memory rate limiter's sweep of idle clients.

**Auth in handlers.** Take an extractor argument: `CurrentUser`, `StaffUser` or
`AdminUser` (in `auth::extract`). Don't check roles by hand inside handlers.
Endpoints that accept passwords or tokens go in a `credential_routes()` router,
so they get the strict `auth` rate-limit tier.

**Errors.** Each module has a `thiserror` enum. `AppError` in `error.rs` converts
everything into RFC 7807 `application/problem+json` responses, in one place. Don't
build error responses by hand in handlers. Never leak internal error text to
clients. Log it, and return a generic message with the request id.

- When a client needs to act on *which* thing failed, use `AppError::Rejected`
  with a stable `code` and the details as extra members, e.g.
  `{"code": "out_of_stock", "sku_id": "…", "available": 0}`. Storefronts branch
  on `code`, never on the `detail` text.
- Simple admin-managed reference data (shipping zones and rates, tax rules)
  shares `error::DataError` instead of each growing an identical enum.

**Prices come from the server.** Clients send ids, quantities and choices
(SKU, shipping option, address), never amounts. Placing an order re-runs the
quote server-side, and any price-like fields in a request are ignored.

**Stock.** Change `stock_available` only with relative, conditional updates
(`SET stock_available = stock_available + $delta WHERE … AND stock_available + $delta >= 0`).
Never write an absolute number: the column already has reserved units taken off,
so overwriting it releases reservations and oversells.

**Partial updates (PATCH).** Use `COALESCE($n, column)` for "leave alone if
missing". For fields where `null` means "clear it", deserialize with
`catalog::double_option` and update with `CASE WHEN $set THEN $value ELSE column END`.

**Money.** Construct and combine amounts only through `Money`. If you're writing
`amount * rate / 100` by hand, use the helper on `Money` instead.

**Idempotency.** Endpoints that create something costly (orders, payments)
accept an `Idempotency-Key` header and replay the original response for repeats.

**Tests.**
- Every adapter trait has a test double (the `Log` mail adapter, the in-memory limiter, etc.).
- Every new endpoint gets a `#[sqlx::test]` integration test, which gives each
  test its own fresh database.
- Concurrency-sensitive code (stock, payments) gets a test that hammers it in
  parallel.

**API docs.** The OpenAPI spec at `/openapi.json` (rendered at `/docs`) is
generated from the code, so it stays accurate for frontend developers only if
every endpoint is annotated.

- Register routes with `.routes(routes!(handler))` on the module's
  `OpenApiRouter`, never `.route()`, which adds a route the spec never hears
  about. A unit test in `http/mod.rs` fails on `.route(`.
- Give each handler `#[utoipa::path(...)]` with a `tag`, a `security` entry if
  it needs a login, and every response it can return. Its `///` doc's first
  line becomes the summary (keep it short, e.g. `/// Place an order`), and the
  paragraphs after a blank `///` become the description.
- Use the shared responses in `http::docs` (`BadRequest`, `Unauthorized`,
  `Forbidden`, `NotFound`, `RateLimited`) for generic errors. Write a `Rejected`
  error out in full (`body = Problem`, its status, and its `code` in the
  description), because storefronts branch on that code.
- Derive `utoipa::ToSchema` on request and response types and `IntoParams` on
  query structs. Types utoipa can't see through need a hint:
  `#[schema(value_type = String)]` for `Currency`, `value_type = Object` for
  `serde_json::Value`, and `#[param(inline)]` for an enum used in a query.
- Admin handlers that share a function name with a storefront handler need an
  `operation_id = "admin_…"`: ids must be unique.
- Adding or removing an endpoint means updating `OPERATIONS` in
  `tests/openapi.rs` in the same commit.

---

## 4. Doc style

- **`//!` at the top of every module**: two or three sentences on what the module
  is for and how it fits in.
- **`///` on every public item**: what it does and *why it exists*, not a narration
  of the code. Add `# Errors` when the failure cases aren't obvious from the
  types, and an `# Examples` block for small public helpers like `Money`.
- **Lint exceptions say why.** Fix what a lint finds rather than silencing
  it. When the code is right as it is, mark that one spot with
  `#[expect(clippy::lint, reason = "…")]`, so the exception is explained and
  fails once it's no longer needed. `#[allow]` (with a `reason`) is only for
  code where the lint may or may not fire, like helpers shared by test files.
- **Inline comments explain intent and invariants**, the things the code can't say
  by itself. Good: `// Lock SKUs in id order so concurrent orders can't deadlock.`
  Bad: `// loop over lines`.
- Write plainly. Short sentences, no marketing, no "simply" or "just".
- **Docs change with the code.** If a change affects behaviour, config or
  deployment, update README.md in the same commit. If it changes a design decision
  or convention, update this file.

---

## 5. Commits

Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/),
the format [commitizen](https://commitizen.github.io/cz-cli/) produces. The repo's
`.czrc` points commitizen at `cz-conventional-changelog`, so running `git cz`
walks you through it. Writing the message by hand is fine too:

```
<type>(<scope>): <summary>

<body: what changed and why, wrapped at 72 columns>

<footer: BREAKING CHANGE: …, Closes #12>
```

- **type**: what kind of change it is.

  | type | use for |
  |---|---|
  | `feat` | a new capability for users of the API |
  | `fix` | a bug fix |
  | `docs` | documentation only |
  | `refactor` | restructuring with no behaviour change |
  | `perf` | faster or leaner, same behaviour |
  | `test` | adding or fixing tests only |
  | `build` | dependencies, Cargo, Dockerfile |
  | `ci` | CI pipelines |
  | `chore` | anything else that doesn't touch the shipped code |

- **scope**: optional. Use the module or area: `auth`, `ratelimit`, `money`,
  `payments`, `catalog`, `checkout`, `deploy`, `db`.
- **summary**: imperative, lowercase, no full stop, under ~70 characters.
  Write `add session lockout`, not `Added session lockout.`
- **body**: explains *why*, and anything a reviewer would otherwise have to ask.
- **Breaking changes** to the API, config keys or database get a `!` after the
  type/scope (`feat(auth)!: …`) and a `BREAKING CHANGE:` footer saying what to do.
- **One logical change per commit**, and every commit should build and pass
  tests.

### Versioning and releases
The version in `Cargo.toml` follows [semver](https://semver.org) and is bumped
by [release-plz](https://release-plz.dev) from commit types. **Don't edit the
version or `CHANGELOG.md` by hand.**

1. Every push to `main` updates an open `chore: release vX.Y.Z` PR with the
   next version, `Cargo.lock` and changelog entries since the last `vX.Y.Z` tag.
2. Merging that PR tags `vX.Y.Z`, creates a GitHub Release and pushes
   `ghcr.io/dyeoh/gnerkulfloot:X.Y.Z` (plus `X.Y` and `latest`).

How a commit moves the version:

| commit | while on 0.x | from 1.0 |
|---|---|---|
| `fix`, `perf` | patch | patch |
| `feat` | patch | minor |
| `!` / `BREAKING CHANGE:` | minor | major |
| anything else | no release | no release |

This is why commit types matter: a `feat` written as `chore` never ships in a
release, and a breaking change without `!` gets a version that lies about it.
CI lints every commit on a pull request, and the pull request's title,
against Conventional Commits (`.commitlintrc.json`). The title matters most:
`main` only takes squash merges, and a squash merge's commit message is the
title. Config lives in `release-plz.toml`, workflows in `.github/workflows/`.

## 6. Before you commit

Once per clone, turn on the git hooks (needs [just](https://just.systems)):

```sh
just setup   # hooks in .githooks/, and pull/merge refuse to make merge commits
```

Before pushing, run what CI runs:

```sh
just check   # fmt, clippy, migrate, sqlx prepare --check, test, cargo deny
```

`just check` migrates the database `DATABASE_URL` points at, as CI does, so
point it at a scratch database. CI (`.github/workflows/ci.yml`) runs the same
checks on every pull request and on `main`, against a fresh Postgres.

The `commit-msg` hook runs commitlint through `npx` (pinned in
`scripts/commitlint.sh`), so it needs Node.js but no global install. Don't
skip hooks with `--no-verify`: CI runs the same checks and will refuse the
pull request anyway.

### Rules and what enforces them

| Rule | Enforced by | Configured in |
|---|---|---|
| Code is formatted | `cargo fmt --check` (CI `check`, `just check`) | `rustfmt.toml` |
| No clippy warnings | `cargo clippy --all-targets -- -D warnings` (CI `check`, `just check`) | `.github/workflows/ci.yml`, `justfile` |
| Lint standard: pedantic clippy; no `unwrap`/`expect`/`panic!`/`todo!` outside tests; no `print!`/`dbg!` (log with `tracing`); no `unsafe` | clippy and rustc, via the line above | `Cargo.toml` `[lints]`, `clippy.toml` |
| Every public item has rustdoc, and functions returning `Result` have an `# Errors` section (`# Panics` where they can) | rustc `missing_docs`, clippy `missing_errors_doc`/`missing_panics_doc`, via clippy above | `Cargo.toml` `[lints]` |
| Every lint exception says why: `#[expect(lint, reason = "…")]`, `#[allow]` only where `expect` can't work | clippy `allow_attributes_without_reason` (deny), `allow_attributes` | `Cargo.toml` `[lints]` |
| `.sqlx/` matches the queries | `cargo sqlx prepare --check` (CI `check`, `just check`) | `.sqlx/` |
| Tests pass | `cargo test` (CI `check`, `just check`) | `tests/`, `#[cfg(test)]` |
| No known-vulnerable or unmaintained crates, allowed licences only, crates.io only | `cargo deny check` (CI `deny`, `just check`) | `deny.toml` |
| Commit messages are Conventional Commits | `commit-msg` hook; CI `commitlint` | `.commitlintrc.json`, `scripts/commitlint.sh` |
| PR titles are Conventional Commits (they become the commit on `main`) | CI `commitlint` | `.github/workflows/commitlint.yml` |
| No merge commits; history stays linear | `pre-push` hook; `pull.ff`/`merge.ff=only` from `just setup`; GitHub ruleset (linear history, squash merges) | `.githooks/pre-push`, `justfile`, GitHub settings |
| `main` changes only by pull request, after `check` and `commitlint` pass | `pre-push` hook; GitHub ruleset (PR required, required checks) | `.githooks/pre-push`, GitHub settings |
| Version and `CHANGELOG.md` come from commits | release-plz | `release-plz.toml`, `.github/workflows/release.yml` |
