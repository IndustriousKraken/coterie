#!/usr/bin/env bash
# Coterie install-tree ownership — idempotent.
#
# The install tree holds what root runs: the binaries, the scripts under
# deploy/ (update, restore, backup) and the unit files that get copied
# into /etc/systemd/system. If the service account owns any of that,
# code execution as the service account becomes root at the next update
# or restore. So:
#
#   /opt/coterie and everything in it   root:root, not group/world-writable
#   binaries, deploy/*.sh               0755
#   .env                                root:coterie 0640 — the service
#                                       reads it, and nobody else does
#
# The service account keeps what the running service writes and nothing
# else: the data directory (database + uploads) and the backup
# directory. Those normally live outside the tree, in /var/lib/coterie,
# and are not touched here. When one of them is INSIDE the tree — the
# older /opt/coterie/data layout, or a COTERIE__SERVER__DATA_DIR,
# COTERIE__SERVER__UPLOADS_DIR or COTERIE_BACKUP_DIR that points into
# it — it is left exactly as it is.
#
# Usage:
#   sudo /opt/coterie/deploy/set-ownership.sh
#
# install.sh and the staging deploy run this. `coterie-provision update`
# applies the same rules itself, and names this script when it finds a
# tree that does not conform.
#
# Env (all optional):
#   COTERIE_INSTALL_DIR              tree to act on (default /opt/coterie)
#   COTERIE_SERVICE_GROUP            group that may read .env (default coterie)
#   COTERIE_BACKUP_ENV_FILE          where COTERIE_BACKUP_DIR is set
#                                    (default /etc/default/coterie-backup)
#   COTERIE_OWNERSHIP_ALLOW_NONROOT  set to 1 to run without root (test
#                                    harnesses, with a stand-in chown on
#                                    PATH). Not for production use.

set -euo pipefail

INSTALL_DIR="${COTERIE_INSTALL_DIR:-/opt/coterie}"
SERVICE_GROUP="${COTERIE_SERVICE_GROUP:-coterie}"
BACKUP_ENV_FILE="${COTERIE_BACKUP_ENV_FILE:-/etc/default/coterie-backup}"

# What a release places at the top of the tree. A service-writable path
# may not be, or sit under, any of these. On an install that predates
# this script .env is writable by the service account, so what it says
# about the data directory is a claim rather than a fact — and a claim
# that deploy/ is the data directory must not keep deploy/ writable.
MANAGED=(coterie coterie.prev create_admin seed run.sh VERSION .env
    .env.example static migrations deploy templates config examples)
# The directories among them. Their contents are served or executed, so
# they are made readable whatever root's umask was when they were placed.
MANAGED_DIRS=(static migrations deploy templates config examples)
MANAGED_BINARIES=(coterie coterie.prev create_admin seed run.sh)

log() {
    echo "[coterie-ownership] $*"
}

die() {
    echo "[coterie-ownership] ERROR: $*" >&2
    exit 1
}

if [[ "$(id -u)" -ne 0 && "${COTERIE_OWNERSHIP_ALLOW_NONROOT:-0}" != "1" ]]; then
    die "must run as root (try: sudo $0)"
fi

[[ -d "$INSTALL_DIR" ]] || die "no install tree at $INSTALL_DIR"
# The physical path, so a symlinked /opt/coterie has its real directory
# changed rather than the link.
INSTALL_DIR="$(cd -P "$INSTALL_DIR" && pwd)"
ENV_FILE="$INSTALL_DIR/.env"

# --- 1. what the service account keeps --------------------------------
# Last assignment of KEY in FILE, quotes stripped; nothing if absent.
env_value() {
    local file="$1" key="$2"
    [[ -f "$file" ]] || return 0
    sed -n "s/^[[:space:]]*\(export[[:space:]][[:space:]]*\)\{0,1\}$key=//p" "$file" \
        | tail -n 1 \
        | tr -d '\r' \
        | sed -e 's/^"\(.*\)"$/\1/' -e "s/^'\(.*\)'\$/\1/"
}

KEEP=()
keep_if_inside() {
    local path="$1" top name kept
    [[ -n "$path" ]] || return 0
    # A relative data dir is relative to the unit's WorkingDirectory.
    [[ "$path" == /* ]] || path="$INSTALL_DIR/$path"
    [[ -d "$path" ]] || return 0
    path="$(cd -P "$path" && pwd)"
    if [[ "$path" == "$INSTALL_DIR" ]]; then
        die "the service is configured to write to $INSTALL_DIR itself, so the tree
       cannot be taken away from the service account. Move the data directory
       (COTERIE__SERVER__DATA_DIR) out of the install tree, then re-run."
    fi
    [[ "$path" == "$INSTALL_DIR"/* ]] || return 0
    top="${path#"$INSTALL_DIR"/}"
    top="${top%%/*}"
    for name in "${MANAGED[@]}"; do
        if [[ "$top" == "$name" ]]; then
            log "WARNING: $path is configured as a directory the service writes to, but"
            log "         it is part of the release — not leaving it to the service account"
            return 0
        fi
    done
    for kept in ${KEEP[@]+"${KEEP[@]}"}; do
        [[ "$kept" != "$path" ]] || return 0
    done
    KEEP+=("$path")
}

keep_if_inside "$INSTALL_DIR/data"
keep_if_inside "$(env_value "$ENV_FILE" COTERIE__SERVER__DATA_DIR)"
keep_if_inside "$(env_value "$ENV_FILE" COTERIE__SERVER__UPLOADS_DIR)"
keep_if_inside "$(env_value "$BACKUP_ENV_FILE" COTERIE_BACKUP_DIR)"

# .env is handled on its own below, so the walk skips it too.
SKIP=(-path "$ENV_FILE")
for path in ${KEEP[@]+"${KEEP[@]}"}; do
    SKIP+=(-o -path "$path")
done

# --- 2. the top of the tree, first ------------------------------------
# Once the directory itself is root's, the service account can no longer
# rename or replace anything directly inside it — which is what makes
# the steps below safe to run against a tree it used to own.
chown root:root "$INSTALL_DIR"
chmod 0755 "$INSTALL_DIR"

# --- 3. .env ------------------------------------------------------------
if [[ -L "$ENV_FILE" ]]; then
    die "$ENV_FILE is a symlink — refusing to change the owner of whatever it
       points at. Replace it with the real file and re-run."
elif [[ -f "$ENV_FILE" ]]; then
    chown "root:$SERVICE_GROUP" "$ENV_FILE" \
        || die "could not give $ENV_FILE to root:$SERVICE_GROUP — does the group exist?
       Nothing below the top of the tree has been changed."
    chmod 0640 "$ENV_FILE"
fi

# --- 4. everything else -------------------------------------------------
# -h: a symlink left in the tree is itself made root's; whatever it
# points at, anywhere on the host, is not touched.
find "$INSTALL_DIR" -mindepth 1 \( "${SKIP[@]}" \) -prune -o -exec chown -h root:root {} +
find "$INSTALL_DIR" -mindepth 1 \( "${SKIP[@]}" \) -prune -o ! -type l -exec chmod go-w {} +

for name in "${MANAGED_DIRS[@]}"; do
    if [[ -d "$INSTALL_DIR/$name" && ! -L "$INSTALL_DIR/$name" ]]; then
        chmod -R u=rwX,go=rX "$INSTALL_DIR/$name"
    fi
done
for name in "${MANAGED_BINARIES[@]}"; do
    if [[ -f "$INSTALL_DIR/$name" && ! -L "$INSTALL_DIR/$name" ]]; then
        chmod 0755 "$INSTALL_DIR/$name"
    fi
done
for script in "$INSTALL_DIR"/deploy/*.sh; do
    if [[ -f "$script" && ! -L "$script" ]]; then
        chmod 0755 "$script"
    fi
done
for name in VERSION .env.example; do
    if [[ -f "$INSTALL_DIR/$name" && ! -L "$INSTALL_DIR/$name" ]]; then
        chmod 0644 "$INSTALL_DIR/$name"
    fi
done

log "$INSTALL_DIR is root:root; .env is root:$SERVICE_GROUP 0640"
for path in ${KEEP[@]+"${KEEP[@]}"}; do
    log "left to the service account: $path"
done
