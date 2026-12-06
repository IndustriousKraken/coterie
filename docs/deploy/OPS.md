# Operations Guide

Reference for operators running Coterie in production. Covers things
that aren't obvious from reading the code, with a focus on what breaks
when you change something.

For first-time setup:

- `DEPLOY-DIGITALOCEAN.md` — fresh DigitalOcean droplet end-to-end (Ubuntu)
- `DEPLOY-AWS.md` — fresh EC2 + EBS (or Lightsail) end-to-end (Ubuntu)
- `DEPLOY-ALPINE.md` — Alpine Linux with OpenRC (any provider)
- `MIGRATION.md` — moving Coterie between hosts (DO ↔ AWS, Ubuntu ↔ Alpine, etc.)
- `RESTORE.md` — restoring from a backup
- `SETUP.md` — staging environment with GitHub Actions deploys

---

## `session_secret` rotation

`COTERIE__AUTH__SESSION_SECRET` is Coterie's master application secret.
It's used as the key-derivation input for three things:

1. **Login sessions** (`src/auth/mod.rs`). Sessions are actually stored
   server-side with a random 32-byte token, so rotating the secret
   **doesn't invalidate sessions on its own** — they live in the
   `sessions` table and are looked up by hashed token.
2. **CSRF tokens** (`src/auth/csrf.rs`). Stateless HMAC tokens. A key
   derived from `session_secret` signs every token. Rotating the secret
   invalidates **every outstanding CSRF token** — any form submitted
   while the user is mid-flow returns 403; the user reloads and tries
   again.
3. **Encrypted settings** (`src/auth/secret_crypto.rs`). The SMTP
   password (and any future secret stored in `app_settings` with
   `is_sensitive = 1`) is encrypted at rest with a key derived from
   `session_secret`. Rotating the secret makes existing ciphertext
   **unreadable** — the admin has to re-enter the value through the
   settings UI, where it gets re-encrypted with the new key.

### Safe rotation procedure

1. **Collect anything you'll need to re-enter.** Log into the admin
   portal first and note the SMTP provider credentials (or grab them
   from your provider's dashboard). You'll paste these back in after
   the rotation.

2. **Generate a new secret.**
   ```bash
   openssl rand -hex 32
   ```
   (Or anything with >=32 bytes of entropy.)

3. **Edit `.env` and restart the service.**
   ```bash
   sudo systemctl restart coterie
   ```

4. **Expect these symptoms during the transition window:**
   - Any user with an open form in a browser tab: their next submit
     returns 403 (bad CSRF token). Reloading the page fixes it.
   - Outbound email temporarily silent: the encrypted SMTP password
     can't be decrypted. Coterie's `DynamicSender` falls back to log
     mode, and the admin email settings page shows an amber "can't
     decrypt" banner.

5. **Re-enter the SMTP password** via `/portal/admin/settings/email`.
   Coterie re-encrypts it under the new secret. The next outbound email
   (any test message, verification link, reminder, etc.) will succeed.

### When NOT to rotate

- Routinely. There's no "expiration" on session_secret — rotate only
  in response to a known or suspected exposure (former admin's laptop,
  stolen backup, git leak, etc.).
- Without access to the SMTP credentials. You'll need to paste them
  back after rotation.

### What session_secret is NOT

- Not used to sign session cookies. Session cookies contain a random
  token that's looked up server-side; there's no signing.
- Not used for password hashing. Passwords use Argon2id with per-user
  salts — rotating the secret doesn't invalidate anyone's password.
- Not a Stripe key, not a webhook secret, not a DB encryption key at
  the storage layer. Only what's listed above.

---

## Backups

Coterie ships a backup script + systemd timer (`deploy/backup.sh`,
`coterie-backup.{service,timer}`) that:

- Runs daily at 03:30, producing **one bundle** per run: a `VACUUM INTO`
  database snapshot plus `uploads/` and `private-uploads/`
- Maintains 7 daily + 4 weekly + 12 monthly retention
- Optionally pushes each daily bundle to S3-compatible storage
  (DO Spaces, AWS S3, Backblaze B2, Cloudflare R2, Wasabi)

The wizard installs and enables the timer. On a deployment that
predates that, install it retroactively — see `RESTORE.md` §6. Check
which case you are in:

```bash
systemctl list-timers coterie-backup.timer
```

For an ad-hoc bundle (before an upgrade, say) run the same script:

```bash
sudo -u coterie bash /opt/coterie/deploy/backup.sh
```

Set `COTERIE_BACKUP_DIR` in `/etc/default/coterie-backup` to a
**separate volume** where the host has one — the default puts the
backups on the same disk as the data they protect. Restore procedure:
see `RESTORE.md` (`deploy/restore.sh <bundle>`).

**Test your backups.** A backup that's never been restored is a wish,
not a backup. Once a quarter, restore the latest bundle onto a
throwaway droplet and click through the portal — including an image and
a submission attachment, which is what a database-only backup would
have silently lost. Instructions in `RESTORE.md`.

---

## Log locations

Coterie writes to stdout / stderr; systemd captures those into the
journal:

```bash
sudo journalctl -u coterie -f       # tail live
sudo journalctl -u coterie --since "1 hour ago"
sudo journalctl -u coterie -u caddy  # alongside reverse proxy
```

### Authentication logs contain email addresses

Every outcome on the authentication surface emits a structured event —
`event=auth.login`, `auth.totp`, `auth.rate_limited`,
`auth.password_reset_requested`, and so on — with `outcome`, `member_id`,
`ip`, and a `reason` when denied. Filter on the fields rather than
grepping prose:

```bash
sudo journalctl -u coterie | grep 'event=auth.login'          # every login attempt
sudo journalctl -u coterie | grep 'reason=rate_limited'       # who hit the limiter
```

**These logs record the email address that was submitted**, including
addresses that match no member. Passwords, reset tokens, session tokens,
TOTP codes and recovery codes are never logged at any level, and an
identifier that isn't a syntactically valid email is replaced with a
placeholder (people type passwords into the email field).

The attempted address is there because "why can't this member sign in"
is not answerable without it — but it makes the log store personal data.
It inherits whatever retention and access controls that store already
has, which is worth checking **before** you ship logs off-box to a
hosted aggregator: journald on the host is one trust boundary, a
third-party log service is another. Set a retention window on the
journal (`SystemMaxUse` / `MaxRetentionSec` in `journald.conf`) if your
context calls for one.

Two lines to check at every startup:

- `Client IP: X-Forwarded-For / X-Real-Ip TRUSTED (…)` — how rate
  limiting keys callers, and whether that came from config or from
  inferring it off the base URL's scheme
- `Secure cookies: true (…)` — same, for the session cookie's `Secure`
  flag

If you instead see a warning about a **SINGLE SHARED BUCKET**, forwarded
headers are not trusted and every caller keys on `127.0.0.1`: a handful
of failed logins anywhere locks out the whole organization. Behind a
reverse proxy that sets `X-Forwarded-For`, set
`COTERIE__SERVER__TRUST_FORWARDED_FOR=true`.

Key log lines to watch for:

- `Billing runner started` — background job is alive
- `Dues reminders: N sent, M skipped` — reminder cycle finished
- `Email mode: log` — email is NOT going out, DB configured as log mode
- `Reminder send failed` / `SMTP send failed` — email send errors
  (details on the following line)
- `Invalid signature` (in Stripe webhook path) — webhook secret
  mismatch; regenerate in Stripe dashboard and update the admin email
  settings page

---

## Login lockout

Too many failed sign-ins lock an account out of login for a while. This
is intended behaviour, not a fault to be worked around: it is what stops
someone guessing a member's password over the network.

| Budget | Limit | Counted against |
| --- | --- | --- |
| Account | 5 failed attempts in 15 minutes | the email or username as typed (case and surrounding spaces ignored) |
| Address | failures against 20 distinct accounts in 15 minutes | the client address (for IPv6, its /64) |
| Second factor | 5 failed codes in 15 minutes | the member, on top of the account budget |

How it behaves:

- **Only failures count.** A successful sign-in spends nothing, and it
  clears nothing either.
- **While a budget is spent, the correct password is refused too.** The
  attempt is answered `429 Too many login attempts` before the password
  is looked at. That is the point of the limit: the submitted password
  *is* the guess, so a limiter that still checked it "in case it is
  right" would allow unlimited guessing. Refusing first caps an attacker
  at 5 passwords per account per 15 minutes however many addresses they
  use.
- **The window slides.** Each failure stops counting 15 minutes after it
  happened; nothing needs to be reset by hand.
- **Budgets live in memory.** They are not in the database and do not
  survive a restart.
- The same budgets cover the portal form (`/login`), the JSON API
  (`/auth/login`) and both second-factor steps, so switching surface buys
  no extra attempts.

The accepted cost: anyone who knows an account's email or username can
keep that account locked by failing five times every 15 minutes. The
account stays safe; its owner is inconvenienced. That trade was made on
purpose — see the doc comment on `CredentialLimiter` in
`src/api/state.rs`.

### When an admin is locked out

1. **Wait 15 minutes** after the last failed attempt, then sign in. If
   the failures were your own typos, this is all there is to it.
2. **Sign in with your other identifier.** The account budget is keyed
   on what was typed, so if your email is locked your username usually is
   not, and the reverse. This works from the portal login form, which
   accepts either.
3. **If someone is holding the account locked** (it relocks as soon as
   the window passes), restart the service from a shell on the host and
   sign in straight away:

   ```bash
   sudo systemctl restart coterie      # Alpine: rc-service coterie restart
   ```

   A restart empties every budget for everyone, attackers included, so
   follow it by finding the source and blocking it at the firewall or
   reverse proxy:

   ```bash
   sudo journalctl -u coterie --since "1 hour ago" | grep 'reason=rate_limited'
   sudo journalctl -u coterie --since "1 hour ago" | grep 'event=auth.login' | grep denied
   ```

   Each line carries the caller's `ip`.

A **password reset does not lift a lockout.** The reset itself works
while the account is locked (it has its own budget), but the new
password is refused until the window has passed. Reset only if you have
actually forgotten the password.

There is nothing to edit in the database, and no setting that turns the
limit off.

---

## Upgrading

Migrations are embedded in the binary (via `sqlx::migrate!`). Templates
are also compiled into the binary (askama). The runtime needs only:

- the `coterie` binary
- the `static/` directory (CSS / JS served by ServeDir)

To upgrade in place:

1. **Take a backup first.**
   ```bash
   sudo systemctl start coterie-backup.service     # one-shot
   ```
2. Deploy the new binary (and `static/` if it changed):
   ```bash
   sudo systemctl stop coterie
   sudo install -m 0755 -o coterie -g coterie \
       new-coterie /opt/coterie/coterie
   sudo rsync -a static/ /opt/coterie/static/
   sudo systemctl start coterie
   ```
3. Migrations run during startup. If startup fails, the service stays
   down and the DB is left in its prior state. Check
   `journalctl -u coterie -n 100`.
4. New settings arrive with safe defaults, so nothing here blocks the
   upgrade — but a few want an operator value afterwards. Currently:
   `org.signup_url` (Settings → Organization). It holds the absolute URL
   of your public join page and gates the login screen's "create a new
   account" link; empty (the default) renders no link at all. Coterie
   hosts no signup page of its own — `/public/signup` is the POST-only
   API your public site submits to, not a page a browser can open.

### `coterie-provision` is fetched per update, not installed

`/opt/coterie/coterie-provision` does not exist on a normal install, and
nothing places it there. That is expected, not a broken install.

The update logic lives in the `coterie-provision update` binary, and
`deploy/update.sh` bootstraps it: it downloads the **latest stable**
`coterie-provision` release asset, verifies it (see the next section),
and execs it from a temp directory that is removed when the run ends.
Fetching it per run is
the point — the update logic is always current, even when you are pinning
Coterie itself to an older tag with `--tag`.

So `release-deploy.sh` on an existing install resolves in this order:

1. `/opt/coterie/coterie-provision`, then a `coterie-provision` on `PATH`
   — used only if you deliberately put one there;
2. otherwise `deploy/update.sh`, which fetches one. The script says so on
   stdout when it takes this route, so an operator who *did* install a
   binary can see that it was not the one used.

`update.sh` is a bash script and is exec'd directly, honouring its
shebang. Running it under `sh` on Debian (where `/bin/sh` is dash) fails
with `trap: bad trap` — `tests/deploy_script_interpreter_test.rs` keeps
any caller in this repo from doing that.

### Release authenticity: checksum, and attestation when `gh` can check

Every download is checked against the `.sha256` published beside it.
That shows the download is intact; it does not show who built it, since
the checksum sits in the same release as the tarball.

Each release tarball also has a signed build-provenance attestation,
recorded by the release workflow. `update.sh`, `provision.sh`,
`release-deploy.sh` and `coterie-provision update` verify it with
`gh attestation verify <tarball> --repo IndustriousKraken/coterie` when
the host has a `gh` that can:

- **No usable `gh`** (not installed, older than 2.49, or not logged in):
  the update proceeds on the checksum and prints one line —
  `NOTICE: authenticity of <tarball> NOT verified (checksum only): …`.
- **`gh` can check and the attestation verifies:** `attestation verified`.
- **`gh` can check and it does not verify:** the update stops before
  anything on the host changes.

To turn verification on: install GitHub CLI 2.49 or later from
<https://cli.github.com> — Debian 13's own `gh` package is 2.46 and has
no `attestation` command — and run `sudo gh auth login` (the scripts
run as root).

A release cut before attestations were introduced has none, which is
indistinguishable from a replaced asset. To install or roll back to one
on a host where `gh` checks, say so explicitly:

```bash
sudo COTERIE_ALLOW_UNATTESTED=1 bash /opt/coterie/deploy/update.sh --tag v1.0.26
```

### `deploy/` tracks the installed release

`coterie-provision update` refreshes `/opt/coterie/deploy/` from the
release it installs, so the ops scripts beside the binary are the ones
that shipped with it. It names every script it changed in its output.

- **A locally-modified script is preserved.** Where update replaces a
  script it first copies the current contents to `<name>.prev` beside it
  — the same convention as `coterie.prev` for the binary. If you had
  pinned a local edit to `backup.sh`, it is at `backup.sh.prev`; re-apply
  it or restore it from there.
- **A file you added that the release doesn't carry is left alone.**
  Scripts are copied one by one, not by replacing the directory.
- **A refreshed systemd unit is NOT activated.** Update writes inside
  `/opt/coterie` only; it never touches `/etc/systemd/system` and never
  runs `systemctl enable` or `daemon-reload`. A newer
  `deploy/coterie-backup.timer` on disk changes nothing about what is
  running. An instance provisioned before the backup timer existed still
  installs it once by hand — see `RESTORE.md` §6 — and
  `systemctl list-timers coterie-backup.timer` tells you which case you
  are in.

Before this, `deploy/` was only ever written on first install: an
instance updated for months kept the scripts from the release that
provisioned it, so `RESTORE.md` could name a `restore.sh` that was not on
the box.

### Update reports host discrepancies, and does not fix them

Because a refreshed unit file is not an activated one, `update` finishes
by checking whether the host is actually in the state the release it just
installed expects — starting with whether the units under `deploy/` are
enabled — and printing what it found:

```
Host state this release expects but did not find:
  - coterie-backup.timer ships with this release but is not enabled on this host.
      sudo cp /opt/coterie/deploy/coterie-backup.timer /etc/systemd/system/ && sudo systemctl daemon-reload && sudo systemctl enable --now coterie-backup.timer
Reported only — this update enabled, started, and reloaded nothing.
```

- **It reports; you resolve.** Update runs no `systemctl enable`, `start`,
  or `daemon-reload` on your behalf — it only asks `is-enabled`. Enabling
  a unit you deliberately switched off, on a host whose layout it cannot
  see, is not a call an update gets to make. Run the printed command if
  the finding is one you want fixed.
- **Silence means nothing was found.** There is no header and no
  all-clear line on a conformant host; the section appearing at all is
  the signal. If you see nothing here, every unit the release ships is
  enabled.
- **A finding never fails the update.** `update` exits zero either way —
  the update itself succeeded. Nothing here is a reason to stop trusting
  the exit code.
- **A check that can't tell says nothing.** If the host query itself
  cannot run (no systemd, for instance), no finding is reported rather
  than a guessed one.

This exists because `coterie-backup.timer` shipped in a release, was
never enabled on an instance provisioned before the wizard installed it,
and no backup ran for months — while `VERSION` reported a current release
and the scripts sat beside it looking installed.

### The install tree belongs to root

Root runs what is in `/opt/coterie` — `update.sh`, `restore.sh`, the
binaries, the unit files it copies into `/etc/systemd/system` — so the
`coterie` account must not be able to write any of it:

| Path | Owner | Mode |
|------|-------|------|
| `/opt/coterie` and everything in it | `root:root` | not group/world-writable; binaries and `deploy/*.sh` 0755 |
| `/opt/coterie/.env` | `root:coterie` | 0640 |
| `/var/lib/coterie` (database, uploads, backups) | `coterie:coterie` | 0750 |

Installs made before this rule had the whole tree owned by `coterie`.
`coterie-provision update` moves it to root on the next update, before
it writes anything into the tree, and says so only where it leaves
something alone: a data, uploads or backup directory *inside* the tree
(the older `/opt/coterie/data` layout) stays with `coterie` and is
named in the output. If the ownership could not be set, the update
still succeeds and the report above names it:

```
Host state this release expects but did not find:
  - /opt/coterie/deploy and 12 more under /opt/coterie not owned by root:root, or group/world-writable. Root runs what is in this tree; the coterie account must not be able to change it.
      sudo /opt/coterie/deploy/set-ownership.sh
```

`deploy/set-ownership.sh` applies the same rule by hand, and is what to
run after copying anything into `/opt/coterie` yourself.

Rollback isn't automated. If a release introduces problems:

1. Restore the previous binary
2. Restore the pre-upgrade DB snapshot (see `RESTORE.md`)
3. Restart

Forward-compatible migrations are the norm; rollback is an escape
hatch, not a routine.

---

## CI/CD workflow settings

### Repository settings that are not in the repository

Two GitHub repository settings are load-bearing and live only in the
web UI, so they are recorded here. Both were applied **2026-08-13** and
are deliberate; restore them if the repository is ever recreated or
forked into a new home.

**Settings → Actions → General → Workflow permissions:**

1. **Default `GITHUB_TOKEN` permissions: Read repository contents.**
   Every workflow here declares its own `permissions:` block, and those
   declarations are what the workflows rely on. This setting is the
   floor beneath them: a workflow added later without a block is
   harmless rather than fully privileged.
2. **"Allow GitHub Actions to create and approve pull requests": off.**
   A workflow approving a pull request defeats review by the account
   that runs the workflow.

Nothing in the repository can verify or restore these — they are
account-side state. If you are auditing, read them in the UI.

### Action pins are verified, not just pinned

Every third-party action is pinned to a full commit SHA with the
version in a trailing comment. GitHub resolves the SHA and never reads
the comment, so a pin that says `# v3.0.2` while pointing somewhere
else looks correct forever. The `Verify action pins` job in `ci.yml`
runs `scripts/verify_action_pins.py`, which resolves each claim against
the upstream repository:

- a **tag** claim must equal the tag's commit (annotated tags are
  dereferenced first);
- a **moving** claim — written `# <ref> branch …` or `# <ref> moving …`,
  the marker in second position, such as `dtolnay/rust-toolchain`'s
  `# stable branch — moving ref, pinned 2026-07-09` — must only *exist*
  upstream. The marker is positional so a tag comment that merely mentions
  a branch keeps the stronger equality check.
  Equality is the wrong assertion there: the branch advances by design,
  and this one is force-pushed, so the pinned commit is neither its head
  nor an ancestor of it while still being present in the repository;
- no action may appear at two different SHAs across the workflows.

When it fails, it names the file, line, and reference. A failure is
either a stale comment (fix the comment or the SHA) or a pin that never
pointed where it claimed (read the upstream history before touching
anything).

### The staging deploy transfers files itself

`deploy.yml` rsyncs over SSH in a `run:` step rather than handing the
deploy key to a third-party action — the same key opens a host where
the next commands run `sudo rsync` into `/opt/coterie`, `sudo install`
into `/etc/systemd/system` and `systemctl restart`.

The transfer lands in `~deploy/coterie-incoming/`; root copies it into
`/opt/coterie` as `root:root` and runs `deploy/set-ownership.sh`. The
deploy user owns nothing under `/opt/coterie` and needs the sudoers
rules in `SETUP.md` §4 — a host set up before this change must have
them replaced before its next deploy.

**`SSH_KNOWN_HOSTS` must exist before the deploy can succeed.** The
workflow pins the remote host key instead of accepting whatever host
answers, and fails closed with a message naming the secret if it is
unset. Produce it from a machine that can reach the deploy host:

```bash
ssh-keyscan staging.example.com          # or the IP in REMOTE_HOST
```

Paste the full output into Settings → Secrets and variables → Actions →
`SSH_KNOWN_HOSTS`. A host's public key is not itself secret; it is a
repository secret only because the value has to come from somewhere a
workflow run cannot reach. Re-run `ssh-keyscan` and update the secret if
the host is rebuilt — a rebuilt host presents a new key and the deploy
will refuse to connect until the secret matches.

### Verifying a deploy after changing the deploy workflow

Nothing in CI reaches real infrastructure, so confirm it once by hand
after a change to `deploy.yml` lands:

1. Actions → **Deploy to Staging** → **Run workflow** (`workflow_dispatch`).
2. On the host, confirm the files arrived and are root's (`.env` is
   `root:coterie`, `data/` is `coterie`'s):
   ```bash
   ls -la /opt/coterie
   ```
3. Confirm the service came back up on the new binary:
   ```bash
   systemctl status coterie
   ```
   Look for `active (running)` and a start timestamp from the deploy.

---

## Routine maintenance

- **Audit log size**: prunes automatically based on
  `audit.retention_days` (default 365). Set lower if you want
  smaller backups.
- **Sessions**: expired rows are deleted hourly by the background
  cleanup task.
- **Orphaned uploads**: event/announcement delete handlers delete the
  file. If you notice accumulation in `data/uploads/`, something
  upstream wasn't going through the proper handler — check your
  integrations.
