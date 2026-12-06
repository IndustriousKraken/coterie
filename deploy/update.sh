#!/usr/bin/env bash
# Coterie update bootstrap.
#
# Downloads the `coterie-provision` binary for the latest stable release,
# verifies its SHA256 — and, when `gh` is available, its build
# attestation — and execs `coterie-provision update`, which does
# the hardened in-place update — pre-update DB snapshot, atomic binary
# swap with previous-binary retention, post-restart /health check, and
# automatic rollback — in testable Rust rather than in bash.
#
# Curl-and-bash invocation:
#   curl -sfL https://raw.githubusercontent.com/IndustriousKraken/coterie/master/deploy/update.sh \
#       -o /tmp/update.sh
#   sudo bash /tmp/update.sh                 # update to the latest stable release
#   sudo bash /tmp/update.sh --tag v1.2.3    # pin / roll back to a specific tag
#
# All flags (including --tag) are forwarded verbatim to
# `coterie-provision update`. The downloaded provision binary is always
# the latest stable so the update logic itself is current even when
# rolling Coterie back to an older tag. It is NOT installed: it lives in
# a temp dir for the length of the run, which is why an installed host
# has no /opt/coterie/coterie-provision.
#
# This script is bash, not POSIX sh — the `trap ... ERR` below is a bash
# pseudo-signal. Run it directly (it is executable) or with `bash`.
# Running it with `sh` fails on Debian, where /bin/sh is dash:
# "trap: 26: bad trap". tests/deploy_script_interpreter_test.rs enforces
# that no script in this repo invokes another with a contradicting
# interpreter.

set -euo pipefail

REPO="IndustriousKraken/coterie"
TARGET_TRIPLE="x86_64-unknown-linux-musl"

AUTH_TAG="[update.sh]"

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

trap 'echo "[update.sh] ERROR on line $LINENO — exit $?" >&2' ERR

if [ "$(id -u)" -ne 0 ]; then
    echo "[update.sh] must run as root (try sudo)" >&2
    exit 1
fi

for bin in curl tar sha256sum; do
    command -v "$bin" >/dev/null 2>&1 || {
        echo "[update.sh] missing required tool: $bin" >&2
        exit 1
    }
done

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

# Resolve the latest stable release tag for the provision binary via the
# `releases/latest` redirect — no python3, no JSON parsing. GitHub's
# "latest" excludes prereleases, so this is the latest *stable* tag.
echo "[update.sh] resolving latest stable coterie-provision release..."
LATEST_URL="$(curl -fsSL -o /dev/null -w '%{url_effective}' \
    "https://github.com/${REPO}/releases/latest")"
PROVISION_TAG="${LATEST_URL##*/tag/}"
if [ -z "$PROVISION_TAG" ] || [ "$PROVISION_TAG" = "$LATEST_URL" ]; then
    echo "[update.sh] could not resolve the latest release tag from $LATEST_URL" >&2
    exit 1
fi
echo "[update.sh] bootstrapping coterie-provision from $PROVISION_TAG"

ASSET_NAME="coterie-provision-${PROVISION_TAG}-${TARGET_TRIPLE}.tar.gz"
ASSET_URL="https://github.com/${REPO}/releases/download/${PROVISION_TAG}/${ASSET_NAME}"
SHA_URL="${ASSET_URL}.sha256"

cd "$WORK_DIR"
echo "[update.sh] downloading $ASSET_NAME..."
curl -sfL -o "$ASSET_NAME" "$ASSET_URL"
curl -sfL -o "${ASSET_NAME}.sha256" "$SHA_URL"
echo "[update.sh] verifying checksum..."
sha256sum -c "${ASSET_NAME}.sha256"
verify_release_authenticity "$WORK_DIR/$ASSET_NAME"

echo "[update.sh] extracting..."
tar -xzf "$ASSET_NAME"
test -x ./coterie-provision || {
    echo "[update.sh] extracted tarball did not contain a coterie-provision binary" >&2
    exit 1
}

echo "[update.sh] handing off to coterie-provision update..."
exec ./coterie-provision update "$@"
