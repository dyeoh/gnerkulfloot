<p align="center">
  <img src="docs/logo.png" alt="gnerkulfloot" width="320">
</p>

A headless shop backend written in Rust. It's an HTTP/JSON API with no built-in
storefront. You bring the frontend (website, app, anything that can make HTTP
requests), and gnerkulfloot handles products, stock, orders, payments, shipping,
tax and email.

It's built to be small and boring to run:

- one binary, backed by one Postgres database;
- deploys as a container on a DigitalOcean droplet, or as a systemd service on
  any Linux box;
- scales out by running more copies behind a load balancer. Redis is optional
  and only needed once you run several copies.

Anything vendor-specific (payments, shipping, email, image storage) plugs in
through an **adapter** you choose in config, so you're never locked into one
company.

> **Status: early.** The foundation is in place: config, database, migrations,
> health checks, logging, money handling, Docker. Shop features are being built
> in the order below. This README only documents what actually works; upcoming
> sections are marked *planned*.

| Area | Status |
|------|--------|
| Server, config, database, migrations, health checks, Docker | ✅ working |
| Multi-currency money type | ✅ working |
| Admin first-time setup, logins, staff accounts, rate limiting | ✅ working |
| Sign in with Google, Apple, GitHub or any OpenID Connect provider; optional customer accounts | ✅ working |
| Products, variants, per-currency prices, stock, categories, search | ✅ working |
| Images (S3 / R2 / DO Spaces / local disk), resized to WebP | ✅ working |
| Checkout, orders, stock holds, tax rules, flat-rate shipping | ✅ working |
| Online payments via HitPay (DuitNow QR, Touch 'n Go, cards), staff mark-paid | ✅ working |
| Order emails ("order received", "payment received") over any SMTP server | ✅ working |
| Marketing campaigns | planned |
| EasyParcel shipping, Redis (shared rate limits) | planned |
| systemd unit, Caddy/nginx load balancer configs | planned |

---

## Quickstart

You need Docker.

```sh
docker compose up -d --build
curl localhost:8080/readyz      # → ready
```

This starts the API on port 8080 and a Postgres database whose data is kept in
a Docker volume. Database migrations run automatically on startup.

Then create your admin account; see [First-time setup](#first-time-setup).

To stop it: `docker compose down`. Add `-v` to delete the database too.

## Configuration

Settings come from two places, and the later one wins:

1. a TOML file, `gnerkulfloot.toml` by default (pick another with `--config` or
   the `GNK_CONFIG` env var). It's optional.
2. environment variables named `GNK__<SECTION>__<KEY>` (note the **double**
   underscores).

So `bind` in the `[server]` section can be set either way:

```toml
[server]
bind = "0.0.0.0:8080"
```
```sh
GNK__SERVER__BIND=0.0.0.0:8080
```

Copy [`gnerkulfloot.example.toml`](gnerkulfloot.example.toml) to get started.
Every key is listed there with a comment. The ones you're most likely to change:

| Key | Default | What it does |
|-----|---------|--------------|
| `database.url` | *(required)* | Postgres connection string. |
| `shop.default_currency` | `USD` | Currency used when a request doesn't name one. Any ISO 4217 code (`MYR`, `SGD`, `JPY`…). |
| `server.cors_origins` | `[]` | Origins of your storefront, e.g. `["https://shop.example.com"]`. Browsers can't call the API from other origins. |
| `server.log_format` | `text` | `json` in production, so log tools can parse it. |
| `server.migrate_on_start` | `true` | Turn off if you'd rather run `gnerkulfloot migrate` yourself during deploys. |
| `server.trusted_proxies` | `[]` | CIDRs of your load balancer/reverse proxy. **Set this when running behind one**, or every visitor looks like the proxy and shares one rate limit. |
| `server.public_url` | *(unset)* | Where browsers reach this API, e.g. `https://api.example.com`. Needed for [sign-in with Google/Apple/GitHub](#sign-in-with-google-apple-or-github). |
| `server.body_limit_bytes`, `server.json_body_limit_bytes` | 10 MiB, 64 KiB | The biggest image upload, and the biggest of any other request body. Bigger requests get 413. |
| `server.api_docs` | `true` | Serve the OpenAPI spec at `/openapi.json` and an interactive API reference at `/docs`. |
| `rate_limit.global`, `rate_limit.auth` | 300/min, 10/min | Requests allowed per client IP. `auth` covers login, register, setup, starting a sign-in and confirming or resending an email link. |
| `auth.max_failed_logins`, `auth.lockout_minutes` | 5, 15 | Wrong passwords in a row before an account is locked, and for how long. |
| `auth.session_ttl_hours` | 720 | How long a login lasts (30 days). |
| `auth.customer_accounts` | `false` | Let shoppers register and log in. Off means guest checkout only; see [Customer accounts](#customer-accounts). |
| `auth.verify_email_url` | *(unset)* | Your storefront's page for confirming an email, with `{token}` in it, e.g. `https://shop.example.com/account/verify/?token={token}`. See [Confirming emails](#confirming-emails). |
| `auth.verify_email_ttl_hours` | 24 | How long a confirmation link works. |
| `rate_limit.orders` | 10/min | Orders one IP can place. Each order holds stock, so this stops a script tying it all up. |
| `rate_limit.quotes` | 60/min, burst 20 | Basket quotes one IP can ask for. Packing a basket into parcels takes CPU, and anyone can ask. |
| `checkout.payment_window_minutes` | 1440 | How long an unpaid order holds its stock (24 h). With online payments confirming automatically, 30–60 is plenty; keep it long if staff confirm payments by hand. Shorter is also harder to abuse: an order nobody pays for holds stock this long. |
| `checkout.max_unpaid_per_client` | 3 | Orders awaiting payment one client (an IP address, or an IPv6 /64) may hold at once, so nobody can tie up stock with orders they never pay for. Only a hash of the address is kept. Staff placing orders aren't counted. |
| `tax.prices_include_tax` | `false` | `true` if your prices already include tax (tax is then shown as "included", not added). |
| `tax.default_rate_bp`, `tax.default_name` | 0, `Tax` | Tax when no tax rule matches the address, in hundredths of a percent (6% = 600). |

Log verbosity follows `RUST_LOG`, e.g. `RUST_LOG=debug` or
`RUST_LOG=info,sqlx=warn`.

### Adapters
Each external service is picked with an `adapter` key in its section.

| Section | Adapters | Status |
|---------|----------|--------|
| `[storage]` | `local`, `s3` (AWS S3, Cloudflare R2, DigitalOcean Spaces, MinIO, SeaweedFS…) | ✅ |
| `[payments]` | `hitpay` (see [Payments](#payments)), or `none` (staff mark orders paid) | ✅ |
| shipping | Flat rates you manage yourself (always available) and `[shipping.easyparcel]`: live courier prices, booking with labels, and tracking (see [EasyParcel](#easyparcel)). Admins switch which ones checkout offers ([Shipping methods](#shipping-methods)). | ✅ |
| `[auth.sign_in_with.<id>]` | `oidc` (Google, Microsoft, Keycloak…), `apple`, `github` (see [Sign in with…](#sign-in-with-google-apple-or-github)) | ✅ |
| `[mail.transactional]` | `smtp` (Google Workspace, SES, Brevo…, see [Email](#email)), `log` (development) | ✅ |
| `[mail.marketing]` | `smtp` | planned |

### Image storage

**`local`** (the default) keeps images in a folder on the server and serves them
at `/media/…`. In Docker that folder is the `media` volume. It's the simplest
option, but every app instance needs to see the same folder, so switch to `s3`
before running more than one instance.

```toml
[storage]
adapter = "local"
path = "media"                                       # /data/media in the Docker image
public_base_url = "https://api.example.com/media"    # absolute if the storefront is on another domain
```

**`s3`** stores images in any S3-compatible bucket, and browsers fetch them
straight from the bucket or its CDN:

```toml
[storage]
adapter = "s3"
bucket = "shop-images"
access_key_id = "..."
secret_access_key = "..."            # better: set GNK__STORAGE__SECRET_ACCESS_KEY
public_base_url = "https://img.example.com"

# Cloudflare R2
region = "auto"
endpoint = "https://<account-id>.r2.cloudflarestorage.com"
# DigitalOcean Spaces:  region = "sgp1", endpoint = "https://sgp1.digitaloceanspaces.com"
# AWS S3:               region = "ap-southeast-1", no endpoint
```

The bucket must be **publicly readable** (or sit behind a CDN that is), because
image URLs point straight at it. On R2 that means a custom domain or the
r2.dev URL. On Spaces and S3 it means a public-read bucket policy or the CDN
endpoint. Our app is the only thing that writes to it.

Every uploaded image is checked by its actual content (JPEG, PNG, WebP or GIF;
anything else is refused), rotated upright, stripped of metadata such as phone
GPS tags, and saved as two WebP files: `large` (up to 1600 px) and `thumb` (up
to 400 px). File names come from the image content, so files never change and
are cached for a year, and uploading the same picture twice stores it once.

## First-time setup

A fresh install has no accounts. On startup, the server prints a one-time
**setup token** to its log:

```sh
docker compose logs app | grep setup_token
# … "setup_token":"c1JYOD…","message":"first-time setup pending: …"
```

Trade it for the admin account:

```sh
curl -X POST localhost:8080/v1/setup -H 'content-type: application/json' \
  -d '{"token":"<token>","email":"you@example.com","password":"a long password"}'
```

The response contains a session token, so you're logged in straight away. From
then on setup is switched off for good: the token stops working and
`GET /v1/setup` returns `{"required": false}`. A storefront or admin UI can
check that to decide whether to show a setup screen.

Prefer the command line? This creates an admin directly and also switches web
setup off:

```sh
docker compose exec app gnerkulfloot admin create --email you@example.com
```

For automated deployments you can fix the token in advance with
`GNK__SETUP__TOKEN` instead of reading it from the log.

## Customer accounts

Out of the box the shop is **guest checkout only**: shoppers buy with just an
email and address, and only staff and admins have accounts. To let shoppers
register, log in and see their orders, switch customer accounts on:

```toml
[auth]
customer_accounts = true
```

While they're off, `POST /v1/auth/register` answers `403` with
`"code": "customer_accounts_disabled"`. Customers who registered while they
were on can't log in (same answer), and their existing sessions stop working.
Staff and admin logins are never affected. `GET /v1/auth/options` tells a
storefront which case it's in:

```json
{ "customer_accounts": false, "sign_in_with": [{ "id": "google", "name": "Google" }] }
```

### Confirming emails

A customer's account shows the orders they placed while signed in. Orders they
placed **as a guest** with the same email join the account only once they've
proven the address is theirs. Otherwise anyone could register someone else's
email and read their orders, addresses and phone numbers.

- Registering with a password emails a link to `auth.verify_email_url`, with
  the `{token}` filled in. The link works for `auth.verify_email_ttl_hours`
  (24 by default), and the email says so.
- Your storefront page posts the token to `POST /v1/auth/verify-email`
  (`{"token": "…"}`, no login needed, since the link may be opened on another device).
  `204` means confirmed: guest orders with that email are now in the account.
  `400` comes with `"code": "verification_expired"` (offer a new link) or
  `"invalid_token"` (unknown or already used).
- `POST /v1/auth/verify-email/resend` (logged in) sends a new link. Older links
  keep working until they expire, and using any one uses them all up.
- `GET /v1/auth/me` includes `"email_verified": true|false`, so the storefront
  can ask the customer to check their inbox.
- "Sign in with …" accounts count as confirmed when the provider says the
  email is verified.
- After that, each login also picks up guest orders placed with the email since
  the last one.

Without `auth.verify_email_url`, no links are sent (the server warns at
startup), and password accounts never see their guest orders.

## Sign in with Google, Apple or GitHub

People can log in with an account they already have elsewhere instead of a
password. It's off until you configure at least one provider. Each provider is
a section under `auth.sign_in_with`. The name after it (`google` below) is your
choice, and appears in URLs:

```toml
[server]
public_url = "https://api.example.com"         # where browsers reach this API
cors_origins = ["https://shop.example.com"]    # sign-ins may only return to these sites

[auth.sign_in_with.google]
adapter = "oidc"                               # any OpenID Connect provider
name = "Google"                                # for the button
issuer = "https://accounts.google.com"
client_id = "1234-abc.apps.googleusercontent.com"
client_secret = "GOCSPX-…"

[auth.sign_in_with.apple]
adapter = "apple"
client_id = "com.example.shop.web"             # the Services ID
team_id = "ABCDE12345"
key_id = "XYZ9876543"
private_key = """
-----BEGIN PRIVATE KEY-----
…the contents of the .p8 file…
-----END PRIVATE KEY-----
"""

[auth.sign_in_with.github]
adapter = "github"
client_id = "Ov23li…"
client_secret = "…"
```

Every key can come from the environment too, e.g.
`GNK__AUTH__SIGN_IN_WITH__GOOGLE__CLIENT_SECRET`. For `private_key` in a
single-line variable, write the line breaks as `\n`. To switch a provider off,
remove its section.

Each provider asks for a **callback URL**. It is your `public_url` plus
`/v1/auth/sign-in/<id>/callback`, e.g.
`https://api.example.com/v1/auth/sign-in/google/callback`.

### Who gets in

- Someone who has signed in with that provider before gets the same account
  again, even if their email there has changed.
- Otherwise, if the provider confirms they own the email address and an
  account with that email exists, the sign-in is **linked** to that account.
  That includes staff and admin accounts, so staff can use "Sign in with Google"
  for the account an admin created for them. Addresses the provider hasn't
  confirmed are never linked.
- Otherwise, if [customer accounts](#customer-accounts) are on, a new customer
  account is created, with no password. If they're off, the sign-in is refused
  (`no_account`).

### On the storefront

1. Show a button for each entry in `GET /v1/auth/options` → `sign_in_with`.
2. The button sends the browser (a link, not `fetch`) to
   `/v1/auth/sign-in/<id>?return_to=<a page on your site>`. The page's origin
   must be in `server.cors_origins`.
3. After the provider, the browser comes back to that page with `?code=…`. Trade
   it within two minutes for a session, just like a password login:
   ```sh
   curl -X POST https://api.example.com/v1/auth/sign-in/complete \
     -H 'content-type: application/json' -d '{"code":"<code>"}'
   # → {"user": {…}, "token": "gnk_…", "expires_at": "…"}
   ```
   If it didn't work, the page gets `?error=` instead: `cancelled`,
   `email_not_verified`, `no_account`, `customer_accounts_disabled` or `failed`
   (details are in the server log).

### Setting up each provider

**Google**: in the [Google Cloud console](https://console.cloud.google.com/),
open *APIs & Services → Credentials → Create credentials → OAuth client ID*.
Choose *Web application* (set up the consent screen first if asked: app name,
support email). Add the callback URL under *Authorized redirect URIs*. Copy
the client ID and secret. The issuer is `https://accounts.google.com`.

**Apple** (needs a paid Apple Developer account). Under *Certificates,
Identifiers & Profiles*:
1. *Identifiers*: if you don't have one, add an **App ID** with *Sign in with
   Apple* ticked.
2. *Identifiers*: add a **Services ID** (e.g. `com.example.shop.web`). This is
   your `client_id`. Tick *Sign in with Apple*, press *Configure*, choose the App
   ID, and enter your domain and the callback URL. Apple only accepts `https`
   addresses, so this can't point at `localhost`.
3. *Keys*: add a key with *Sign in with Apple* ticked, and download the `.p8`
   file (Apple only lets you download it once). Its contents are `private_key`,
   and the key's ID is `key_id`.
4. Your `team_id` is shown at the top right of the developer site.

People can choose to hide their email from you. You then get an address at
`privaterelay.appleid.com` that forwards to them, and order emails still arrive.

**GitHub**: under *Settings → Developer settings → OAuth Apps → New OAuth App*,
enter your shop's address as the homepage and the callback URL as the
*Authorization callback URL*. Then *Generate a new client secret*. GitHub
accounts sign in with their primary email address, and only once they've
verified it with GitHub.

**Anything else** that speaks OpenID Connect (Microsoft, Keycloak, Auth0,
Okta…) works with `adapter = "oidc"`: set `issuer` to the address its
documentation gives (the one with `/.well-known/openid-configuration` under it).

## Command line

```
gnerkulfloot [serve]                    run the API and background sweeps (default)
    [--no-worker]                       …without the sweeps (run `worker` separately)
gnerkulfloot worker                     run only the background sweeps
gnerkulfloot migrate                    apply database migrations and exit
gnerkulfloot setup-token                print the first-time setup token, if setup is pending
gnerkulfloot admin create --email E     create an admin account (prompts for the password)
    [--role staff]                      …or a staff account
    [--password-stdin]                  read the password from stdin, for scripts
gnerkulfloot openapi                    print the OpenAPI document (JSON); needs no config or database
gnerkulfloot --help
```

All commands accept `--config FILE`.

## API basics

- **Reference:** every endpoint, with its request and response shapes, is
  described in an OpenAPI 3.1 spec at `GET /openapi.json`, and browsable at
  `GET /docs`, where you can also try requests. Feed the spec to a client
  generator for your frontend. Turn both off with `server.api_docs = false`.
- **Health:** `GET /healthz` returns 200 while the process is alive. `GET /readyz`
  returns 200 only when the database is reachable too. Point load-balancer health
  checks at `/readyz`.
- **Errors** use the standard [problem details](https://www.rfc-editor.org/rfc/rfc7807)
  format:
  ```json
  { "type": "about:blank", "title": "Not Found", "status": 404 }
  ```
- **Logging in:** `POST /v1/auth/login` with `{"email", "password"}` returns
  `{"user", "token", "expires_at"}`. Send the token on later requests as
  `Authorization: Bearer <token>`. Tokens start with `gnk_`, so treat anything
  starting with that like a password.
- **Accounts:**

  | Endpoint | Who | What |
  |---|---|---|
  | `GET /v1/auth/options` | anyone | whether customer accounts are on, and which "Sign in with …" buttons to show |
  | `POST /v1/auth/register` | anyone | create a customer account, when [customer accounts](#customer-accounts) are on |
  | `POST /v1/auth/login` | anyone | log in (customers, staff and admins alike) |
  | `GET /v1/auth/sign-in/{id}` | anyone | sign in with Google, Apple, GitHub…; see [Sign in with…](#sign-in-with-google-apple-or-github) |
  | `POST /v1/auth/logout` | logged in | end this session |
  | `GET /v1/auth/me` | logged in | who am I |
  | `GET /v1/admin/users` | admin | list admin and staff accounts |
  | `POST /v1/admin/users` | admin | create a staff or admin account: `{"email", "password", "role": "staff"}` |

  Roles: **admin** manages everything, including accounts. **staff** handles
  day-to-day work (products, orders) but can't manage accounts. **customer**
  sees only their own orders.
- **Rate limits:** too many requests from one IP gets `429 Too Many Requests` with a
  `Retry-After` header (seconds). Five wrong passwords in a row lock that account
  for 15 minutes, whatever IP the attempts come from.
- **Request ids:** every response has an `x-request-id` header. The same id
  appears in the server logs, so quote it when reporting a problem.
- **Money** is always a whole number in the currency's smallest unit, plus the
  currency code. RM19.90 is `{"amount": 1990, "currency": "MYR"}`. ¥500 is
  `{"amount": 500, "currency": "JPY"}`. Never send decimals.

## Catalog

A **product** (e.g. "Baju Kurung Moden") has one or more **variants** (SKUs, e.g.
"Red / M"). A SKU has its own code, stock level, weight, size, and a price in
each currency you sell in. Products can be in any number of **categories**,
which can be nested.

For shipping, each product says how it travels (`packing`), and each variant
how big it is as sold (`size`, in millimetres, in its own box if it has one):

| `packing` | Means |
|---|---|
| `satchel` (default) | fine in a plastic flyer: soft goods, or a small sturdy box |
| `pre_boxed` | comes in a box that can be labelled and sent as it is; it may still share a flyer or box when that's cheaper |
| `requires_box` | fragile or loose: always goes inside one of the shop's boxes |

A variant without a `size` is packed as if it took no room, so measure them.

### For shoppers

| Endpoint | What |
|---|---|
| `GET /v1/products` | active products. Query: `currency`, `q` (search), `category` (slug), `sort` (`relevance`, `newest`, `price_asc`, `price_desc`, `name`), `page`, `per_page` (max 100) |
| `GET /v1/products/{slug}` | one product with variants, images and categories. Query: `currency` |
| `GET /v1/categories` | all categories as a flat list, with `parent_id` for nesting |

- Without `currency`, prices are in `shop.default_currency`.
- Products are only listed in currencies they have a price in. There's no
  automatic conversion.
- Search matches names and descriptions, partial words, and small typos
  ("tudng" finds "Tudung").
- Shoppers see `in_stock: true/false`, never exact stock counts.
- Lists return `{"items", "page", "per_page", "has_more"}`.

### For staff (`/v1/admin/…`, staff or admin login)

| Endpoint | What |
|---|---|
| `GET /v1/admin/products` | all products including drafts. Query: `status`, `q` (name, slug or SKU code), `page`, `per_page` |
| `POST /v1/admin/products` | create: `{"name", "slug"?, "description"?, "status"?, "packing"?, "attributes"?, "category_ids"?}` |
| `GET` / `PATCH /v1/admin/products/{id}` | view everything about a product / change any of the fields above |
| `POST /v1/admin/products/{id}/skus` | add a variant: `{"code", "name"?, "options"?, "stock_available"?, "max_per_order"?, "weight_g"?, "size"?: {"length_mm", "width_mm", "height_mm"}, "prices": [{"currency", "amount", "compare_at_amount"?}]}` |
| `GET` / `PATCH /v1/admin/skus/{id}` | view / change a variant. Sending `prices` replaces all its prices; `"size": null` clears the size, `"max_per_order": null` the limit per order |
| `POST /v1/admin/skus/{id}/stock` | adjust stock: `{"delta": 5}` to add, `{"delta": -2}` to remove |
| `POST /v1/admin/products/{id}/images` | upload an image (body = the image file). Query: `alt`, `sku_id` |
| `PATCH` / `DELETE /v1/admin/images/{id}` | change `alt` / `position`, or remove |
| `POST /v1/admin/categories`, `PATCH` / `DELETE /v1/admin/categories/{id}` | manage categories. `"parent_id": null` moves one to the top level |

- New products start as `draft`. Set `"status": "active"` to publish, or
  `"archived"` to hide. Products are never deleted, so old orders can still
  point at them.
- Slugs are made from the name if you don't give one ("Baju Kurung (Red)" →
  `baju-kurung-red`).
- **Stock only moves by adjustments**, never by setting a number. The stock
  figure already has units held by unpaid orders taken off, so overwriting it
  after a recount would release those holds and oversell. To correct after a
  recount, adjust by the difference.

Uploading an image:

```sh
curl -X POST "localhost:8080/v1/admin/products/$PRODUCT_ID/images?alt=Front%20view" \
  -H "authorization: Bearer $TOKEN" -H "content-type: image/jpeg" --data-binary @photo.jpg
```

## Checkout and orders

### Shipping methods

Admins choose how shoppers can get their orders, in the `methods` list of
`GET` / `PUT /v1/admin/shipping/settings`:

| Method | What checkout offers |
|---|---|
| `flat_rate` | your own rates by delivery area (below). On by default. |
| `easyparcel` | live courier prices; needs `[shipping.easyparcel]` and a connected account (see [EasyParcel](#easyparcel)) |
| `pickup` | "Pick up at {name}", free, at the `pickup` point in the same settings (name, address, `state`, postcode, country, `hours`). Can't be switched on until the point has an address. |

Several can be on at once; checkout merges their options, cheapest first. With
none on, checkout has nothing to offer. (This used to be `[shipping] adapters`
in the config file, which is now ignored with a warning.)

**Pickup orders need no address.** A quote without `destination` offers only
pickup, so a storefront can show "Pick up" before the shopper types an
address. An order with `"shipping_option_id": "pickup:shop"` only needs
`shipping_address.name` and `phone`. Its option carries `details` (where and
when to collect), snapshotted with the order, and it's taxed by the pickup
point's address rather than the shopper's. When it's packed, staff mark it
ready with `POST /v1/admin/orders/{id}/ready` (the customer is emailed),
then collected with `POST /v1/admin/orders/{id}/fulfil`. It can't be booked
with a courier (`not_shippable`). With an address and no option chosen,
checkout defaults to the cheapest delivery: free pickup is only ever chosen,
never assumed.

### Setting up shipping and tax (staff)

Shipping uses **zones**: a zone is a set of regions (whole countries, or states
within one), and each zone has **rates**. A state-level zone beats a
country-wide one, so "East Malaysia" (Sabah, Sarawak) overrides a catch-all
"Malaysia".

```sh
# A zone and a rate: RM8 up to 5 kg, free from RM100
curl -X POST localhost:8080/v1/admin/shipping/zones -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' -d '{"name": "Malaysia", "regions": [{"country": "MY"}]}'
curl -X POST localhost:8080/v1/admin/shipping/zones/$ZONE_ID/rates -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d '{"name": "Pos Laju", "currency": "MYR", "amount": 800, "max_weight_g": 5000, "free_over_amount": 10000}'

# 6% SST for Malaysia, with a 0% exception for postcodes starting 87
curl -X POST localhost:8080/v1/admin/tax-rules -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' -d '{"name": "SST", "country": "MY", "rate_bp": 600}'
curl -X POST localhost:8080/v1/admin/tax-rules -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' -d '{"name": "Duty free", "country": "MY", "postcode_prefix": "87", "rate_bp": 0}'
```

| Endpoint | What |
|---|---|
| `GET` / `POST /v1/admin/shipping/zones` | list zones (with their regions and rates) / create one: `{"name", "regions": [{"country", "state"?}]}` |
| `PATCH` / `DELETE /v1/admin/shipping/zones/{id}` | rename or replace regions / delete with its rates |
| `POST /v1/admin/shipping/zones/{id}/rates` | add a rate: `{"name", "currency", "amount", "min_weight_g"?, "max_weight_g"?, "free_over_amount"?}` |
| `PATCH` / `DELETE /v1/admin/shipping/rates/{id}` | change / remove a rate |
| `GET` / `POST /v1/admin/tax-rules`, `PATCH` / `DELETE /v1/admin/tax-rules/{id}` | tax rules: `{"name", "country", "state"?, "postcode_prefix"?, "rate_bp", "applies_to_shipping"?}` |

The most specific tax rule for the address wins (postcode prefix, then state,
then country). If none matches, `tax.default_rate_bp` applies.

**States are checked.** For a country the shop has a state list for (today
Malaysia, listed by `GET /v1/regions`), a tax rule, a zone region and a
checkout address must name one of its states. Common other names are
accepted and stored as the storefront's name: `Pulau Pinang` is saved as
`PENANG`, `W.P. Kuala Lumpur` as `KUALA LUMPUR`. A name that isn't on the
list, such as a typo, is refused with `422` and code `unknown_state`
(`"Selangr" isn't a state in Malaysia. Choose one from the list.`), instead
of being saved as a rule no address ever matches. Leaving `state` out or
empty still means the whole country, and countries without a list (such as
`SG`) take any state as typed.

### Flyers and boxes

Couriers charge each parcel by whichever is more: what it weighs, or its
volumetric weight (length × width × height in cm ÷ 5000, in kg). So what an
order is packed in matters as much as what's in it. Staff list the flyers
and boxes the shop has:

| Endpoint | What |
|---|---|
| `GET` / `POST /v1/admin/shipping/packagings` | list / add one: `{"kind": "satchel" \| "box", "name", "size": {"length_mm", "width_mm", "height_mm"}, "max_weight_g"?, "weight_g"?, "active"?, "position"?}` |
| `PATCH` / `DELETE /v1/admin/shipping/packagings/{id}` | change (`"max_weight_g": null` removes the limit, `"active": false` stops using it) / delete |

A box's `size` is its inside. A flyer (`satchel`) has its flat size, with
`height_mm` how thick it can be filled. `weight_g` is the packaging's own
weight, added to the parcel. A new shop starts with EasyParcel's L (A3,
295 × 395 mm) and XL (A2, 390 × 498 mm) flyers and no boxes: measure what you
buy and correct them.

**How an order is packed.** Checkout works out a few ways to pack the basket
from each product's `packing`, each variant's `size` and `weight_g`, and the
active flyers and boxes:

- flyer items in flyers, boxed items as they are, fragile items in boxes;
- boxed items in a flyer when they fit;
- boxed and fragile items sharing boxes;
- everything in boxes.

A flyer is measured by what's in it (plus 1 cm); a box from outside (its
inside plus 1 cm). EasyParcel prices every one of those parcels, and each
courier is offered at its cheapest packing. Flat rates go with the packing
that weighs least as charged. The shipping option says which parcels it is
(`parcels`: `kind` `satchel` | `box` | `own_box`, `name`, `size`, `weight_g`,
`contents`), and the order keeps them as its `parcels`.

- Fragile items (`requires_box`) are packed with `wrap_allowance_mm` added to
  every side, for bubble wrap or paper: 10 mm (the default) packs a 10 cm mug
  as 12 cm. Measure them bare. Other items are packed as measured.
- Fragile items with no boxes on the list go at their own size: wrap them well.
- An item with no `size` is packed as if it took no room.
- No flyer or box is packed heavier than `max_parcel_weight_g` (30 kg unless
  you change it), packaging included. Something heavier on its own goes as it
  is.
- In a basket of more than 8 units, each product first fills the flyer or box
  that sends it cheapest per unit, stacked in rows and layers, as many times as
  it's full. The rest goes in the snuggest one that holds it, and what's still
  left is packed a few at a time. Baskets of more than 20 units are priced two
  ways only: as they come, and everything in boxes. That keeps every quote
  quick, which matters because anyone can ask for one.
- An option for a basket that big, or in more parcels than
  `check_parcels_over` (10 unless you change it), has `check_parcels: true`.
  Staff should look at its parcels before booking, and a storefront can tell
  the shopper that shipping may be confirmed.

**Which boxes to have made.** `gnerkulfloot shipping suggest-boxes` suggests
box sizes for your products. It uses every variant alone, every pair of
variants, and your recent paid orders (which count three times as much). For
each of those baskets that needs a box (something fragile, or several boxed
things), it finds the snuggest box. Then it picks the sizes that make
sending them all cheapest: what couriers charge by weight or size, plus a
fee per parcel. `--count 3` (the default) is how many sizes, and
`--padding-cm 1` (the default) extra room on each measurement of the box,
so it isn't a squeeze. Fragile things already get the wrapping allowance, as
at checkout. Sizes are
inside measurements, in whole centimetres. Add the boxes you get under the
flyers and boxes list. With Docker: `docker compose exec app gnerkulfloot
shipping suggest-boxes`. Variants without a `size` are left out.

### EasyParcel

[EasyParcel](https://easyparcel.com/my/) books Malaysian couriers (J&T, Pos
Laju, DHL, Ninja Van…) from one wallet. It has no flat rates: every courier
prices each parcel by origin and destination, weight and box size.

**1. Create an app** in EasyParcel's Developer Hub (https://api.easyparcel.com →
Applications → Create New Application). Set its redirect URI to
`{server.public_url}/v1/shipping/easyparcel/callback`, e.g.
`http://localhost:8080/v1/shipping/easyparcel/callback` locally, and copy the
client ID and secret into config:

```toml
[shipping.easyparcel]
client_id = "..."
client_secret = "..."            # better: GNK__SHIPPING__EASYPARCEL__CLIENT_SECRET
token_key = "..."                # openssl rand -base64 32
```

`server.public_url` must be set. `token_key` encrypts the EasyParcel login we
keep in the database; changing it means connecting again.

**2. Connect the account.** EasyParcel only offers an OAuth login, so an admin
connects the shop's account once:

| Endpoint | What |
|---|---|
| `POST /v1/admin/shipping/easyparcel/connect` | `{"return_to": "https://admin.example.com/settings"}` → `{"authorize_url"}`. Send the browser there to log in at EasyParcel. `return_to` must be on an origin in `server.cors_origins`, and gets `?easyparcel=connected`, or `?easyparcel=error&reason=cancelled\|failed`. |
| `GET /v1/admin/shipping/easyparcel` | whether it's configured and connected, who connected it, and the wallet balance |
| `DELETE /v1/admin/shipping/easyparcel` | disconnect |

Whether it's a **sandbox or live** account depends on which one the admin
logs in with. For testing, add a sandbox connection to your app in the
Developer Hub (Settings → Connection Management → Add New Connection →
Sandbox) and top it up with test credit there. A sandbox login can't become
live: connect again with the live account.

The login is refreshed automatically. If EasyParcel stops accepting it (revoked,
or unused for too long), the status says so and an admin connects again.

**3. Set the ship-from address and pricing** (staff):

| Endpoint | What |
|---|---|
| `GET` / `PUT /v1/admin/shipping/settings` | `origin` (name, phone, address, `postcode`, `subdivision` such as `MY-13`, `country`), `service_method` (`dropoff` or `pickup`), `max_options` (how many couriers checkout shows), `couriers` (EasyParcel courier ids to offer; empty = all), `markup` (`percent_bp`, `fixed`, `round_up_to`), `max_parcel_weight_g` (1000–70000), `check_parcels_over` (1–100), `wrap_allowance_mm` (0–100, added to every side of fragile items) |
| `GET /v1/admin/shipping/easyparcel/couriers` | the couriers EasyParcel offers from your ship-from address, `[{courier_id, name}]`: put the ones to offer in `couriers` |

Nothing is offered at checkout until the origin postcode and state are set.
Shoppers pay the courier's price (which includes SST) × (1 + `percent_bp` /
10000) + `fixed`, rounded up to a multiple of `round_up_to`; all zeros is the
courier's price. Each parcel is priced at its size in whole centimetres and
its weight, at least 100 g (see [Flyers and boxes](#flyers-and-boxes)).

**4. Offer live prices at checkout** by adding `easyparcel` to the shipping
`methods` (see [Shipping methods](#shipping-methods)).

Options look like `{"id": "easyparcel:EP-CS050", "name": "J&T Express (3 days)", "price": …}`,
merged with the other adapters' options, cheapest first, with the `parcels`
they're priced for. EasyParcel prices only MYR orders within Malaysia.
Answers are cached for five minutes per route and parcel, and every parcel
not cached is asked about in one request. If EasyParcel is slow (`quote_timeout_secs`, 5 by default) or failing,
checkout carries on with the other adapters' options. Leave `easyparcel` out
of `methods` to keep your own flat rates at checkout and only book through
EasyParcel.

**Compare before choosing.** `gnerkulfloot shipping compare` prints your
cheapest flat rate next to the cheapest EasyParcel courier (and what checkout
would charge after the markup) for major towns at 0.3–5 kg, each in the
smallest flyer it fits, from the ship-from address. `--weights 500,2000` and `--to 50450:Kuala Lumpur,88000:Sabah`
change the grid. With Docker: `docker compose exec app gnerkulfloot shipping compare`.

**5. Book shipments** (staff). Booking **charges the EasyParcel wallet**, so
it only happens when staff ask:

| Endpoint | What |
|---|---|
| `GET /v1/admin/orders/{id}/shipment/quotes` | the services you could book for this order's parcels, at cost for them all, cheapest first; `chosen_at_checkout` marks the shopper's pick |
| `POST /v1/admin/orders/{id}/shipment` | book every parcel not booked yet: `{"service_id"?, "collection_date"?}`. Defaults to the shopper's EasyParcel choice (required if they picked a flat rate) and tomorrow. Returns the order with a shipment per parcel in `shipments` (`parcel_id`, `label_url`: the PDF to print, `tracking_number`, `cost`), and marks it sent once every parcel is booked. Send an `Idempotency-Key` to retry safely: a repeat does nothing once every parcel that key tried is booked or pending, and books again any that were refused. |
| `POST /v1/admin/orders/{id}/shipment/cancel` | cancel every booked parcel: EasyParcel refunds the wallet and the order is paid again. Refused once the courier has it, or 7 days after the collection date. |
| `POST /v1/admin/orders/{id}/parcels` | add a parcel: `{"kind"?, "packaging_id"?, "name", "size", "weight_g", "contents"?}`. Send an `Idempotency-Key` (any unique string, made once per parcel added) to retry safely: a repeat adds nothing and returns the order as it is now, with `Idempotent-Replayed: true`. The same key with a different parcel or order is refused (422 `idempotency_key_reused`). Without the header, every request adds a parcel. Keys are forgotten after 24 hours. |
| `PATCH` / `DELETE /v1/admin/orders/{id}/parcels/{parcel_id}` | change a parcel that isn't booked (any of those fields; `"packaging_id": null` when it's not one of yours), or remove one that's never been booked |

Parcels are what checkout planned. If the order is packed differently on the
day, change them before booking: the booking and the quotes use them as they
are. `contents` can only name SKUs on the order. A parcel's bookings, even
cancelled ones, are kept, so a parcel that's been booked can be changed but
not removed.

The shopper's order shows each of its `parcels` with its `shipment` (courier,
`tracking_number`, `tracking_url`), and `shipment` for the first, and they're
emailed them; labels and costs are only for staff. If EasyParcel books some
parcels and refuses others, the booked ones stay booked and booking again
books the rest.
The ship-from address needs a name, phone, address and city as well as a
postcode and state for the label.

A parcel has at most one live shipment, enforced by the database, so a double
click or two people booking at once can't pay twice. If EasyParcel's answer
is lost (a timeout), the booking answers `booking_unconfirmed` and stays
pending, without being booked again, until EasyParcel says what happened.
Refusals (`easyparcel_rejected` with EasyParcel's reason,
`insufficient_balance`) can be retried. The worker looks for a lost booking
among EasyParcel's recent shipments after five minutes (by the shipment id we
send as its `reference`): found, it's recorded as booked; still missing after
half an hour, it's marked failed and can be booked again. It's only given up
on in a pass where every recent shipment could be read: one that couldn't
might be the booking.

**6. Tracking.** The worker asks EasyParcel about booked shipments every half
hour until they're delivered, returned or cancelled, and records the status
and its history. A shipment EasyParcel says is cancelled is cancelled here
too and its order goes back to paid, which also covers a cancellation whose
answer was lost. For the rest: the shopper's order shows `shipment.status`, `events` and
`delivered_at`. A tracking number assigned after booking is picked up the
same way, and the shopper is emailed it then.

For updates within a minute, register
`{server.public_url}/v1/shipping/easyparcel/webhook` in your app's Webhook
settings in the Developer Hub, for the shipment status, AWB and tracking
topics. EasyParcel doesn't sign webhooks, so a webhook only makes the shop ask
EasyParcel's API sooner; nothing in its body is believed. It needs a public
HTTPS address, so locally the half-hourly checks do the work. In the sandbox,
statuses don't move on their own.

### Buying (shoppers)

1. **Quote** the basket whenever it or the address changes. Nothing is
   reserved yet.

   ```sh
   curl -X POST localhost:8080/v1/checkout/quote -H 'content-type: application/json' -d '{
     "currency": "MYR",
     "lines": [{"sku_id": "…", "quantity": 2}],
     "destination": {"country": "MY", "state": "Selangor", "postcode": "50450"}
   }'
   ```

   For Malaysia, `state` is one of the names `GET /v1/regions` lists (no
   login needed; cache it for a day); any other gets `422` with code
   `unknown_state`. The quote has the line prices, `shipping_options`
   (cheapest first), the chosen `shipping`, `tax` and `total`. To pick another shipping option, send
   its `id` back as `shipping_option_id`.

2. **Place the order.** Send an `Idempotency-Key` header: any unique string
   made when the shopper presses "Place order", reused if you retry. A retry
   then returns the same order instead of placing a second one.

   ```sh
   curl -X POST localhost:8080/v1/orders -H 'content-type: application/json' \
     -H 'idempotency-key: 6f1c…' -d '{
     "email": "siti@example.com", "currency": "MYR",
     "lines": [{"sku_id": "…", "quantity": 2}],
     "shipping_address": {"name": "Siti", "line1": "1 Jalan Ampang", "city": "Kuala Lumpur",
                          "state": "Selangor", "postcode": "50450", "country": "MY", "phone": "…"},
     "shipping_option_id": "flat_rate:…"
   }'
   ```

   The response is `{"order": {…}, "access_token": "ord_…"}`. The order starts
   as `pending_payment` and **holds its stock** until `expires_at`. Keep the
   `access_token`: it's the guest's key to their order and is never shown again.
   Shoppers who are logged in (`Authorization: Bearer …`) get the order linked to
   their account too.

3. **View the order:** `GET /v1/orders/{id}` with header `X-Order-Token: ord_…`
   (or `?token=ord_…`, handy in emailed links). Logged-in customers can skip the
   token for their own orders, and list them with `GET /v1/me/orders`.

The server prices everything itself. Clients send only SKU ids, quantities, the
address and the chosen option; anything price-like in the request is ignored.

**Errors your storefront should handle.** These come with a `code`:

| Status | `code` | Meaning | Extra fields |
|---|---|---|---|
| 409 | `out_of_stock` | not enough stock for a line | `sku_id`, `available` |
| 409 | `unavailable` | item not for sale, or no price in this currency | `sku_id` |
| 422 | `over_order_limit` | more of a variant than one order may take (`max_per_order` on the variant) | `sku_id`, `max` |
| 429 | `too_many_unpaid` | this shopper already has `max` orders awaiting payment; pay or cancel one | `max` |
| 422 | `shipping_unavailable` | no shipping option for this address and currency | |
| 422 | `unknown_shipping_option` | the chosen option doesn't apply any more; re-quote | |
| 422 | `idempotency_key_reused` | the same key was sent with a different order | |

### Order statuses and expiry

| Status | Meaning |
|---|---|
| `pending_payment` | placed, stock held, waiting for payment |
| `paid` | payment confirmed by the payment provider, or by staff |
| `ready_for_pickup` | a pickup order that's packed and waiting; staff mark it with `POST /v1/admin/orders/{id}/ready`, which emails the customer where and when to collect it (once) |
| `fulfilled` | sent to the customer, or collected; staff mark it with `POST /v1/admin/orders/{id}/fulfil` (from `paid` or `ready_for_pickup`) |
| `cancelled` | cancelled by staff before payment; stock went back on sale |
| `expired` | not paid within `checkout.payment_window_minutes`; stock went back on sale |

Expiry is handled by background sweeps that every `serve` process runs every
30 seconds. They're safe to run on many instances at once.

Staff manage orders with `GET /v1/admin/orders` (query: `status`, `q` = order
number or part of an email, `needs_review=true`, `page`), `GET /v1/admin/orders/{id}`
(with its payments and any `review_reason`), and
`POST /v1/admin/orders/{id}/cancel` for unpaid orders.

## Payments

Online payments use **HitPay's hosted checkout**. The shopper picks DuitNow QR
(payable from Touch 'n Go and any Malaysian banking app), a card, or whatever
else you enable, and pays on HitPay's page. HitPay then tells us by webhook, and
the order turns `paid` by itself.

### Setting up HitPay

1. Create a HitPay account and switch on the payment methods you want.
2. **API key:** dashboard → Settings → API Keys.
3. **Webhook:** dashboard → Developers → Webhook Endpoints. Add
   `https://<your api domain>/v1/payments/hitpay/webhook`, subscribe to the
   `payment_request.completed` event, and copy that endpoint's **salt** (it's
   not the API key's salt).
4. Configure (start with the sandbox account and `sandbox = true`):

   ```toml
   [payments]
   adapter = "hitpay"
   api_key = "..."                    # better: GNK__PAYMENTS__API_KEY
   webhook_salt = "..."               # better: GNK__PAYMENTS__WEBHOOK_SALT
   sandbox = true                     # required: true for HitPay's sandbox, false for real money
   payment_methods = ["duitnow", "touch_n_go", "card"]   # optional; empty = all enabled in HitPay
   return_url = "https://shop.example.com/orders/{order_id}"   # where shoppers land after paying
   ```

   `sandbox` has no default on purpose: getting it wrong either takes test
   payments in production or real money while testing.

The webhook must be reachable from the internet. For local testing, use a
tunnel (e.g. `cloudflared tunnel --url http://localhost:8080`) and register its URL.

### Paying for an order (storefront)

After placing an order, start the payment and send the shopper to `checkout_url`:

```sh
curl -X POST localhost:8080/v1/orders/$ORDER_ID/payment -H "x-order-token: $ACCESS_TOKEN"
# → {"id": "…", "status": "pending", "checkout_url": "https://securecheckout.hit-pay.com/…", "amount": {…}}
```

Calling it again returns the same open checkout, so a double-pressed "Pay"
button is harmless. Don't treat the shopper's return to `return_url` as proof
of payment: the order is only `paid` once HitPay confirms it.

When the shopper comes back, and every few seconds while the order page waits,
call the check endpoint. It asks HitPay about the payment right away and
returns the order, so a completed payment shows as `paid` within seconds, even
before the webhook arrives (or locally, where HitPay can't reach it):

```sh
curl -X POST localhost:8080/v1/orders/$ORDER_ID/payment/check -H "x-order-token: $ACCESS_TOKEN"
# → the order, as GET /v1/orders/{id} returns it
```

It never trusts anything the shopper sends: it only triggers a lookup through
HitPay's API, at most once every 3 seconds per payment, however often it's
called. It needs the same access as viewing the order.

### How payments are confirmed

- A webhook is only accepted with a valid HitPay signature (forged ones get
  `401`). Even then, we ask HitPay's API for the payment's real state and act on
  that, never on the webhook's contents.
- If a webhook goes missing, a background check asks HitPay again about payments
  still pending after two minutes.
- HitPay's checkout expires together with the order, so nobody can pay for an
  order whose stock was already released.
- If money arrives anyway for an expired or cancelled order, the order takes its
  stock back and becomes `paid`, as long as the stock is still there. If it's
  sold out, or the amount is wrong, or the order was already paid, the order gets
  a `review_reason` and shows up under `GET /v1/admin/orders?needs_review=true`
  for staff to refund or restock. Refunds are done in the HitPay dashboard for
  now.

### Payments outside the shop

Cash or a bank transfer? Staff mark the order paid:
`POST /v1/admin/orders/{id}/mark-paid`. This works with or without HitPay set
up. With `[payments] adapter = "none"`, it's the only way orders get paid.
An expired or cancelled order takes its stock back the same way; if that stock
has sold out, the request is refused with `409` and code `stock_sold_out`, and
the order is left as it was (restock and try again, or cancel and refund).

**Payment errors your storefront should handle:**

| Status | `code` | Meaning |
|---|---|---|
| 422 | `payments_disabled` | the shop has no online payments set up |
| 409 | `order_not_payable` | the order isn't awaiting payment any more (paid, expired, cancelled) |
| 502 | `payment_provider_error` | HitPay couldn't be reached or refused the request; try again |

## Email

The shop emails customers when they **place an order** and when their
**payment is received**. Emails are sent by the background worker from a
queue in the database. They go out within a few seconds, survive restarts,
and are retried with growing delays (30 s, 1 min, 2 min… up to an hour, 8
attempts) if the mail server is down.

Out of the box the `log` adapter only writes emails to the log. To really send
them, configure SMTP:

```toml
[mail.transactional]
adapter = "smtp"
host = "smtp.gmail.com"
port = 587
security = "starttls"            # "tls" for port 465; "none" only for a local test server
username = "orders@example.com"
password = "..."                  # better: GNK__MAIL__TRANSACTIONAL__PASSWORD
from = "Kuih Shop <orders@example.com>"
reply_to = "hello@example.com"    # optional
timeout_secs = 30                 # optional; 30 unless you change it
```

A send that takes longer than `timeout_secs` (connecting included) is given
up on and retried like any other failure, so a mail server that stops
answering can't hold up the emails queued behind it. The server may have
accepted the email just before it went quiet, so a retry can, rarely, deliver
it twice.

If the `[mail.transactional]` section is there but `adapter` is missing, the
app refuses to start. That way a typo can't silently stop customer emails.

### With Google Workspace

Two ways to send through Workspace:

- **Simplest: an app password.** Use (or create) a mailbox such as
  `orders@yourdomain`, turn on 2-Step Verification for it, create an app
  password in its Google Account (Security → App passwords), and use
  `host = "smtp.gmail.com"`, `port = 587`, that address as `username`, and the
  app password as `password`. Google limits this to about 2,000 emails a day per
  mailbox, plenty for order emails.
- **SMTP relay** (Admin console → Apps → Google Workspace → Gmail → Routing →
  SMTP relay service) with `host = "smtp-relay.gmail.com"`. It has higher limits
  and can authenticate by your server's IP address. Use it if you outgrow app
  passwords.

Don't send marketing newsletters through Workspace: Google's limits and rules
are made for person-to-person mail. Marketing gets its own transport later.

### DNS records (Cloudflare)

Without these, your emails will often land in spam. In Cloudflare → your domain →
DNS, add (all **DNS only**, not proxied):

| Type | Name | Content | Purpose |
|---|---|---|---|
| TXT | `@` | `v=spf1 include:_spf.google.com ~all` | SPF: Google may send for your domain. If you already have an SPF record, add `include:_spf.google.com` to it rather than adding a second one. |
| TXT | `google._domainkey` | *(generated in Admin console → Apps → Google Workspace → Gmail → Authenticate email)* | DKIM: signs your emails. After adding it, press **Start authentication** in the Admin console. |
| TXT | `_dmarc` | `v=DMARC1; p=none; rua=mailto:dmarc@yourdomain` | DMARC: tells receivers what to do with failures and sends you reports. Tighten to `p=quarantine` once reports look clean. |

Check the result by sending yourself an order email and opening "Show original"
in Gmail: SPF, DKIM and DMARC should all say `PASS`.

### Trying it locally

`docker compose --profile mail up` starts **Mailpit**, a local inbox that catches
every email. Uncomment the `GNK__MAIL__…` lines in `compose.yml`, and read the
emails at http://localhost:8025.

## Deployment

### Single droplet / any Docker host
Copy the repo (or just `compose.yml` + `Dockerfile`) to the server and run
`docker compose up -d --build`. Change the Postgres password in `compose.yml`
first, or point `GNK__DATABASE__URL` at a managed database (e.g. DigitalOcean
Managed Postgres) and remove the `postgres` service.

The container is ~65 MB, runs as a non-root user, and stops cleanly on
`docker stop`: in-flight requests finish first. With local image storage,
images live in the `media` volume; back it up along with the database.

### Using a released image
Every release publishes an image to the GitHub Container Registry, so a server
doesn't need to build from source:

```
ghcr.io/dyeoh/gnerkulfloot:0.2.3    # exact version
ghcr.io/dyeoh/gnerkulfloot:0.2      # latest patch of 0.2
ghcr.io/dyeoh/gnerkulfloot:latest
```

Pin an exact version in production and read [CHANGELOG.md](CHANGELOG.md)
before upgrading. Versions follow [semver](https://semver.org): while we're on
`0.x`, a minor bump (`0.2` → `0.3`) can contain breaking changes to the API,
config or database. `gnerkulfloot --version` prints the running version.

### Kubernetes
[`deploy/k8s/`](deploy/k8s/) holds plain manifests: a Deployment with the right
probes, a Service, an autoscaler that runs between 2 and 10 pods on CPU, and a
budget that keeps one of them through a node drain. Copy `secret.example.yaml`,
fill it in, then `kubectl apply -k deploy/k8s`.

Two settings stop being optional once there is more than one pod. Storage must
be `s3`, because the `local` adapter writes to a single pod's filesystem and an
image uploaded through one pod 404s from the others. And `trusted_proxies` must
name the pod CIDR, or per-IP rate limiting counts the ingress controller rather
than the shopper and everyone shares one bucket. Both are set in
[`deploy/k8s/configmap.yaml`](deploy/k8s/configmap.yaml) with the reasoning
beside them.

The replica count does not affect correctness: stock is reserved with a
conditional `UPDATE` inside the order transaction, so two pods racing for the
last unit still produce exactly one sale. Migrations are safe to run from many
instances at once.

### Bare metal with systemd *(planned)*
Coming with the deployment phase: a hardened systemd unit, Caddy and nginx
load-balancer configs, and a DigitalOcean Load Balancer recipe.

## Development

You need Rust 1.95 or newer (`rust-version` in Cargo.toml) and Docker.

```sh
# A throwaway Postgres for tests
docker run -d --rm --name gnk-pg -e POSTGRES_PASSWORD=postgres -p 5432:5432 postgres:17-alpine
export DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres

cargo install sqlx-cli --version ^0.9 --no-default-features --features postgres,rustls   # once
sqlx migrate run                             # compile-time query checks need the schema
cargo test                                   # each DB test gets its own fresh database
cargo fmt && cargo clippy --all-targets -- -D warnings

just setup                                   # once: git hooks, no merge commits
just check                                   # everything CI checks, before you push
```

`just` is [just](https://just.systems); the hooks and the checks are
described in [AGENTS.md](AGENTS.md#6-before-you-commit).

After adding or changing a SQL query, run `cargo sqlx prepare -- --all-targets`
and commit the `.sqlx/` folder. That's what lets Docker builds check queries
without a database.

To try the `s3` storage adapter without a cloud account, `docker compose --profile s3 up`
starts a local S3-compatible bucket (SeaweedFS). `compose.yml` has the matching
`GNK__STORAGE__*` settings commented out, ready to switch on.

To run the server locally against that database:

```sh
GNK__DATABASE__URL=$DATABASE_URL cargo run
```

Before changing code, read [AGENTS.md](AGENTS.md). It explains the design
decisions, naming conventions and patterns the codebase follows.

## Troubleshooting

- **Customers don't get emails**: check the log for `job failed; will retry`
  and its error. `535 … Username and Password not accepted` means the app
  password or username is wrong. Emails that keep failing are kept in the `jobs`
  table with `failed_at` and `last_error` set. If emails arrive but go to spam,
  check the [DNS records](#dns-records-cloudflare).
- **Orders stay `pending_payment` after paying**: check the webhook is
  registered in HitPay for `payment_request.completed` and is reachable from the
  internet. Logs show `webhook signature is missing or wrong` (and HitPay sees
  `401`) when `payments.webhook_salt` isn't that endpoint's salt. Even without
  webhooks, the background check confirms payments within a few minutes.
- **`payment_provider_error` when starting a payment**: the logs show HitPay's
  answer. Usually a wrong `api_key`, or a sandbox key with `sandbox = false` (or
  the reverse).
- **Checkout says `shipping_unavailable`**: no zone covers the address, or the
  zone has no active rate in the order's currency for that parcel weight. Check
  `GET /v1/admin/shipping/zones`.
- **Orders expire before they're paid**: raise
  `checkout.payment_window_minutes`. Expired orders have already released their
  stock, so place a new order rather than reviving the old one.
- **Images upload but don't show on the storefront**: the image URLs are built
  from `storage.public_base_url`. With `local` storage and a storefront on
  another domain, make it absolute (`https://api.example.com/media`). With
  `s3`, check that the URL is publicly readable: open one in a private browser
  window.
- **Upload returns 415**: the file isn't a JPEG, PNG, WebP or GIF, whatever its
  name or Content-Type says.
- **Upload returns 413**: the file is larger than `server.body_limit_bytes`
  (10 MiB by default).
- **A product doesn't appear in the shop**: it must be `active`, have at least
  one active variant, and have a price in the currency being requested.
- **Everyone gets rate-limited at once behind a load balancer**: the app sees
  the proxy as the client. Add the proxy's address range to
  `server.trusted_proxies`.
- **Lost the setup token**: run `gnerkulfloot setup-token`, or restart the app
  and check the log again.
- **Locked out of the only admin account**: wait out the lockout, or create
  another admin from the server with `gnerkulfloot admin create`.
- **`missing field database` (or `url`) on startup**: no database URL was found. Set
  `GNK__DATABASE__URL` or `[database] url` in your config file.
- **`/readyz` returns 503**: the app is running but can't reach Postgres. Check
  the URL, the network/firewall, and that the database is up.
- **The browser says "blocked by CORS policy"**: add your storefront's exact
  origin (scheme + host + port) to `server.cors_origins`.
