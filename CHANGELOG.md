# Changelog

All notable changes to Coterie are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project aims to follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

This file is the **source of truth for release bodies**: the release workflow
publishes the section whose header matches the tag being released (see
`.github/workflows/release.yml`). Once a version's tag is published, its section
is **immutable** — fix mistakes in a later version's notes, never by rewriting a
released section. Only `[Unreleased]` is ever ahead of every tag; everything
under a version header is accurate for that version forever.

<!--
Release convention (performed at release prep by a maintainer / the
autocoder's changelog generator, NOT by ordinary changes):

  1. Rename the `## [Unreleased]` header to `## [vX.Y.Z] — YYYY-MM-DD`
     (em-dash, ISO date), keeping its Added/Changed/Fixed entries.
  2. Add a fresh empty `## [Unreleased]` section above it.
  3. Commit, THEN tag that commit `vX.Y.Z` — so the tagged commit carries
     its own finalized entry and the release body is sourced from it.

Sections are ordered newest-first. Use the Keep a Changelog subheads:
Added / Changed / Deprecated / Removed / Fixed / Security.
-->

## [Unreleased]

### Changed

- `SECURITY.md`: states at the top, in the Rewards section and beside the self-hosting note that rewards are paid only to current members of The Neon Temple; reports from anyone else are welcome and credited. One acknowledgment now links to the reporter's GitHub profile.

## [v1.0.28] — 2026-12-12

### Added

- **Email addresses can be changed.** A member changes their own from the profile page: they enter the new address and their current password, a link is mailed to the new address, and the change takes effect when they open it while signed in and press Confirm. An administrator can edit the address on the member's page; that takes effect on save, the new address is marked unverified and mailed a link to verify it. Either way the old address is told, links already mailed to it (password reset, verification) stop working, the change is written to the audit log, and the member's Stripe customer is updated with the new address. Previously the field was read-only everywhere and a change needed direct database access.

### Changed

- `SECURITY.md`: an issue that is already fixed or already public in this repository when a report arrives is not eligible for a reward. The acknowledgments section now names the people who have reported issues.
- **A recurring event keeps the visibility it was created with.** On a session of a series the Visibility field is shown but cannot be edited, for "this occurrence" and for "this and all future occurrences" alike, and a request that tries is refused. To change who can see a series, end it and create a new one. A one-off event is unaffected. A series whose sessions already differ is left as it is.
- Opening a verification link for an account that is not waiting on approval now says "Your email address has been verified." It said an administrator would review the account.

### Fixed

- A submission's preferred date/time must be in the future. A time that had already passed was accepted; it is now refused on create and on edit, and the date picker no longer offers earlier times (#174).
- Recurring events: a session added to a running series, a restored session and a session whose override is removed now copy the nearest earlier session. They copied the first session of the series, so a change made with "edit this and future" (title, location, price) was lost on every session created after it.

### Security

- **Classes.** A class is offered, listed and seated by each session's own visibility. The public class page, the confirmation email and the Checkout line item describe a class from its public sessions only, and a class is publicly enrollable when at least one session is public. A visitor or member is shown, and enrolled in, only the sessions they are allowed to see: a guest the public ones, a member everything except admin-only ones, an admin all of them. The same holds when a pass is paid for, when an admin records or comps an enrollment, and when new sessions are added to a running class. Seats already held are left as they are, and a refund still releases every seat the enrollee holds.
- Dependencies: `lettre` 0.11.26 and `serde_json` 1.0.157, which fix published advisories (RUSTSEC-2026-0665 to 0669 for `lettre`; RUSTSEC-2026-0649, 0650 and 0659 for `serde_json`).

## [v1.0.27] — 2026-12-06

This release follows a full security review of the application and its deployment tooling. The Security entries say what now happens; the detail behind them will be published as advisories once instances have had time to update. **Read "Changed" before updating** — several defaults are stricter.

### Security

- **Sign-in and two-factor.** Enrolling in two-factor authentication asks for the account password and is refused on an account that is already enrolled. A one-time code is accepted once. Second-factor and step-up prompts are limited per account as well as per address. Changing two-factor settings, or changing or resetting a password, ends the member's other sessions and pending sign-ins; a new password-reset link retires earlier ones. The sign-in handlers accept requests only from the instance's own origin (the JSON API also accepts the configured CORS origins).
- **Signup and guest registration.** `POST /public/signup` answers the same way whether or not the address already has an account, and a guest's registration for an event or class takes effect only after they confirm it from an emailed link. Usernames follow one rule everywhere they are created.
- **Payments.** A session of a class sold by pass can only be joined through the pass. A saved-card dues payment extends membership by the type that was paid for. Late failure and expiry events leave a settled payment alone. The renewal runner no longer charges a Suspended or Pending member; it cancels the scheduled renewal and records that in the audit log. Public donations are always recorded against a public donor. Checkout, card-setup and saved-card endpoints are rate limited, and IPv6 clients are limited by /64.
- **Integrations.** A stored UniFi or SMTP password is only ever sent to the destination it was saved for. The UniFi client verifies TLS, requires `https` and follows no redirects. Discord posts cannot mention anyone. Alerts about rejected webhook signatures are throttled and the endpoint limits repeated failures per address.
- **Browser protections.** The security headers are sent on every route, including the portal. Scripts run only with a per-request nonce, fragments loaded by HTMX carry no scripts, forms may only post to the instance and Stripe Checkout, and no third-party script host is allowed. Authenticated pages are sent `Cache-Control: no-store`.
- **Admin and uploads.** The general settings page saves only its own keys, with types checked and a 30-day floor on audit retention. Non-public uploaded images need a member in good standing, and the large upload buffer applies only to upload routes (and, on admin upload routes, only for admins).
- **Logging.** The request log records the path without the query string, the default level is `info`, and email mode `log` records only the envelope unless debug logging is on.
- **Calendar feed.** Members-only events in the public iCal feed carry a derived identifier and no creation or modification times.
- **Deployment.** The install tree is owned by root and the service account owns only its data directory. Release tarballs carry a signed build-provenance attestation, which the install and update scripts verify when a recent `gh` is present. The `seed` binary is no longer shipped and is removed on update. `restore.sh` refuses an archive containing anything other than files and directories. The Tailwind binary used at build time is pinned by checksum.
- **Dependencies.** Updates `sqlx` to 0.9 and `rusqlite` to 0.43 (bundled SQLite 3.54.1, RUSTSEC-2026-0459) and `utoipa-swagger-ui` to 10 (`zip` 9.9, six advisories). The remaining advisories all sit under `async-stripe` 0.39 and are waived in CI with their reasoning; one of them depends on the host, see the emSign entry under Added.

### Added

- `coterie-provision install` and `update` now end with a warning when the server's certificate store trusts an emSign root, and print the commands that remove it. Private keys for emSign intermediate certificates are public, and the TLS library behind Coterie's Stripe client (rustls-webpki 0.101, through `async-stripe`) cannot reject them (RUSTSEC-2026-0382), so on a server that still trusts those roots, someone able to intercept its traffic to Stripe could impersonate Stripe. Debian 13 trusts them today. The tool changes nothing itself, because the certificate store is system-wide. On Debian and Ubuntu: `sudo sed -i 's|^mozilla/emSign|!mozilla/emSign|' /etc/ca-certificates.conf && sudo update-ca-certificates && sudo systemctl restart coterie`.
- A notifications settings page (`/portal/admin/settings/notifications`) with a switch per notification kind and channel, a choice of who receives admin email, and several notifications that were previously never sent.
- A failed or unfinished admin event or announcement submission is kept as an incomplete draft, listed above both admin lists, instead of being lost.
- Open submissions carry a Withdraw action on the My Submissions list.

### Changed

- **The server refuses to start on an example `session_secret`.** If `COTERIE__AUTH__SESSION_SECRET` is still one of the values from `.env.example` or the deploy guides, set a real one (`openssl rand -hex 32`) before updating; the update's health check rolls back otherwise. A secret shorter than 32 bytes logs a warning. Note that changing the secret invalidates stored integration credentials and two-factor seeds, which then need re-entering.
- **UniFi: TLS is verified and `http://` controllers are refused.** A controller with a self-signed certificate stops working until "Accept invalid certificates" is turned on in the UniFi settings.
- **Signup API.** `POST /public/signup` returns 201 with the same body for a new and for an already-registered address, and the body no longer contains `member_id`. A registered address is emailed a notice instead. A taken username is still a 409. Front ends must not read `member_id` or tell the visitor an account was created; "check your email" is the accurate message.
- **Guest registration API.** `POST /public/events/:id/register` and `POST /public/series/:id/enroll` now send a confirmation email and reserve nothing until the guest follows the link (`/register/confirm`). At most five such emails go to one address per hour.
- **Usernames** may contain only letters, digits, `.`, `_` and `-`. Existing accounts are untouched; sign-in with something shaped like an email address looks the account up by email first.
- **Logging.** Without `RUST_LOG` the level is now `info`. To see whole email bodies in email mode `log`, set `RUST_LOG=coterie=debug`.
- **Install layout.** `/opt/coterie` becomes root-owned on update; the service account keeps `/var/lib/coterie`. Anything you run as the service account that writes into the install tree needs moving.
- **Update output.** `update.sh` prints a notice when it could verify only the checksum (no `gh`, or one older than 2.49), and `coterie-provision` ends by listing anything on the host it expects and did not find. Neither stops the update. `COTERIE_ALLOW_UNATTESTED=1` installs a release cut before attestations existed.
- **Calendar subscribers** may see members-only events once as new entries, because their identifiers changed.
- **Stripe webhook.** `checkout.session.async_payment_succeeded` and `checkout.session.async_payment_failed` are handled; `docs/deploy/STRIPE-SETUP.md` lists them. Existing endpoints need no change while Checkout is card-only.
- Login lockout after repeated failures is intended behaviour and is now documented, with its budgets and the recovery steps, in `docs/deploy/OPS.md`.
- A refused full-page form (types, finance, member fields, events, announcements) comes back as the whole page with the error and everything that was typed, instead of a bare fragment. An upload over the 12 MB limit gets a readable 413 page.
- Building from source needs Rust 1.94 or newer.

### Fixed

- Signup checkout failed with Stripe's "Not a valid URL" on any instance that had never changed the Stripe "Redirect URLs" settings: their seeded values were the paths `/payment/success` and `/payment/cancel`, and Stripe requires full URLs. Those values are now blank (the portal's own payment pages are used), a stored value that is not a full URL is ignored, and the settings form refuses one. Instances with full URLs set are unaffected.
- The sign-in, two-factor and first-run setup forms now show the server's reason for a refusal ("Invalid username or password", "Your account is awaiting admin approval.") in the form. They showed a generic "An error occurred" notice for every refusal.
- A signup that has not finished is told at sign-in what it is waiting on. In pay-at-signup mode an unverified account is pointed to its verification email and an unpaid one back to the join form; both were told "awaiting admin approval".
- Dues reminders are no longer sent to members on a Stripe-managed subscription. Coterie holds no saved card for them, so the reminder told them their card on file was no longer valid.
- An uploaded image is fully written to disk before it is reported saved; a failed write is now reported.
- The Docker image builds again and includes its static assets.

## [v1.0.26] — 2026-12-05

### Security

- Fulfils a Stripe Checkout only once the session reports it paid. Coterie credited dues, event seats and class passes on `checkout.session.completed` alone; with a delayed-notification payment method enabled on the Stripe account (ACH Direct Debit, SEPA, bank transfer) that event arrives days before the money does, and a debit that later failed left the benefit in place. Checkout sessions are now created for cards only, as saved-card setup already was, a completed-but-unpaid session grants nothing, and the two settlement events (`checkout.session.async_payment_succeeded` / `async_payment_failed`) are handled. Instances whose Stripe account accepts only cards were not affected.

## [v1.0.24] — 2026-08-20

### Security

- Updates `h2` to 0.4.18, taking the fix for RUSTSEC-2026-0258 (unbounded empty DATA frames) in the application's own HTTP stack. The advisory's other hit — `h2` 0.3, reached through `async-stripe`'s `hyper` 0.14 — has no fixed 0.3.x release and is waived explicitly, with the same recorded reasoning and revisit date as the other `async-stripe` findings: that `h2` is used there as an outbound HTTP/2 client to Stripe, so the frames the advisory concerns would have to arrive from a hostile peer. Coterie terminates no TLS and serves no HTTP/2 itself.

## [v1.0.23] — 2026-08-15

### Fixed

- Fixes `release-deploy.sh` failing with `trap: 26: bad trap` and deploying nothing on an existing install. The script executed the bash `update.sh` under `sh` — `dash` on Debian — which discarded the shebang that says which interpreter the file needs; it now runs the file directly. Falling back to the bootstrap path is also announced rather than silent, since it means the hardened `coterie-provision update` path was unavailable, and `coterie-provision` is now present on an installed instance so that path is actually taken.
- Fixes the dashboard's Recent Payments listing abandoned-checkout rows that the Payments page hides — a member saw a `Failed` entry for money that was never taken, clicked through, and found it gone. The settled-only rule is now a property of every member-facing payment list rather than of one route, and the filter runs before the five-row limit, so a member with several abandoned checkouts still sees their completed payments. Admin views are unchanged and still show every status.

### Security

- Runs CI workflows least-privileged and verifies every action pin. `ci.yml` and `deploy.yml` previously ran third-party actions with a `GITHUB_TOKEN` that could write to the repository; each workflow now declares the scope it needs, the repository default is read-only, and workflow approval of pull requests is off. CI additionally checks that each `uses:` reference is a full commit SHA and that it resolves to the tag its decorative `# vX.Y.Z` comment advertises, dereferencing annotated tags. The deploy step performs its rsync over SSH directly instead of handing an SSH key for a root-equivalent host to somebody else's action; the same files reach the same host by the same protocol.
- Clears the outstanding RustSec advisories, mostly by deleting dependencies that were never used. `sqlx` was declared with its default features, which pulled the MySQL and Postgres drivers into a SQLite-only application; removing them deletes `rsa` — and its Marvin timing advisory, for which no fixed version exists — entirely. `ammonia`, the sanitizer that makes member-authored Markdown safe to serve publicly, moves to a fixed version, and the three `rustls-webpki` findings in `async-stripe`'s old TLS stack are waived individually, each naming the advisory, why it is unreachable here, and a date to look again. No database, TLS, or sanitizer behavior changes.

## [v1.0.22] — 2026-08-14

### Added

- Adds Markdown rendering for event descriptions, through the same shared pipeline and the same safe subset announcements already use, so the formatting organizers were already typing stops leaking as literal asterisks onto the marketing calendar, the registration page, and the Open Graph preview a shared link renders as. `GET /public/events` now carries a server-rendered, server-sanitized `description_html` alongside the raw description, matching `/public/announcements`, and the event editor finally says Markdown is supported. Stored descriptions are untouched — they simply begin rendering.
- Adds a host conformance report to `coterie-provision update` — after an update completes, it names each way the host differs from the state the installed release expects, along with the command that resolves it. The first check is whether the units a release ships are enabled; the backup timer shipped in a release, was never enabled on an instance provisioned before the wizard installed it, and no backup ran for months while everything on disk looked current. Update still enables, starts, and installs nothing, never fails on a conformance finding, and prints nothing at all when the host conforms.

### Changed

- Migrates to `rand` 0.9 across all ten call sites that generate a secret — email and reset tokens, TOTP secrets, recovery codes, CSP nonces, bulk-import passwords, and provisioning secrets. Behavior is deliberately identical (the same OS-seeded thread-local CSPRNG, the same lengths), and the requirement now states the property — 256 bits from a cryptographically secure, OS-seeded generator — rather than naming a function of a crate version that an upstream rename can invalidate. A test asserts the property so a substitution that merely compiles cannot pass silently.

### Fixed

- Fixes credential rate limiting counting successes, which let an admin lock themselves out of production with five consecutive *successful* logins and no wrong password. Only failed attempts now consume budget, and the primary budget keys on the account being attempted rather than the IP address, so a handful of mistyped passwords at a venue no longer locks out everyone sharing that NAT address — and a correct second factor no longer spends a second slot. A separate per-address budget still catches sustained abuse, evaluated on how many distinct accounts a source is failing against rather than on raw failure count; the five-failures-in-fifteen-minutes threshold is unchanged, denials look identical either way, and password recovery keeps its own budget.
- Fixes a refunded membership payment leaving in place the dues it bought. Event fees released their seat and class passes cancelled their enrollment, but refunded dues moved neither `dues_paid_until` nor the member's status, so the member stayed Active on money the organization had given back — and on the production instance the renewal runner then charged one such member again, reading a window a refund should have retracted. Both refund paths (the admin route and the out-of-band `charge.refunded` webhook) now retract exactly the extension that payment granted and record it in the audit log. Partial refunds still raise an admin alert rather than adjusting the window, and the alert now says so; existing refunded-but-unretracted rows need an operator decision and are not migrated.

### Security

- Puts Rust dependencies on a scheduled update cadence and adds a RustSec advisory check to CI. `dependabot.yml` declared only `github-actions`, so nothing scheduled cargo updates and the cargo PRs that did appear sat for weeks; updates are now grouped into one pull request per week (major bumps stay ungrouped), and every build consults the advisory database against the lockfile, so a known-vulnerable transitive crate fails the build instead of waiting to be noticed. Routine `lettre` and `quinn-proto` bumps landed over the same window and had already cleared two of the seven findings the first run reported. Auto-merge is not enabled — dependency updates land by the same review as everything else.

## [v1.0.21] — 2026-08-05

### Added

- Adds change notifications for a companion public website. A site rendering Coterie's public events and announcements could previously only learn about a change by polling, which put a floor on how long a mistaken publication stays up after an admin retracts it; Coterie now emits update, delete, and visibility-change signals alongside the existing creation ones and posts a signed notification to a configured endpoint. Retraction is delivered synchronously and its outcome shown to the admin who clicked unpublish, and every event and announcement admin page gets a per-item resend control as the retry. The notification that leaves the host carries only the kind, the id, and what happened — never item content — so a receiver reads content from the public API or not at all. Without a configured URL nothing is sent and nothing changes.

### Changed

- Refreshes `deploy/` on `coterie-provision update`, so the ops scripts beside a binary are the ones that shipped with it rather than whatever release first provisioned the box — a production instance was found running v1.0.20 beside scripts four months stale, holding a `backup.sh` that did not back up uploads and no `restore.sh` at all, while `VERSION` and the files looked equally current. A replaced script is preserved as a sibling rather than overwritten, matching the `.prev` convention the binary swap uses, and update reports which scripts changed. Update still installs, enables, and starts nothing: an instance provisioned before the wizard installed the backup units still needs them enabled once.

### Fixed

- Fixes the shareable registration pages, `/events/:id/register` and `/classes/:id/register`, charging a signed-in member the guest price. Both built their page as though every visitor were anonymous, so a member following the link from Discord filled in the guest form and paid guest pricing against a guest attendee row rather than their own account — a real Stripe charge, undone only by manual admin work per person. The pages now resolve an existing session and register a member as themselves at the member price, without a bot challenge or a name and email the system already has, and say so when they already hold a seat. A genuinely anonymous visitor sees the same guest form as before, with a login link that now returns them to the registration page instead of stranding them on their dashboard.
- Fixes an event dropping out of every "upcoming" list the moment it starts instead of when it ends — the portal events list, the dashboard, `/public/events`, and every subscribed calendar client lost the event while it was happening and people were still walking in. The predicate now has one home in the domain rather than three separate implementations, and an event with no recorded end time stays listed for two hours after its start, since a missing end means unknown rather than immediate. Reminders, the "can this class still be bought" check, and the occurrence cancel/override controls stay start-based, and past events remain excluded from the default listing.

## [v1.0.20] — 2026-07-31

### Added

- Adds a backup that actually protects a deployment — a run now bundles the vacuumed database together with both upload roots into one timestamped archive, a new `deploy/restore.sh` verifies a bundle and restores it (stopping the service, moving current state aside rather than deleting it, fixing ownership, and integrity-checking the database), and provisioning installs and enables the backup timer so a fresh install is protected by default. Existing deployments still need the units installed once; the deploy docs and `RESTORE.md` — which now covers uploads — carry the step.

### Changed

- Splits four oversized source units — the public API handlers, the duplicated event create/update multipart parsing, the Stripe JSON test fixtures, and `coterie-provision`'s installer — with no change to any route, the OpenAPI document, the CLI surface, or a test assertion. The single visible effect: the admin event-edit form now reports an invalid start time with the same alert the create form uses.

### Security

- Refuses member class enrollment on an `AdminOnly` class. `POST /portal/api/series/:id/enroll` was the one member registration endpoint the previous `AdminOnly` fix missed, so posting a series id directly seated the member on every future admin-only occurrence and, on a priced class, disclosed its title to them on a Stripe checkout page; it now answers with the same "Class not found" fragment an unknown id produces. An org that expects members to enroll in a recurring class should set that series to `MembersOnly`.

## [v1.0.19] — 2026-07-31

### Security

- Stores private submission attachments under a separate uploads root that no public route is mounted on, so `GET /uploads/:filename` cannot reach an attachment regardless of what the database says. The previous denylist failed open — an attachment became public whenever its row went away (replaced on edit, submitter deleted, a failed cleanup, or the window between writing the file and committing the row). Existing attachments are migrated, and member-only event images now fail closed too: the route asks whether a file is known public rather than whether it is known private.
- Neutralizes spreadsheet formula injection in the finance tax-prep CSV export. Its description, counterparty, category, and account columns carry attacker-supplied text — a public donor's name and email, or any member's profile name — and are now written with the same formula-neutralizing writer the member roster and audit-log exports already use.

## [v1.0.18] — 2026-07-31

### Added

- Adds security logging across the authentication surface — failed and successful logins, TOTP outcomes, password-reset requests and completions, password-policy rejections, and rate-limit trips now emit structured log events, so "why couldn't this member log in?" is answerable. Account-state changes (password changed or reset, TOTP enabled or disabled, recovery codes regenerated) also write audit-log rows. The log distinguishes unknown email from wrong password from inactive account; the HTTP response does not. Passwords, reset tokens, session tokens, and TOTP codes are never logged.
- Adds an optional `org.signup_url` org setting. The portal login page's "create account" link now renders only when it is set, and points at the organization's own join page; previously it pointed at a POST-only JSON API, so following it downloaded a 405 error body as a file.

### Changed

- States the maximum password length in bytes rather than characters, and reports what was submitted — a non-ASCII password was previously refused for exceeding a character count it had not exceeded. The enforced ceiling is unchanged; password fields now show it before submission rather than after.

### Fixed

- Fixes failed logins locking a member out of password recovery. `/forgot-password` now has its own rate-limit budget instead of sharing the login budget, so five wrong passwords no longer block the reset that fixes them. The TOTP second factor still shares the credential budget.
- Fixes `POST /reset-password` returning `200` for a rejected reset — a bad, expired, or already-used token, or a password failing policy — which made a refused reset indistinguishable from a successful one in logs and monitoring. The rendered page is unchanged.
- Fixes the portal surface producing no request logs at all: the tracing layer was applied before the API and web routers were merged, so portal requests, including every rate-limit rejection, were invisible to the application.
- Fixes a series-wide delete stranding guests' paid registration fees. A series that was free for members but priced for guests passed the refund-before-delete guard, so the delete kept the guests' money and cascaded away the roster recording who was owed it; the refusal is now driven by outstanding completed event-fee payments rather than by the member price column.
- Refuses to sell a class pass when no session of the series remains — the sale previously charged the full pass price and seated the buyer on nothing. Flat pricing is otherwise unchanged, and the admin at-the-door and comp path is deliberately exempt.
- Fixes a horizon-window flake in the recurring-series tests that failed CI only on certain weekdays, and requires horizon-extension tests to derive their bounds from the materializer horizon rather than the wall clock.

### Security

- Makes the first-run setup gate fail closed. The unauthenticated, CSRF-exempt `POST /setup` read a database error on its "has an admin already been created?" check as "this is a fresh install", so anyone who could make that one query fail — by exhausting the connection pool, or during any write-lock contention — could mint a second full administrator on a live instance. An errored check now refuses, as does a process that has already observed an admin.
- Hides `AdminOnly` events from the member portal. Every member could previously see admin-only events in full on the events list and dashboard, and RSVP to them; those surfaces and the RSVP/cancel endpoints now apply the visibility level, and admins still see everything. An org using `AdminOnly` as a scheduling marker will find those events disappear from members' lists; attendance rows already written against them survive on the admin roster.
- Bounds `full_name` on the member profile-update endpoint at 200 characters, trimmed and non-empty, matching public signup. An authenticated member could otherwise store a megabyte-long or blank name, which then rendered on the admin member list, every event and class roster, the member CSV export, and outbound email.

## [v1.0.17] — 2026-07-27

### Added

- Adds paid events — an admin can put a member price on an event, and registering routes through Stripe Checkout instead of a plain RSVP: the seat is claimed before the payment starts, capacity is enforced for paid events, and a refund releases the seat (deleting a paid event refunds every paid attendee first, and refuses to delete if a refund fails). Each paid event gets an admin roster showing payment state, with at-the-door and comped recording; event fees are recorded as their own payment kind, so event revenue is separable in billing.
- Adds public registration for paid events — a separate guest price and a "guest registration may happen at all" toggle, plus a shareable Coterie-hosted registration page at `/events/:id/register` that can be pasted into a post or newsletter. The page is protected by the bot challenge, the money rate limiter, and a public-visibility check, offers members a login for member pricing, and never attaches a guest to an existing member's account; the public events feed now carries a registration URL and guest price for registerable events.
- Adds series passes for paid classes — one payment enrolls an attendee in every remaining session of a bounded recurring series ("six Tuesdays, $120"), with capacity counted across the class rather than per night. Pricing is flat (joining late costs full price, cancelling refunds in full), attendance is materialized per occurrence so rosters, check-in, reminders, and iCal keep working unchanged, and cancelling a single occurrence is not a refund event.

## [v1.0.16] — 2026-07-24

### Added

- Adds bot-challenge (Turnstile) configuration to the admin settings page — provider, secret key (encrypted at rest), and timeout are stored in the database like the Stripe and Discord integrations, so an operator can turn the captcha on or rotate its key from the portal instead of editing a file on the server, and the change takes effect without a restart. The environment-variable configuration is retired.
- Adds owner actions on terminal submissions — a member can delete their own `withdrawn` or `declined` submission (removing its attachment), and re-open a `withdrawn` one back to `submitted` for revision and resubmission; a `declined` submission is not re-openable.

### Changed

- Shows members only settled payments (`Completed` and `Refunded`) in their Payments history, so abandoned checkouts no longer fill it with `Pending`/`Failed` rows. Admin payment views still show every status, and a genuinely failed renewal still surfaces through the dues-status pill and reminder emails.

### Security

- Requires a verified email before payment-mode signup reaches Stripe — signup now creates the pending member and sends the verification email, and the Stripe customer and Checkout session are created only when that link is clicked. This closes the card-testing path where an unauthenticated request ran a stolen card through the org's live Stripe in one hop; the abandoned-checkout retry requires verification too, and legitimate members click one link before paying.

## [v1.0.15] — 2026-07-22

### Added

- Adds an opt-in date range (`from`/`to`) to `GET /public/events`, so the public marketing calendar can show a month's past events; the default response and iCal subscriptions stay upcoming-only.

## [v1.0.14] — 2026-07-22

### Fixed

- Fixes the wrong date showing on the dashboard payment view.

## [v1.0.13] — 2026-07-21

### Security

- Stops the public `/uploads/:filename` route serving submission attachments, so a private submission PDF can no longer be fetched by guessing its filename — it is reachable only through its authorization-gated download route.

## [v1.0.12] — 2026-07-21

### Added

- Adds a "Submissions" link to the admin navigation (shown only when member proposal submissions are enabled), so admins can reach the submission review and promotion page.

## [v1.0.11] — 2026-07-21

### Added

- Adds Markdown rendering for admin announcements — bodies authored in Markdown now render as sanitized HTML in the member portal, the public marketing site, and the RSS feed, making the form's "Markdown formatting is supported" hint true.
- Adds member proposal submissions (off by default) — when enabled, members can submit talk or session proposals with an optional PDF attachment for admin review, and an accepted submission can be promoted to an event; reviewer decisions are audited.

### Security

- Stops `GET /public/announcements` exposing internal announcement fields — the author's member ID, internal timestamps, and scheduling fields — to anonymous callers; the endpoint now returns a purpose-built public projection.

## [v1.0.10] — 2026-07-17

### Fixed

- Fixes the Events page returning an error when "Show past events" is checked; the checkbox value could not be parsed, so ticking the box broke the events list.
- Fixes the dashboard's Upcoming Events widget showing a registered event as a non-interactive "Attending" label, so members can now cancel an RSVP directly from the dashboard.

## [v1.0.9] — 2026-07-16

### Fixed

- Fixes first-run setup reporting success even when activating the initial admin failed — the new admin was left unable to log in and setup could not be retried, locking the organization out; the failure now surfaces instead of being swallowed.
- Fixes "Remember me" breaking login — checking the box made the login request fail to deserialize, so valid credentials were rejected whenever it was ticked.
- Fixes the Announcements page returning an error when "Show all" is checked; the checkbox value could not be parsed into the list filter.
- Fixes the event RSVP/cancel toggle only updating after a manual page refresh, because the first swap detached its HTMX target.

## [v1.0.8] — 2026-07-14

### Added

- Adds a published security disclosure and bug-bounty policy (`SECURITY.md`), documenting scope, safe harbor, and how to report vulnerabilities.

### Fixed

- Fixes event past/upcoming status being off by the org's UTC offset — an event could show as "past" hours before it actually started on the admin event list and detail, series-occurrence rows, and the member events list; status is now computed from the event's true instant rather than its raw wall-clock time.

## [v1.0.7] — 2026-07-13

### Fixed

- Rejects public signups that target a deactivated membership type.

### Security

- Stops the login and money rate limiters (and the bot-challenge client IP) trusting a spoofable, client-supplied `X-Forwarded-For` value; the client IP is now taken from the trusted proxy hop instead of the left-most header entry, so it can no longer be rotated per request to evade the limiters.
- Closes a timing side-channel in the payment-mode signup retry that let an attacker distinguish a pending-unpaid signup email from other addresses by response latency alone.
- Rate-limits public signup in approval mode (previously rate-limited only in payment mode), curbing mass account creation and verification-email abuse.
- Stops `GET /public/events` from exposing internal fields — the organizer's member ID and internal timestamps — to anonymous callers.

## [v1.0.6] — 2026-07-11

### Added

- Adds org-defined custom member fields, so an org can capture attributes Coterie doesn't model (external profile IDs, a rank, a committee) as structured data instead of free-text notes, without hardcoding columns.

## [v1.0.5] — 2026-07-11

### Added

- Wires up the admin member Quick Actions — the "Send Password Reset" and guarded "Delete Member" buttons now work instead of returning a 404.

## [v1.0.4] — 2026-07-11

### Changed

- Auto-enrolls paid signups in auto-renewal, and reuses the member's open session when they retry a pending signup.

## [v1.0.3] — 2026-07-11

### Added

- Adds pay-at-signup — in payment mode a signup returns a Stripe checkout and activates the member as soon as payment completes, instead of waiting for manual approval.
- Adds a public `GET /public/membership-types` endpoint, so join forms can list the org's real membership types instead of a hardcoded slug that drifts from the database.
- Adds a working administrator toggle to the member-edit form, replacing the non-functional "ADMIN" notes convention that granted no access.
- Adds portal configuration for Stripe and UniFi, so operators can add or rotate them from the admin UI instead of editing `.env` and restarting.
- Adds import of Stripe payment history and saved cards when migrating from an existing billing system.
- Adds a semiannual (6-month) billing period.

### Fixed

- Fixes event times displaying off by the org's UTC offset on the public site and calendar feeds (the admin portal was already correct), and stops evening events being dropped early from upcoming lists.
- Fixes scheduled announcements publishing at the wrong time (the same timezone bug).
- Fixes financial statements bucketing dues by UTC instead of the org's tax year.
- Fixes Stripe subscription cancellation reporting a false "upstream error" when the cancellation actually succeeded.
- Fixes payment lists showing the row-creation date instead of the actual payment date.
- Sets CORS for the configured marketing domain during provisioning, so the marketing site's calls to the public API are no longer discarded by the browser.
- Fixes admin dropdowns not working under the Alpine CSP build.
- Fixes the admin member-edit "Save Changes" button doing nothing inside a nested form.
- Fixes admin settings boolean toggles being unsavable.
- Fixes admin list tables clipping the Actions column on wide rows.
- Fixes the saved-cards list not refreshing after changes, and adds a cancellation confirmation.
- Tolerates partially-configured UniFi and Discord integrations instead of failing.
- Sends the subscription receipt email only after dues are extended.
- Raises the provisioned Caddy request-body limit from 1 MB to 12 MB so larger uploads succeed.

### Security

- Caps the maximum accepted password length.

## [v1.0.2] — 2026-06-30

### Fixed

- Fixes subscription webhooks marking a payment "Completed" before extending the member's dues — a transient failure during dues extension could leave the payment completed but the dues never extended (the Stripe retry short-circuited on the already-completed row); the handler now extends dues first, so a retry recovers.

### Security

- Bounds the length of the public signup email, username, and full-name fields on the unauthenticated signup endpoint.

## [v1.0.1] — 2026-06-26

### Added

- Adds a first-run admin bootstrap CLI (`create_admin`), so the initial administrator can be created from the server instead of racing to claim the unauthenticated `/setup` page after a fresh deploy.
- Adds the `coterie-provision` wizard, which takes a clean Debian host to a running, TLS-terminated Coterie install in one guided pass.
- Adds a Stripe test mode with a guided switch to live keys, so operators can verify payment wiring before taking real charges.
- Hardens the update path (`coterie-provision update`) with a pre-swap database snapshot and a post-restart health check that rolls back a release which fails to come up.
- Adds version awareness — the instance reports its own version and shows admins an "update available" banner when a newer stable release exists.
- Adds per-occurrence exceptions for recurring events — cancel or override a single occurrence without changing the rest of the series.
- Adds expense tracking, so orgs can record outgoing costs alongside income in Coterie.
- Adds audit-log entries for basic-type and membership-type admin changes.

### Fixed

- Fixes the CSRF layer rejecting every browser-facing login, 2FA, password-reset, and first-run-setup POST.
- Fixes a panic during web login when creating the session.
- Fixes panics when truncating multi-byte UTF-8 text in admin announcement and member views.
- Fixes recurring-event occurrence indexes drifting after an occurrence is cancelled, which could misalign later occurrences.
- Fixes three error-handling bugs in the `coterie-provision` wizard.

### Security

- Enforces 2FA on the JSON login endpoint — a TOTP-enrolled member is no longer issued a session without completing the second factor.
- Makes TOTP verification fail closed and rate-limits the second-factor step on both the web and JSON login flows.
- Invalidates a member's other sessions when they change their password.
- Neutralizes spreadsheet formula injection in admin CSV exports.
- Claims scheduled payments atomically, closing a double-charge race.

## [v1.0.0] — 2026-05-21

### Added

- Adds automated event reminder emails — members who RSVP now receive a reminder before each event, with a configurable lead time (`events.reminder_lead_hours`, default 24 hours).
- Adds scheduled announcement publishing — admins can set a future publish time on an announcement, and a background runner publishes it automatically when that time arrives.
- Adds bulk member CSV export — admins can download the full member roster as a CSV file.
- Adds bulk member CSV import — admins can create members in bulk from a CSV, including optional billing-migration columns (paid-through date, Stripe customer and subscription IDs, join and email-verification dates) for onboarding from an existing billing system.
- Adds operator alerts for failed Coterie-managed renewals — a terminal auto-renew charge failure now dispatches an admin alert (email and/or Discord) rather than only writing a log line.

### Changed

- Caches the post-setup "an admin exists" check, eliminating a database query that previously ran on every non-static request.

### Removed

- Removes three unused saved-card JSON endpoints (`GET /api/payments/cards`, `DELETE /api/payments/cards/:id`, `PUT /api/payments/cards/:id/default`); the portal UI and Stripe.js card flows are unaffected.
