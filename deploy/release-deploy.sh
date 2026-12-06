#!/bin/sh
# release-deploy.sh — fetch a tagged Coterie release and apply it.
#
# As of openspec change a38 the in-place UPDATE logic — pre-update DB
# snapshot, post-restart /health check, and automatic rollback — lives
# in the testable `coterie-provision update` binary, NOT in this bash.
# This script is now a thin shim that preserves the historical
# positional-tag interface:
#
#   release-deploy.sh            # latest stable release
#   release-deploy.sh v1.2.3     # pin, or roll back, to a specific tag
#
# Behaviour:
#   * On an EXISTING install (a coterie binary is already present) it
#     delegates to the single hardened update path
#     (`coterie-provision update`, bootstrapping via update.sh if the
#     binary isn't on the box). The positional tag becomes `--tag`.
#
#     `coterie-provision` is normally NOT on the box: nothing installs
#     it persistently, by design. update.sh downloads the LATEST STABLE
#     one per run, verifies it, and execs it from a temp dir, so
#     the update logic is current even when pinning Coterie to an older
#     tag. Bootstrapping is therefore the expected route, not a
#     degraded one — but it is announced, because a local binary that
#     was supposed to be used and wasn't should not be silent.
#   * On a FIRST install (no binary yet) it performs the minimal
#     download + bootstrap, because there is no running service to
#     health-check nor database to snapshot. That path is what
#     `coterie-provision install` drives.
#
# Assumes: /opt/coterie exists; `curl`, `tar`, `sha256sum` installed
# (first install additionally needs `python3`, in Debian's base).

set -eu

REPO="IndustriousKraken/coterie"
INSTALL_DIR="/opt/coterie"
TAG="${1:-}"
AUTH_TAG="release-deploy.sh:"

# --- release authenticity ---------------------------------------------
# The .sha256 beside a release asset comes from the same release: it
# catches a corrupted download and nothing else, because whoever can
# replace the asset can replace its checksum. The release workflow also
# records a signed build-provenance attestation for each tarball, and
# `gh attestation verify` checks the file against it — that it was built
# by this repository's workflow, per GitHub's attestation store and
# Sigstore's transparency log.
#
# gh is not required. Without a gh that can do the check (not installed,
# too old to have `gh attestation`, or not logged in) the checksum stands
# alone and one NOTICE line says so. With one, a file that does not
# verify is refused — including a release cut before attestations
# existed, which looks exactly like a replaced asset. To install such a
# release on purpose: COTERIE_ALLOW_UNATTESTED=1.
#
# This function is the same text in provision.sh, update.sh and
# release-deploy.sh (tests/release_authenticity_test.rs holds them to
# that), and POSIX sh because release-deploy.sh is.
verify_release_authenticity() {
    _asset="$1"
    _name="$(basename "$_asset")"
    _enable="To verify release attestations: install GitHub CLI 2.49+ from https://cli.github.com (Debian's own gh package is older) and run 'gh auth login' as root."
    if ! command -v gh >/dev/null 2>&1; then
        echo "$AUTH_TAG NOTICE: authenticity of $_name NOT verified (checksum only): gh is not installed. $_enable"
        return 0
    fi
    if ! gh attestation verify --help >/dev/null 2>&1; then
        echo "$AUTH_TAG NOTICE: authenticity of $_name NOT verified (checksum only): this gh has no 'attestation' command. $_enable"
        return 0
    fi
    if ! gh auth status --hostname github.com >/dev/null 2>&1; then
        echo "$AUTH_TAG NOTICE: authenticity of $_name NOT verified (checksum only): gh is not logged in to github.com. $_enable"
        return 0
    fi
    if _detail="$(gh attestation verify "$_asset" --repo "$REPO" 2>&1)"; then
        echo "$AUTH_TAG attestation verified: $_name was built by the $REPO release workflow"
        return 0
    fi
    if [ "${COTERIE_ALLOW_UNATTESTED:-0}" = "1" ]; then
        echo "$AUTH_TAG WARNING: $_name has NO valid attestation; continuing on its checksum alone because COTERIE_ALLOW_UNATTESTED=1"
        return 0
    fi
    echo "$AUTH_TAG ERROR: $_name is not attested as built by $REPO — refusing to use it." >&2
    echo "$_detail" >&2
    echo "$AUTH_TAG A release cut before attestations were introduced has none. To use one anyway, re-run with COTERIE_ALLOW_UNATTESTED=1." >&2
    return 1
}

# ---------------------------------------------------------------------
# Update path: an install already exists → hand off to the hardened,
# testable update flow so there is a single update code path.
# ---------------------------------------------------------------------
if [ -f "$INSTALL_DIR/coterie" ]; then
    if [ -n "$TAG" ]; then
        set -- --tag "$TAG"
    else
        set --
    fi
    if [ -x "$INSTALL_DIR/coterie-provision" ]; then
        echo "release-deploy.sh: delegating to coterie-provision update"
        exec "$INSTALL_DIR/coterie-provision" update "$@"
    elif command -v coterie-provision >/dev/null 2>&1; then
        echo "release-deploy.sh: delegating to coterie-provision update"
        exec coterie-provision update "$@"
    fi
    echo "release-deploy.sh: no coterie-provision installed on this host (expected)"
    echo "release-deploy.sh: bootstrapping one via update.sh — it downloads and"
    echo "release-deploy.sh: verifies the latest stable coterie-provision, then updates"
    SCRIPT_DIR="$(cd "$(dirname "$0")" 2>/dev/null && pwd || echo .)"
    for cand in "$SCRIPT_DIR/update.sh" "$INSTALL_DIR/deploy/update.sh"; do
        if [ -f "$cand" ]; then
            echo "release-deploy.sh: delegating to $cand"
            # exec the file itself so ITS shebang picks the interpreter.
            # update.sh is bash; running it under this script's /bin/sh
            # (dash on Debian) dies on its `trap ... ERR` — "bad trap".
            if [ -x "$cand" ]; then
                exec "$cand" "$@"
            fi
            # Exec bit lost in placement: name an interpreter, but never
            # `sh` — bash is what update.sh's shebang asks for.
            echo "release-deploy.sh: $cand is not executable; invoking bash directly" >&2
            exec bash "$cand" "$@"
        fi
    done
    echo "ERROR: could not locate coterie-provision or update.sh to perform the update" >&2
    exit 1
fi

# ---------------------------------------------------------------------
# First-install bootstrap (no existing binary). There is no service to
# stop/restart and no database to snapshot, so this path stays inline.
# ---------------------------------------------------------------------
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

# Resolve the requested tag (latest if no arg).
if [ -n "$TAG" ]; then
    API_URL="https://api.github.com/repos/$REPO/releases/tags/$TAG"
else
    API_URL="https://api.github.com/repos/$REPO/releases/latest"
fi

echo "Querying GitHub for release: ${TAG:-latest}"
# Fetch and parse with Python rather than jq. GitHub's API occasionally
# returns release bodies with unescaped control bytes which strict JSON
# parsers reject; Python's json with strict=False tolerates them, and
# python3 is in Debian's base install.
RELEASE_JSON_FILE="$TMP_DIR/release.json"
curl -sfL "$API_URL" > "$RELEASE_JSON_FILE" || {
    echo "ERROR: couldn't fetch release info from $API_URL"
    exit 1
}

TAG="$(python3 -c "
import json
with open('$RELEASE_JSON_FILE') as f:
    data = json.load(f, strict=False)
print(data['tag_name'])
")"
echo "Resolved release: $TAG"

# Find the tarball + checksum URLs.
TARBALL_URL="$(python3 -c "
import json, re
with open('$RELEASE_JSON_FILE') as f:
    data = json.load(f, strict=False)
for a in data['assets']:
    if re.match(r'coterie-.*-x86_64-linux-musl\.tar\.gz\$', a['name']):
        print(a['browser_download_url'])
        break
")"
# The checksum asset is always the tarball's URL + .sha256. Deriving it
# (rather than searching assets for the first *.sha256) avoids matching
# the coterie-provision tarball's checksum, which GitHub can list first.
CHECKSUM_URL="${TARBALL_URL}.sha256"

if [ -z "$TARBALL_URL" ]; then
    echo "ERROR: couldn't find release tarball in $TAG"
    exit 1
fi

# Download both.
cd "$TMP_DIR"
echo "Downloading $TARBALL_URL"
curl -sfL -O "$TARBALL_URL"
echo "Downloading $CHECKSUM_URL"
curl -sfL -O "$CHECKSUM_URL"

# Verify checksum, then — when gh can — that the tarball is the one
# this repository's release workflow built.
sha256sum -c ./*.sha256
TARBALL="$(ls coterie-*.tar.gz)"
verify_release_authenticity "$TMP_DIR/$TARBALL"

# Extract.
tar xzf "$TARBALL"
STAGE_DIR="$(basename "$TARBALL" .tar.gz)"

echo "First install detected (no existing binary at $INSTALL_DIR/coterie)."

# Place the binaries. Anything in $INSTALL_DIR that's NOT in the release
# stays (specifically: .env stays; /var/lib/coterie data is untouched).
mkdir -p "$INSTALL_DIR"
# create_admin is required: `coterie-provision install` runs it to bootstrap
# the first admin, and asserts it is present. Ships in the tarball alongside
# coterie, so place it the same way.
#
# The `seed` binary is deliberately NOT installed, whether or not the
# tarball carries one (releases up to v1.0.26 did): it creates accounts
# with fixed, published passwords.
install -m 0755 "$STAGE_DIR/coterie"      "$INSTALL_DIR/coterie.new"
install -m 0755 "$STAGE_DIR/create_admin" "$INSTALL_DIR/create_admin.new"
mv "$INSTALL_DIR/coterie.new"      "$INSTALL_DIR/coterie"
mv "$INSTALL_DIR/create_admin.new" "$INSTALL_DIR/create_admin"

# Static, migrations: replace wholesale.
rm -rf "$INSTALL_DIR/static" "$INSTALL_DIR/migrations"
cp -r "$STAGE_DIR/static"      "$INSTALL_DIR/"
cp -r "$STAGE_DIR/migrations"  "$INSTALL_DIR/"

# Keep .env.example current so operators can diff against their live
# .env. NEVER touches .env itself.
if [ -f "$STAGE_DIR/.env.example" ]; then
    cp -f "$STAGE_DIR/.env.example" "$INSTALL_DIR/.env.example"
fi
# deploy/ scripts kept up to date too (copied individually so operators
# can pin local changes if needed).
mkdir -p "$INSTALL_DIR/deploy"
cp -f "$STAGE_DIR/deploy/"*.sh        "$INSTALL_DIR/deploy/" 2>/dev/null || true
cp -f "$STAGE_DIR/deploy/"*.service   "$INSTALL_DIR/deploy/" 2>/dev/null || true
cp -f "$STAGE_DIR/deploy/"*.openrc    "$INSTALL_DIR/deploy/" 2>/dev/null || true
cp -f "$STAGE_DIR/deploy/"*.timer     "$INSTALL_DIR/deploy/" 2>/dev/null || true
cp -f "$STAGE_DIR/deploy/Caddyfile.example" "$INSTALL_DIR/deploy/" 2>/dev/null || true
# cp keeps an EXISTING destination's mode, so a script that was placed
# 0644 by an older release stays 0644. These are exec'd directly (see the
# update.sh delegation above), so assert the bit rather than inherit it —
# `coterie-provision update` does the same on refresh.
chmod 0755 "$INSTALL_DIR/deploy/"*.sh 2>/dev/null || true

# Record the version.
cp "$STAGE_DIR/VERSION" "$INSTALL_DIR/VERSION"

# Run install.sh (creates coterie user, /var/lib/coterie, systemd unit).
# It also runs set-ownership.sh over what was just placed: the tree is
# root's, and the coterie account owns the data directory only. Root
# runs the scripts in this tree at every update and restore, so the
# account the server runs as must not be able to write them.
if [ ! -f "$INSTALL_DIR/deploy/install.sh" ]; then
    echo "ERROR: $INSTALL_DIR/deploy/install.sh not found"
    echo "Cannot complete first-install bootstrap."
    exit 1
fi
echo "Running install.sh to set up user, dirs, and systemd unit..."
bash "$INSTALL_DIR/deploy/install.sh"
# When this script is pointed at a release older than set-ownership.sh,
# that release's install.sh gives the top of the tree to coterie. What
# was placed above is already root's; keep the directory root's too.
chown root:root "$INSTALL_DIR"

cat <<EOF

============================================================
First-install bootstrap complete. Next steps:

  1. Create /opt/coterie/.env from .env.example and fill in
     required settings (database URL, session secret, Stripe
     keys, etc.). See docs/deploy/SETUP.md for the field reference.

       install -m 0640 -o root -g coterie \\
           /opt/coterie/.env.example /opt/coterie/.env

  2. Configure Caddy (see deploy/Caddyfile.example) and DNS.

  3. Create the first admin BEFORE starting the service. Until an
     admin exists, https://your-domain/setup lets whoever reaches
     it first create one; done here, that page is never open.
     The password needs 10+ characters with upper case, lower
     case and a digit.

       umask 077
       printf '%s' 'YOUR-PASSWORD' > /root/coterie-admin-pw
       /opt/coterie/create_admin --email you@example.org \\
           --username admin --full-name "Your Name" \\
           --password-file /root/coterie-admin-pw
       shred -u /root/coterie-admin-pw
       # create_admin ran as root and created the database:
       chown -R coterie:coterie /var/lib/coterie   # your data_dir

  4. Start the service:
       systemctl start coterie
       systemctl enable coterie    # start on boot
       systemctl status coterie

  5. Sign in at https://your-domain/login with that account.

For subsequent updates, re-run this script (or update.sh) — it
delegates to the hardened 'coterie-provision update' path.
============================================================
EOF

echo "Installed Coterie $TAG"
