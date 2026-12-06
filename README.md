# Coterie

> **These docs track the latest development version.** If you're running an
> older release, see that release's notes on the
> [Releases page](https://github.com/IndustriousKraken/coterie/releases) — or
> browse the repository at your version's tag — for documentation matching your
> build. The running version is shown in the portal footer and at `GET /health`.

Coterie is a secure, lightweight member-management system for small-to-medium
clubs, groups, and organizations. It is the source of truth for who is in your
group and who is not: it tracks membership status, collects dues and donations
through Stripe, manages events and RSVPs, publishes announcements, and gives
members a self-service portal — without the complexity of enterprise software.

It runs as a single Rust binary backed by SQLite, serves its own admin and
member portal, and exposes a small public API your existing website can call
for signups, events, and announcements.

## Deploy

On a fresh Debian 13 host, as root:

```bash
curl -sfL https://raw.githubusercontent.com/IndustriousKraken/coterie/master/deploy/provision.sh \
    -o /tmp/provision.sh
sudo bash /tmp/provision.sh
```

The wizard prompts for your org name, portal domain, first admin credentials,
and which integrations to enable (Stripe / Discord / UniFi / Caddy), then leaves
Coterie running under systemd with the first admin created and (optionally)
Caddy serving with TLS. It is idempotent — re-running it detects existing state
and prompts before overwriting.

For unattended installs (IaC / CI), every prompt has a matching
`COTERIE_PROVISION_<NAME>` env var and `--flag`. Run
`coterie-provision install --help` after the bootstrap downloads the binary, or
read the source at [`deploy/coterie-provision/`](deploy/coterie-provision/).

Deploying somewhere other than Debian, or prefer to drive each step yourself?
See the [deployment guides](#deployment-guides) below.

## Update

To update an existing instance, on the server as root:

```bash
curl -sfL https://raw.githubusercontent.com/IndustriousKraken/coterie/master/deploy/update.sh \
    -o /tmp/update.sh
sudo bash /tmp/update.sh                 # update to the latest stable release
sudo bash /tmp/update.sh --tag v1.2.3    # pin, or roll back, to a specific tag
```

`update.sh` is a thin bootstrap: it downloads the `coterie-provision` binary,
verifies its checksum, and hands off to `coterie-provision update`, which does
the work in testable Rust.

The update downloads a **prebuilt release** — nothing is ever compiled on the
server — and **snapshots the database automatically** (a SQLite `VACUUM INTO`
copy) before applying anything. It then swaps the binary, restarts the service,
and runs the `/health` smoke test; if the new version fails to come up healthy
it **rolls back to the previous binary** automatically. With no `--tag` it
resolves the latest **stable** release (prereleases are skipped); `--tag <vX.Y.Z>`
pins an exact tag for a specific version or a rollback. It is idempotent —
re-running when you're already on the target version does nothing — and it never
modifies your `.env` or the live database (beyond the pre-update snapshot it
creates).

> If a database migration ran before a failed health check, binary rollback
> alone won't undo the schema change — restore the pre-update snapshot the run
> printed (under `/var/lib/coterie/`) over the live database. Migrations are
> forward-only.

## Run locally (development)

```bash
# First-time setup (downloads Tailwind CLI, builds CSS)
make setup

# Copy and configure environment
cp .env.example .env   # then edit .env with your values

# Seed the database with test data (optional, clears existing data)
make seed

# Run the server
make dev
```

The server runs at <http://127.0.0.1:8080>. Run `make help` to see all targets
and `cargo test --features test-utils` to run the full suite.

### Test credentials (seeded data)

| User | Email | Password | Role |
|------|-------|----------|------|
| Admin | admin@coterie.local | admin123 | Admin |
| Alice | alice@example.com | password123 | Active member |
| Bob | bob@example.com | password123 | Active student |
| Charlie | charlie@example.com | password123 | Expired |
| Dave | dave@example.com | password123 | Pending |

### Testing Stripe locally

Add your Stripe test keys to `.env` (gitignored):

```
COTERIE__STRIPE__ENABLED=true
COTERIE__STRIPE__SECRET_KEY=sk_test_...
COTERIE__STRIPE__WEBHOOK_SECRET=whsec_...
```

Stripe delivers payment confirmations by webhook, which can't reach `localhost`
directly. The [Stripe CLI](https://docs.stripe.com/stripe-cli) tunnels them to
your local server — in a separate terminal:

```bash
stripe listen --forward-to localhost:8080/api/payments/webhook/stripe
```

It prints a signing secret (`whsec_...`); use that as `WEBHOOK_SECRET` above and
leave it running while you test checkout. On a deployed server with a public URL
you register the webhook in the Stripe dashboard instead and the CLI isn't
needed. Full walkthrough: [`docs/deploy/STRIPE-SETUP.md`](docs/deploy/STRIPE-SETUP.md).

## How it works

Coterie uses a dual-frontend architecture that separates your public website
from member management:

```
┌─────────────────────┐         ┌──────────────────────┐
│  Public Website     │         │  Management Portal   │
│  (your static site) │         │  (HTMX + Alpine.js)  │
├─────────────────────┤         ├──────────────────────┤
│ • Marketing pages   │         │ • Member dashboard   │
│ • Event calendar    │         │ • Admin panel        │
│ • Announcements     │         │ • Payment management │
│ • Signup form       │         │ • Profile editing    │
└──────────┬──────────┘         └──────────┬───────────┘
           │                                │
           ▼                                ▼
     Public APIs                     Protected APIs
           │                                │
           └────────────┬───────────────────┘
                        │
                 ┌──────▼──────┐
                 │   Coterie   │
                 │   Backend   │
                 └─────────────┘
```

- **Public website** — your existing site (any technology) calls Coterie's
  public APIs to show events and announcements and to accept signups.
- **Management portal** — the admin and member interface, server-rendered with
  HTMX and served by Coterie itself. This is the only admin surface.
- **Coterie backend** — a single Rust binary serving both, backed by SQLite.

See the [documentation index](docs/README.md) for all guides, and
[ARCHITECTURE.md](docs/ARCHITECTURE.md) for integration examples and the
surface-by-surface security model.

**Stack**: Rust (Axum) · SQLite (WAL) · HTMX + Alpine.js portal · session auth
with Argon2id + TOTP 2FA · single-binary deploy behind Caddy.

## Features

- **Member management** — Active / Honorary / Expired / Suspended / Pending
  statuses; admin CRUD; bulk CSV import and export.
- **Payments** — Stripe Elements for one-time and saved-card payments;
  Coterie-managed auto-renew via scheduled charges (legacy Stripe-managed
  subscriptions still supported during migration); donations with optional
  campaign attribution; refunds with idempotency; member-facing receipts and
  tax-year summaries.
- **Events** — public / member-only visibility, RSVP tracking, configurable
  types, recurring series (weekly, monthly-by-date, ordinal-weekday) with
  single-occurrence edits and cancellations, iCal feed, and email reminders.
- **Announcements** — publish now or schedule for later; RSS feed; Discord push
  on publish.
- **Admin dashboard** — member / event / announcement editors; manual payment,
  waive, refund, and dues adjustment; billing dashboard; audit-log viewer;
  configurable types; settings UI.
- **Public API** — signup, donations, public event and announcement reads, RSS
  and iCal feeds; documented as OpenAPI at `/api/docs`.
- **Security** — session cookies (HttpOnly / Secure / SameSite); top-level CSRF;
  rate limiting on auth (failed attempts, per account) and money-moving
  endpoints (per IP); full audit logging;
  optional admin-mandatory 2FA.
- **Integrations** — Discord role sync by dues status (with email fallback);
  UniFi Access API client wired up; signed change notifications to a companion
  public website (see [`PUBLIC-SITE.md`](docs/deploy/PUBLIC-SITE.md)).

See [ROADMAP.md](docs/ROADMAP.md) and [TODO.md](docs/TODO.md) for what's planned next.

## Routes & endpoints

Browsers hitting `/` are redirected to login; `curl /` returns a JSON endpoint
listing; `GET /health` is the health check.

**Portal** (`/portal/*`, server-rendered):

| Route | Description |
|-------|-------------|
| `/login` | Login |
| `/portal/dashboard` | Member dashboard |
| `/portal/profile` | Profile, password, 2FA |
| `/portal/events` | View and RSVP to events |
| `/portal/payments` | Payment history and receipts |
| `/portal/admin/*` | Admin: members, events, announcements, payments, settings, audit |
| `/events/:id/register` | Public, shareable guest registration page (no login) |
| `/classes/:id/register` | The same page for a class sold by pass |
| `/register/confirm` | Where the confirmation link in a guest's email lands; pressing Confirm there registers them |

**Public API** (`/public/*`, for your website):

| Endpoint | Description |
|----------|-------------|
| `POST /public/signup` | Register a new member. Does not reveal whether an email is already registered: both cases answer `201` and the address is told by email |
| `POST /public/donate` | One-time donation (returns a Stripe Checkout URL) |
| `POST /public/events/:id/register` | Request a guest (non-member) event registration. Always answers "check your email": the guest confirms from an emailed link, and only then is registered or sent to Stripe Checkout |
| `POST /public/series/:id/enroll` | The same, for a pass to a class |
| `GET /public/events` | Public events (JSON or iCal); a registerable event carries `registration_url` + `guest_price_cents` |
| `GET /public/announcements` | Public announcements |
| `GET /public/feed/rss` | RSS feed |
| `GET /public/feed/calendar` | iCal calendar feed |

`/api/*` is intentionally narrow — just the Stripe webhook and the saved-card
(Stripe.js) endpoints. Admin actions live exclusively in the portal; see
[CLAUDE.md](CLAUDE.md) for the rationale.

## Deployment guides

For operators who want to drive each step, deploy on another platform, or run
day-to-day operations:

- [`DEPLOY-DIGITALOCEAN.md`](docs/deploy/DEPLOY-DIGITALOCEAN.md) — end-to-end DO
  droplet (Ubuntu, ~45 min)
- [`DEPLOY-AWS.md`](docs/deploy/DEPLOY-AWS.md) — EC2 + EBS or Lightsail (Ubuntu)
- [`DEPLOY-ALPINE.md`](docs/deploy/DEPLOY-ALPINE.md) — Alpine Linux + OpenRC (no
  Docker required)
- [`STRIPE-SETUP.md`](docs/deploy/STRIPE-SETUP.md) — wiring Coterie to a Stripe account
- [`PUBLIC-SITE.md`](docs/deploy/PUBLIC-SITE.md) — change notifications to a companion
  public website (the receiver contract)
- [`OPS.md`](docs/deploy/OPS.md) — operations reference (secret rotation, logs,
  upgrades, routine maintenance)
- [`MIGRATION.md`](docs/deploy/MIGRATION.md) — moving between hosts
- [`RESTORE.md`](docs/deploy/RESTORE.md) — restoring from a backup

A multi-stage [`Dockerfile`](Dockerfile) is provided for container deploys. The
provisioning wizard installs and enables the daily backup timer
([`deploy/backup.sh`](deploy/backup.sh),
[`coterie-backup.timer`](deploy/coterie-backup.timer)): each run bundles the
database snapshot **and** both upload roots into one archive, with optional
S3-compatible offsite copies. [`deploy/restore.sh`](deploy/restore.sh) puts a
bundle back — the same artifact is the migration artifact. A deployment made
before the wizard did this needs the timer installed once; see `RESTORE.md` §6.
