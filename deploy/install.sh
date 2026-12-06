#!/usr/bin/env bash
# Coterie installer — idempotent first-time setup for a Linux host.
#
# What it does:
#   - Creates the `coterie` system user (no shell, no home)
#   - Creates /opt/coterie and /var/lib/coterie/{data,backups}
#   - Makes /opt/coterie root's (deploy/set-ownership.sh); the service
#     account owns the data directory and nothing else
#   - Installs the systemd unit and reloads systemd
#   - Does NOT start the service yet (you still need to drop in .env)
#
# What it does NOT do:
#   - Build the binary. Either run `make release` and copy
#     `target/release/coterie` to /opt/coterie/, or use the Docker
#     image and skip this script entirely.
#   - Configure Caddy. See deploy/Caddyfile.example.
#   - Generate secrets. See post-install instructions printed at end.
#
# Usage:
#   sudo bash deploy/install.sh
#
# Re-running is safe — every step checks for existing state.

set -euo pipefail

if [[ $EUID -ne 0 ]]; then
    echo "ERROR: Must run as root (sudo bash deploy/install.sh)" >&2
    exit 1
fi

USER_NAME=coterie
GROUP_NAME=coterie
APP_DIR=/opt/coterie
DATA_DIR=/var/lib/coterie
SCRIPT_DIR="$(dirname "$(readlink -f "$0")")"
SERVICE_FILE_SRC="$SCRIPT_DIR/coterie.service"
SERVICE_FILE_DST=/etc/systemd/system/coterie.service

# --- 1. System user ---------------------------------------------------
if ! id -u "$USER_NAME" >/dev/null 2>&1; then
    echo "Creating system user: $USER_NAME"
    useradd --system \
        --no-create-home \
        --home-dir "$APP_DIR" \
        --shell /usr/sbin/nologin \
        --user-group \
        "$USER_NAME"
else
    echo "User $USER_NAME already exists — skipping"
fi

# --- 2. Directories ---------------------------------------------------
# Layout:
#   /opt/coterie/                — binary, static/, deploy/, .env (read-only at runtime)
#   /var/lib/coterie/            — auto-detected data dir; DB + uploads live here
#   /var/lib/coterie/backups/    — managed by deploy/backup.sh
#
# /opt/coterie is root's: root runs the scripts and installs the unit
# files in it, so the account the server runs as must not be able to
# write there. That account owns the data directory only.
echo "Ensuring directories exist"
install -d -m 0755 -o root -g root "$APP_DIR"
install -d -m 0750 -o "$USER_NAME" -g "$GROUP_NAME" "$DATA_DIR"
install -d -m 0750 -o "$USER_NAME" -g "$GROUP_NAME" "$DATA_DIR/backups"

# --- 3. systemd unit --------------------------------------------------
if [[ ! -f "$SERVICE_FILE_SRC" ]]; then
    echo "ERROR: Cannot find $SERVICE_FILE_SRC" >&2
    exit 1
fi

if ! cmp -s "$SERVICE_FILE_SRC" "$SERVICE_FILE_DST"; then
    echo "Installing systemd unit"
    install -m 0644 "$SERVICE_FILE_SRC" "$SERVICE_FILE_DST"
    systemctl daemon-reload
else
    echo "systemd unit unchanged — skipping"
fi

# --- 4. Ownership of the install tree ---------------------------------
# After the user exists (.env is root:coterie) and over whatever is
# already in the tree — release-deploy.sh places the release before it
# calls this script.
COTERIE_INSTALL_DIR="$APP_DIR" COTERIE_SERVICE_GROUP="$GROUP_NAME" \
    bash "$SCRIPT_DIR/set-ownership.sh"

# --- 5. Final guidance ------------------------------------------------
cat <<EOF

Coterie scaffolding is in place. Remaining steps:

  1. Drop the binaries in $APP_DIR/coterie and $APP_DIR/create_admin
     (chmod 0755, owned by root — never by $USER_NAME)

  2. Copy and edit .env (root owns it; group $GROUP_NAME may read it):
       sudo install -m 0640 -o root -g $GROUP_NAME .env.example $APP_DIR/.env
       sudo ${EDITOR:-nano} $APP_DIR/.env

     Generate the session secret with:
       openssl rand -hex 32

  3. Confirm data directory in .env (auto-detected to $DATA_DIR
     because that path now exists, so you don't need to set it
     explicitly — but it's fine to be explicit):
       COTERIE__SERVER__DATA_DIR=$DATA_DIR
       COTERIE__DATABASE__URL=sqlite://coterie.db

  4. Create the first admin BEFORE the first start. Until an admin
     exists, /setup lets whoever reaches the site first create one;
     done here, that page is never open. The password needs 10+
     characters with upper case, lower case and a digit.
       sudo sh -c "umask 077; printf '%s' 'YOUR-PASSWORD' > /root/coterie-admin-pw"
       sudo $APP_DIR/create_admin --email you@example.org \\
           --username admin --full-name "Your Name" \\
           --password-file /root/coterie-admin-pw
       sudo shred -u /root/coterie-admin-pw
       sudo chown -R $USER_NAME:$GROUP_NAME $DATA_DIR

  5. Make sure everything placed above is root's, then enable + start:
       sudo bash deploy/set-ownership.sh
       sudo systemctl enable --now coterie
       sudo journalctl -u coterie -f

  6. Install daily backups (the provisioning wizard does this for you;
     do it by hand here). Each run bundles the database AND both
     upload roots — see docs/deploy/RESTORE.md:
       sudo cp deploy/coterie-backup.service /etc/systemd/system/
       sudo cp deploy/coterie-backup.timer   /etc/systemd/system/
       sudo systemctl daemon-reload
       sudo systemctl enable --now coterie-backup.timer
       systemctl list-timers coterie-backup.timer   # confirm

     Backups land in $DATA_DIR/backups — the same disk as the data.
     If this host has a second volume, set COTERIE_BACKUP_DIR in
     /etc/default/coterie-backup to point at it.

  7. (Optional) Reverse proxy with Caddy. See deploy/Caddyfile.example.

EOF
