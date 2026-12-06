#!/usr/bin/env bash
# Coterie provisioning bootstrap.
#
# Downloads the latest `coterie-provision` binary from the GitHub
# Release matching the requested tag (defaulting to the latest stable
# release), verifies its SHA256 — and, when `gh` is available, its build
# attestation — and execs into it so all wizard logic lives in the Rust
# binary.
#
# Curl-and-bash invocation:
#   curl -sfL https://raw.githubusercontent.com/IndustriousKraken/coterie/master/deploy/provision.sh \
#       -o /tmp/provision.sh
#   sudo bash /tmp/provision.sh
#
# Pass --tag <vX.Y.Z> to pin a specific release; any other flags are
# forwarded verbatim to `coterie-provision install`.

set -euo pipefail

REPO="IndustriousKraken/coterie"
TARGET_TRIPLE="x86_64-unknown-linux-musl"
TAG=""
PASSTHRU=()

while [ $# -gt 0 ]; do
    case "$1" in
        --tag)
            TAG="${2:-}"; shift 2 ;;
        --tag=*)
            TAG="${1#--tag=}"; shift ;;
        *)
            PASSTHRU+=("$1"); shift ;;
    esac
done

AUTH_TAG="[provision.sh]"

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

trap 'echo "[provision.sh] ERROR on line $LINENO — exit $?" >&2' ERR

if [ "$(id -u)" -ne 0 ]; then
    echo "[provision.sh] must run as root (try sudo)" >&2
    exit 1
fi

if [ ! -r /etc/os-release ]; then
    echo "[provision.sh] /etc/os-release missing — cannot detect OS" >&2
    exit 1
fi
. /etc/os-release
case "${ID:-}:${ID_LIKE:-}" in
    debian:*|*:*debian*) : ;;
    *)
        echo "[provision.sh] this wizard only supports Debian-family distros (got ID=${ID:-?})" >&2
        exit 1
        ;;
esac

for bin in curl tar sha256sum python3; do
    command -v "$bin" >/dev/null 2>&1 || {
        echo "[provision.sh] missing required tool: $bin" >&2
        exit 1
    }
done

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

# Resolve the tag if not provided.
if [ -z "$TAG" ]; then
    echo "[provision.sh] resolving latest stable release..."
    LATEST_JSON="$WORK_DIR/latest.json"
    curl -sfL -H "User-Agent: coterie-provision-bootstrap" \
        "https://api.github.com/repos/${REPO}/releases/latest" >"$LATEST_JSON"
    TAG="$(python3 -c "
import json, sys
with open('$LATEST_JSON') as f:
    d = json.load(f, strict=False)
print(d['tag_name'])
")"
fi
echo "[provision.sh] using release: $TAG"

ASSET_NAME="coterie-provision-${TAG}-${TARGET_TRIPLE}.tar.gz"
ASSET_URL="https://github.com/${REPO}/releases/download/${TAG}/${ASSET_NAME}"
SHA_URL="${ASSET_URL}.sha256"

cd "$WORK_DIR"
echo "[provision.sh] downloading $ASSET_NAME..."
curl -sfL -o "$ASSET_NAME" "$ASSET_URL"
curl -sfL -o "${ASSET_NAME}.sha256" "$SHA_URL"
echo "[provision.sh] verifying checksum..."
sha256sum -c "${ASSET_NAME}.sha256"
verify_release_authenticity "$WORK_DIR/$ASSET_NAME"

echo "[provision.sh] extracting..."
tar -xzf "$ASSET_NAME"
test -x ./coterie-provision || {
    echo "[provision.sh] extracted tarball did not contain a coterie-provision binary" >&2
    exit 1
}

echo "[provision.sh] handing off to coterie-provision install..."
exec ./coterie-provision install "${PASSTHRU[@]}"
