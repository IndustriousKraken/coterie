# Deploying Coterie on DigitalOcean

End-to-end walkthrough for running Coterie on a single DigitalOcean
droplet, with attached block storage for the database and DigitalOcean
Spaces (or any S3-compatible service) for offsite backups.

Target audience: an operator who has never deployed Coterie before.
Time to first running instance: about 45 minutes.

---

## What you'll have at the end

```
                       coterie.example.com
                                │
                                ▼
                       ┌────────────────────┐
                       │  DO Droplet        │
                       │  ┌──────────────┐  │
                       │  │   Caddy      │  │   (reverse proxy + TLS)
                       │  │   :443       │  │
                       │  └──────┬───────┘  │
                       │         │          │
                       │  ┌──────▼───────┐  │
                       │  │   Coterie    │  │   (systemd, :8080)
                       │  └──────┬───────┘  │
                       └─────────┼──────────┘
                                 │
                       ┌─────────▼──────────┐
                       │  Block storage     │   /var/lib/coterie
                       │  (durable, sized   │
                       │   to fit growth)   │
                       └────────────────────┘
                                 │
                                 ▼ daily 03:30
                       ┌────────────────────┐
                       │  DO Spaces         │   offsite backups
                       │  (or any S3-compat)│
                       └────────────────────┘
```

---

## 0. Prerequisites

- A DigitalOcean account
- The `doctl` CLI authenticated, OR comfort with the web console
- A domain (you'll point `coterie.example.com` at the droplet)
- A built Coterie binary (run `make release` locally) — or use the
  Docker image instead (see "Docker alternative" at the end)

---

## 1. Provision the droplet

Sizing is straightforward — Coterie is single-process, single-tenant,
SQLite, with a small memory footprint:

| Org size              | Droplet size        | Monthly cost (Apr 2026) |
| --------------------- | ------------------- | ----------------------- |
| < 200 members         | s-1vcpu-1gb         | ~$6                     |
| 200–2000 members      | s-1vcpu-2gb         | ~$12                    |
| > 2000 members        | s-2vcpu-4gb         | ~$24                    |

Region: pick one geographically near your members (lower latency on
the portal). Easiest: same region as your existing infrastructure.

Image: **Ubuntu 24.04 LTS** (or the latest LTS — these instructions
assume systemd and `apt`).

```bash
# Web console: Create → Droplets → Ubuntu 24.04 → s-1vcpu-2gb → SSH key.
# Or via doctl:
doctl compute droplet create coterie-prod \
    --image ubuntu-24-04-x64 \
    --size s-1vcpu-2gb \
    --region nyc3 \
    --ssh-keys "$(doctl compute ssh-key list --format ID --no-header | head -1)"
```

Wait ~30 seconds for it to boot, then note the public IP.

---

## 2. Attach block storage

Why separate block storage:
- Survives droplet rebuild (move volume to a new droplet, data is intact)
- Independent snapshot schedule
- Sized independently from the droplet — start small, grow as needed

**Sizing**: the SQLite file is small (a 5000-member instance with five
years of audit log is well under 1 GB). 10 GB gives massive headroom
for `data/uploads/` (event/announcement images), backups awaiting
upload, and growth. Start at 10 GB; resize later if needed (DO supports
online expansion).

```bash
# Web console: Volumes → Create → 10 GB, attach to coterie-prod.
# Or via doctl:
doctl compute volume create coterie-data \
    --size 10GiB \
    --region nyc3 \
    --fs-type ext4

doctl compute volume-action attach \
    "$(doctl compute volume list --format ID,Name --no-header | awk '/coterie-data/{print $1}')" \
    "$(doctl compute droplet list --format ID,Name --no-header | awk '/coterie-prod/{print $1}')"
```

---

## 3. SSH in, mount the volume

```bash
ssh root@<droplet-ip>

# Find the volume's device path. DO mounts volumes as /dev/sda
# (occasionally /dev/disk/by-id/scsi-0DO_Volume_coterie-data — the
# /dev/disk/by-id/ form is more stable and survives kernel renames).
ls -l /dev/disk/by-id/ | grep coterie
# scsi-0DO_Volume_coterie-data -> ../../sda

# Mount target
mkdir -p /var/lib/coterie

# Persistent mount via /etc/fstab. The `by-id` path avoids /dev/sdX
# races; `nofail` keeps boot from hanging if the volume is missing;
# `discard` enables online TRIM for the SSD; `noatime` skips access-
# time writes (SQLite makes many reads — writing atime back on every
# one is pointless I/O).
echo '/dev/disk/by-id/scsi-0DO_Volume_coterie-data /var/lib/coterie ext4 defaults,nofail,discard,noatime 0 2' \
    >> /etc/fstab

systemctl daemon-reload

mount -a

df -h /var/lib/coterie
# /dev/sda  9.8G  ...   /var/lib/coterie
```

`nofail` is important: if the volume detaches, the droplet still
boots and Coterie will fail with a clear "data dir missing" error
instead of dropping the host into emergency mode.

---

## 4. System packages

```bash
apt-get update
apt-get install -y --no-install-recommends \
    sqlite3 \
    ca-certificates \
    curl \
    debian-keyring \
    debian-archive-keyring \
    apt-transport-https

# Caddy (official repo — Caddy auto-renews TLS certs)
curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/gpg.key' \
    | gpg --dearmor -o /usr/share/keyrings/caddy-stable-archive-keyring.gpg
curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/debian.deb.txt' \
    | tee /etc/apt/sources.list.d/caddy-stable.list
apt-get update
apt-get install -y caddy

# AWS CLI (for backups to DO Spaces — Spaces is S3-compatible)
apt-get install -y awscli
```

---

## 5. Run the provisioning wizard

**Happy path — one command, end-to-end install.** The
`coterie-provision` binary (shipped in every GitHub Release) drives the
full first-deploy: apt packages, release-tarball download, `.env`
generation with a random session secret, first-admin bootstrap (via
`create_admin`), Caddyfile setup with the log-dir fix, and a final
smoke test against `/health`. The bash bootstrap below downloads the
binary, verifies its SHA-256, and execs into it.

```bash
# On the droplet, as root:
curl -sfL https://raw.githubusercontent.com/IndustriousKraken/coterie/master/deploy/provision.sh \
    -o /tmp/provision.sh
sudo bash /tmp/provision.sh
```

The wizard prompts for:
- Org name (used in emails / page titles)
- Portal domain (e.g. `coterie.example.com`)
- Marketing domain (optional second Caddy vhost)
- Org contact email (AdminAlert delivery target)
- First admin: email, username, full name, password (entered twice)
- Whether to enable Stripe / Discord / UniFi / Caddy + their credentials

When it finishes, Coterie is running under systemd, the first admin
exists in the DB (so `/setup` is unreachable from the moment the
service comes up), and Caddy is serving on 443 with TLS auto-
provisioned (assuming DNS is pointed at the box).

The wizard is idempotent — re-running detects existing `.env` /
Caddyfile / admin and prompts before clobbering.

You can pin a specific version:

```bash
sudo bash /tmp/provision.sh --tag v1.2.3
```

Or run fully non-interactive for IaC:

```bash
COTERIE_PROVISION_ORG_NAME="Your Org" \
COTERIE_PROVISION_PORTAL_DOMAIN="coterie.example.com" \
COTERIE_PROVISION_ADMIN_EMAIL="admin@example.com" \
COTERIE_PROVISION_ADMIN_USERNAME="admin" \
COTERIE_PROVISION_ADMIN_FULL_NAME="Admin User" \
COTERIE_PROVISION_ADMIN_PASSWORD="…" \
sudo -E bash /tmp/provision.sh -- --no-prompt
```

After the wizard completes, jump to "## 8. DNS + first login" below
(steps 6 and 7 are folded into the wizard).

---

### Manual fallback: release-deploy.sh

If you want to understand or override individual steps, the wizard
just composes existing infrastructure. The Coterie code itself can be
pulled with `release-deploy.sh` alone (it skips the .env / Caddyfile /
create_admin steps the wizard handles):

```bash
apt-get install -y curl python3 tar
curl -sfL https://raw.githubusercontent.com/IndustriousKraken/coterie/master/deploy/release-deploy.sh \
    -o /usr/local/bin/coterie-release-deploy
chmod +x /usr/local/bin/coterie-release-deploy
/usr/local/bin/coterie-release-deploy           # latest
/usr/local/bin/coterie-release-deploy v1.2.3    # pinned
```

You then need to write `/opt/coterie/.env`, run `create_admin`,
configure Caddy, and start the service yourself — see the original
walkthrough in this repo's history, or read
[`deploy/coterie-provision/src/install.rs`](coterie-provision/src/install.rs)
for the exact sequence the wizard performs.

---

### Fallback: build from source on the droplet

Only needed if you want to deploy a commit that hasn't been tagged
yet, or if you need to make local code changes:

```bash
# On the droplet:
apt-get install -y build-essential pkg-config libssl-dev git
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
source $HOME/.cargo/env
# Clone to /root (or anywhere on the real root disk). DO NOT use
# /tmp — on DO's Debian/Ubuntu images /tmp is mounted as tmpfs sized
# at half of RAM, and a release-mode Rust build will exhaust it
# mid-compile with "No space left on device" even though `df -h /`
# shows the root disk nearly empty.
git clone https://github.com/IndustriousKraken/coterie /root/coterie-build
cd /root/coterie-build
make release
mkdir -p /opt/coterie
cp target/release/coterie /opt/coterie/
cp -r static deploy /opt/coterie/
cp .env.example /opt/coterie/
cd /opt/coterie
bash deploy/install.sh
```

Building from source on a 1 GB droplet is painful (and 512 MB is
not enough). The release-tarball path above avoids this entirely.

---

### Fallback: rsync from your dev machine

```bash
# On your local machine, from the repo root:
make release      # builds target/release/coterie + static/style.css
rsync -avz --progress \
    target/release/coterie \
    static/ \
    deploy/ \
    .env.example \
    root@<droplet-ip>:/opt/coterie/

# Then on the droplet:
cd /opt/coterie && bash deploy/install.sh
```

---

## 6. (Skip if you used the happy path)

If you used the release-tarball path in step 5, `install.sh` has
already been run — skip to step 7. If you used one of the fallback
paths (build from source or rsync), run the installer now:

```bash
cd /opt/coterie
bash deploy/install.sh
```

The installer creates the `coterie` system user, sets up
`/var/lib/coterie/` (DB + uploads) and `/var/lib/coterie/backups/`,
and installs the systemd unit. It does not start the service —
`.env` isn't configured yet.

---

## 7. Configure `.env`

```bash
# root owns it; the coterie group may read it
install -m 0640 -o root -g coterie /opt/coterie/.env.example /opt/coterie/.env

# Generate session secret
SESSION_SECRET=$(openssl rand -hex 32)
echo "Session secret: $SESSION_SECRET"

# Edit .env
nano /opt/coterie/.env
```

Minimum changes from the example:

```
COTERIE__SERVER__BASE_URL=https://coterie.example.com
COTERIE__AUTH__SESSION_SECRET=<paste the openssl rand output>
COTERIE__SERVER__DATA_DIR=/var/lib/coterie
COTERIE__DATABASE__URL=sqlite://coterie.db
```

Add Stripe / Discord blocks if you're using them. For Stripe
specifically, see `STRIPE-SETUP.md` for the full walk-through
— it covers test vs. live mode, API keys, webhook registration
(URL, events to subscribe to, API version), and the test-event
verification step. Otherwise `.env.example` has the field list.

---

## 8. Configure Caddy

```bash
cp /opt/coterie/deploy/Caddyfile.example /etc/caddy/Caddyfile
nano /etc/caddy/Caddyfile
# - Replace coterie.example.com with your domain
# - If you're not hosting a public site on this droplet, delete the
#   second site block

# Create the log directory the Caddyfile.example writes to. Caddy's
# systemd unit normally auto-creates /var/log/caddy via
# LogsDirectory=caddy, but if Caddy was running with a previous
# config that didn't reference logs, the dir doesn't exist yet.
# Use -R on the chown because earlier failed attempts may have left
# root-owned log files inside that the caddy user can't write to.
mkdir -p /var/log/caddy
chown -R caddy:caddy /var/log/caddy

caddy validate --config /etc/caddy/Caddyfile
systemctl reload caddy
systemctl status caddy --no-pager   # confirm reload succeeded
```

If reload fails with `setting up custom log ... opening log writer`,
the log directory wasn't created or isn't writable by the `caddy`
user. Re-run the `mkdir` + `chown` above. The previous config keeps
running until reload succeeds — no downtime from a failed reload.

---

## 9. DNS

Point an A record for `coterie.example.com` at the droplet's public
IP. TTL 300 is fine. AAAA record optional (DO supports IPv6).

Wait for DNS to propagate. Check with:

```bash
dig +short coterie.example.com
```

---

## 10. Start Coterie

Create the first admin **before** the first start. Until an admin
exists, `/setup` lets whoever reaches the site first create one; an
admin made here means that page is never open. The password needs 10
or more characters with an upper-case letter, a lower-case letter and a
digit.

```bash
umask 077
printf '%s' 'YOUR-PASSWORD' > /root/coterie-admin-pw
/opt/coterie/create_admin --email you@example.org \
    --username admin --full-name "Your Name" \
    --password-file /root/coterie-admin-pw
shred -u /root/coterie-admin-pw
# create_admin ran as root and created the database:
chown -R coterie:coterie /var/lib/coterie
```

```bash
systemctl enable --now coterie
journalctl -u coterie -f
```

You should see:

```
Starting Coterie server on 127.0.0.1:8080
Using database: sqlite:///var/lib/coterie/coterie.db
Stripe payment processing disabled       (or enabled, depending on .env)
Server listening on http://127.0.0.1:8080
```

In a second terminal, watch Caddy provision the cert:

```bash
journalctl -u caddy -f
```

You should see TLS handshake success messages once the cert is issued
(usually under 30 seconds after first request to the domain).

Visit `https://coterie.example.com` — you should land on the login
page.

---

## 11. First-run setup

Sign in at `https://coterie.example.com/login` with the admin you
created in step 10. (`/setup` is the in-browser alternative to
`create_admin`; it only answers while no admin exists, which is why
the admin is created before the service is reachable.)

Configure the rest from the admin UI:

- `/portal/admin/settings` — org name, contact email, member fees
- `/portal/admin/settings/email` — SMTP for outbound mail
- `/portal/admin/settings/discord` (if using Discord)
- `/portal/admin/settings/billing` (if using Stripe)
- `/portal/admin/types` — membership types, event types, announcement types

---

## 12. Schedule backups

The provisioning wizard (`coterie-provision install`) already installs
and enables the backup timer. If you provisioned with it, this section
is verification only — `systemctl list-timers coterie-backup.timer`
should already show a schedule. The manual steps below are for a
hand-built host, or for a deployment made before the wizard did this.

```bash
# (Optional) configure offsite push to DO Spaces.
# Create a Space first via the DO web console: Spaces → Create → name
# it e.g. "my-coterie-backups", choose a region. Generate access keys
# under API → Spaces Keys.

cat > /etc/default/coterie-backup <<'EOF'
# DigitalOcean Spaces (S3-compatible)
COTERIE_BACKUP_S3_URI=s3://my-coterie-backups/prod/
AWS_ACCESS_KEY_ID=<your DO Spaces access key>
AWS_SECRET_ACCESS_KEY=<your DO Spaces secret>
AWS_DEFAULT_REGION=nyc3
AWS_ENDPOINT_URL_S3=https://nyc3.digitaloceanspaces.com
EOF
chmod 0600 /etc/default/coterie-backup

# Install timer
cp /opt/coterie/deploy/coterie-backup.service /etc/systemd/system/
cp /opt/coterie/deploy/coterie-backup.timer   /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now coterie-backup.timer

# Verify
systemctl list-timers coterie-backup.timer
# Should show next run at ~03:30 local time

# Trigger one immediately to confirm it works end-to-end
systemctl start coterie-backup.service
journalctl -u coterie-backup -n 50
ls -lh /var/lib/coterie/backups/daily/
# coterie-2026-04-27.tar.gz   (database + uploads + private-uploads)
aws --endpoint-url https://nyc3.digitaloceanspaces.com \
    s3 ls s3://my-coterie-backups/prod/daily/
# coterie-2026-04-27.tar.gz
```

If this droplet has a second volume attached, add
`COTERIE_BACKUP_DIR=/mnt/<volume>/coterie-backups` to
`/etc/default/coterie-backup`. The default keeps the backups on the
same disk as the data they protect, so one disk failure takes both.

You now have a daily local + offsite backup. **Once a quarter, do a
test restore** (see `RESTORE.md`) on a throwaway droplet — the only
way to know your backups work is to use them.

---

## 13. Snapshot strategy

Two layers of protection beyond Coterie's own backups:

1. **Volume snapshots** (DO web console → Volumes → coterie-data →
   Snapshots). Keep weekly for 4 weeks. Cost: pennies. Use for
   restoring after a fat-finger of the volume itself.
2. **Droplet snapshots** are heavier and not strictly needed —
   the droplet has nothing on it that can't be reproduced from
   `/opt/coterie/`. Skip unless you've made manual config changes
   you'd rather not redo.

---

## Updating to a new release

The same `release-deploy.sh` you used in step 5 handles updates. On
subsequent runs (with the binary already present at `/opt/coterie/`)
it delegates to `coterie-provision update` — the hardened path that
snapshots the DB, swaps the binaries, health-checks after restart, and
rolls back on failure — instead of running install.sh.

`coterie-provision` is not installed on the droplet, and does not need to
be: `deploy/update.sh` downloads the latest stable one, verifies its
checksum, and runs it from a temp directory. The script prints that it is
bootstrapping when it takes that route. See
[OPS.md](OPS.md#coterie-provision-is-fetched-per-update-not-installed).

Update to the latest tagged release:

```bash
/usr/local/bin/coterie-release-deploy
```

Roll back to a specific earlier version:

```bash
/usr/local/bin/coterie-release-deploy v1.2.3
```

The script downloads the tarball, verifies its SHA-256 checksum
against the release's `.sha256` asset, stops the `coterie` service,
swaps the binaries + `static/` + `migrations/` atomically, restores
ownership, restarts the service, and prints the resulting service
status. It's idempotent — if the requested version is already
installed, it exits without restarting.

To automate updates (after a stable initial period):

```bash
# /etc/cron.d/coterie-update — pull the latest tagged release nightly
30 3 * * * root /opt/coterie/deploy/release-deploy.sh >> /var/log/coterie-update.log 2>&1
```

The `release.yml` workflow only publishes releases on `v*` tags, so
this cron is safe — it only picks up versions you've explicitly
decided to ship by tagging.

---

## Docker alternative (steps 5–7)

If you'd rather run Coterie as a container (e.g. for parity with a
local dev container or for easier upgrades):

```bash
# On the droplet:
apt-get install -y docker.io
systemctl enable --now docker

# Pull or build
docker pull ghcr.io/your-org/coterie:latest
# OR build from source (use /root, not /tmp — see the /tmp tmpfs
# note in the systemd flow above):
git clone https://github.com/your-org/coterie /root/coterie-build
cd /root/coterie-build && docker build -t coterie:latest .

# Place .env at /opt/coterie/.env (same as systemd flow above)
mkdir -p /opt/coterie /var/lib/coterie
# (write .env as in step 7)

# Run
docker run -d --name coterie --restart unless-stopped \
    --env-file /opt/coterie/.env \
    -p 127.0.0.1:8080:8080 \
    -v /var/lib/coterie:/data \
    coterie:latest

# Caddy config (step 8) is identical — it still proxies to 127.0.0.1:8080.
```

Backups still run on the host (the systemd timer + script). The
container exposes the SQLite file via the bind mount, so the host's
backup script reads it directly.

---

## Uninstalling / starting over

If an install goes sideways and you want to wipe the slate, use
`deploy/uninstall.sh`. Three modes:

```bash
# Soft: remove app files + systemd unit. KEEPS .env, data, user.
# Use when you want to re-run release-deploy.sh fresh but not
# lose your DB or secrets.
bash /opt/coterie/deploy/uninstall.sh

# Also wipe /var/lib/coterie (DB, uploads, backups). KEEPS user.
bash /opt/coterie/deploy/uninstall.sh --data

# Total scorched earth: remove user, .env, data, app, systemd unit.
# Returns the droplet to "as if Coterie never ran."
bash /opt/coterie/deploy/uninstall.sh --all

# Skip the y/N prompt (for automation):
bash /opt/coterie/deploy/uninstall.sh --all --yes
```

Each mode prints an inventory of what's present + a plan of what
it will do before acting, and prompts for confirmation unless
`--yes` is passed.

If `/opt/coterie/` is already gone (e.g. a half-installed state
where release-deploy.sh failed partway), grab the script from the
repo:

```bash
curl -sfL https://raw.githubusercontent.com/IndustriousKraken/coterie/master/deploy/uninstall.sh \
    -o /tmp/uninstall.sh
bash /tmp/uninstall.sh
```

---

## Troubleshooting

**`bind: address already in use`** — another service is on 8080.
Either stop it or set `COTERIE__SERVER__PORT=8081` and update the
Caddyfile to match.

**Caddy says "challenge failed"** — DNS hasn't propagated yet, or your
firewall is blocking inbound 80/443. DigitalOcean's UFW defaults
allow these on Ubuntu 24.04, but a custom cloud-firewall might not.

**Coterie logs `Failed to load configuration`** — look at the next
line; it names the missing field. 90% of the time it's a typo in
`COTERIE__` (single underscore between sections — must be double).

**Backup timer doesn't fire** — check `systemctl list-timers
coterie-backup.timer`. If it's listed, the schedule is just waiting.
If `Failed to start` is in the log, the script probably can't read
`COTERIE_DB`; verify the path matches your `.env` `DATA_DIR` setting.
