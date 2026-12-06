# Staging Deployment Setup (GitHub Actions)

This document covers the staging deployment specifically — a setup
that uses GitHub Actions to push builds to a DigitalOcean droplet on
every push to the `staging` branch.

For first-time production setup, see instead:

- `DEPLOY-DIGITALOCEAN.md` — manual production deploy on DO
- `DEPLOY-AWS.md` — manual production deploy on AWS
- `MIGRATION.md` — moving between hosts

The procedure here is the staging-specific shortcut.

## On the Droplet (one-time)

### 1. Create system user
```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin coterie
```

### 2. Create deploy user
```bash
sudo useradd -m -s /bin/bash deploy
```

The deploy user is not in the `coterie` group and owns nothing under
`/opt/coterie`. Each deploy rsyncs the build to `~deploy/coterie-incoming/`
and root copies it into place from there.

### 3. Create directories
```bash
# The install tree is root's. The coterie account owns its data
# directory and nothing else.
sudo install -d -m 0755 -o root -g root /opt/coterie
sudo install -d -m 0750 -o coterie -g coterie /opt/coterie/data
```

### 4. Set up sudoers for deploy user
```bash
# Replace 'deploy' (and /home/deploy) with your actual SSH user if different
sudo tee /etc/sudoers.d/coterie <<'EOF'
deploy ALL=(root) NOPASSWD: /usr/bin/rsync -rpt --chown\=root\:root --chmod\=u\=rwX\,go\=rX /home/deploy/coterie-incoming/ /opt/coterie/
deploy ALL=(root) NOPASSWD: /opt/coterie/deploy/set-ownership.sh
deploy ALL=(root) NOPASSWD: /usr/bin/install -m 0644 -o root -g root /opt/coterie/deploy/coterie.service /etc/systemd/system/coterie.service
deploy ALL=(root) NOPASSWD: /usr/bin/systemctl daemon-reload, /usr/bin/systemctl restart coterie
EOF
sudo chmod 440 /etc/sudoers.d/coterie
sudo visudo -c
```

These are exactly the commands `.github/workflows/deploy.yml` runs. They
are still root-equivalent — the deploy user supplies the unit file and
the binary — which is why this flow is for staging only.

**Upgrading a host set up before this change:** replace
`/etc/sudoers.d/coterie` with the block above *before* the next deploy
(the old rules do not allow the new commands, and the deploy will stop
at a sudo password prompt), and take the deploy user out of the
`coterie` group (`sudo gpasswd -d deploy coterie`). The first deploy
then moves `/opt/coterie` to root itself; `/opt/coterie/data` stays
with `coterie`.

### 5. Add Caddy config
```bash
# Use deploy/Caddyfile.example as the starting point — copy or include
# it in /etc/caddy/Caddyfile and update the domain.

sudo cp /opt/coterie/deploy/Caddyfile.example /etc/caddy/Caddyfile
sudo nano /etc/caddy/Caddyfile
sudo caddy validate --config /etc/caddy/Caddyfile
sudo systemctl reload caddy
```

### 6. DNS
Add an A record pointing your staging domain to the droplet IP.

## GitHub Secrets

Add these in your repo: Settings -> Secrets and variables -> Actions

| Secret | Description |
|--------|-------------|
| `SSH_PRIVATE_KEY` | Private key for SSH access to droplet |
| `REMOTE_HOST` | Droplet IP address or hostname |
| `REMOTE_USER` | SSH username (the deploy user) |
| `SSH_KNOWN_HOSTS` | Output of `ssh-keyscan <host>` — the deploy pins the host key rather than accepting whatever answers, and fails until this exists. See `OPS.md`. |

## First Deploy

After pushing to `staging`, the GitHub Action will:
1. Build the release binary
2. Rsync files to `~deploy/coterie-incoming/`
3. As root: copy them into `/opt/coterie/` (root:root) and run
   `deploy/set-ownership.sh`
4. Install the systemd service
5. Restart coterie

## Post-Deploy Configuration (one-time)

After the first successful deploy:

```bash
# 1. Copy and configure environment (root owns it; the coterie group reads it)
sudo install -m 0640 -o root -g coterie /opt/coterie/deploy/.env.staging /opt/coterie/.env

# 2. Generate a session secret
openssl rand -hex 32

# 3. Edit .env with your values
sudo nano /opt/coterie/.env
# - Replace CHANGE_ME_GENERATE_A_RANDOM_STRING with the generated secret
# - Update COTERIE_SERVER_BASE_URL to your domain (e.g., https://coterie.staging.example.com)

# 4. Check ownership (root:root tree, root:coterie .env, coterie's data/)
sudo /opt/coterie/deploy/set-ownership.sh

# 5. Enable and start the service
sudo systemctl enable coterie
sudo systemctl start coterie
```

## Seed Data (optional)

To populate with test data:
```bash
cd /opt/coterie
sudo systemctl stop coterie  # stop if running
sudo -u coterie ./seed
sudo systemctl start coterie
```

## Useful Commands

```bash
# Check status
sudo systemctl status coterie

# View logs
sudo journalctl -u coterie -f

# Restart manually
sudo systemctl restart coterie

# Check Caddy logs
sudo journalctl -u caddy -f
```
