#!/usr/bin/env bash
# Builds ghx in release mode on macOS/Linux and signs it if configured.
# Signing is fully optional — without the relevant env vars this just
# builds and tells you signing was skipped.
#
# macOS codesigning:
#   GHX_SIGN_IDENTITY   "Developer ID Application: Name (TEAMID)" (from `security find-identity -v -p codesigning`)
#   GHX_NOTARY_PROFILE  A keychain profile name set up via:
#                         xcrun notarytool store-credentials <profile> \
#                           --apple-id you@example.com --team-id TEAMID --password <app-specific-password>
#                       If set, the signed binary is submitted for notarization too.
#
# Linux signing (no OS-level codesign standard exists, so this produces a
# detached GPG signature instead, which is the closest equivalent):
#   GHX_SIGN_GPG_KEY    GPG key id/fingerprint to sign with

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

# Rust records the file every panic could come from, and those files live under
# the home directory of whoever built this. A binary that names the machine
# that built it says more about its author than about itself, so the two roots
# it would name are rewritten to neutral ones. The unit character is the
# separator cargo reads CARGO_ENCODED_RUSTFLAGS with, so a directory holding a
# space still works.
remap() {
    local sep
    sep=$(printf '\037')
    local flags=""
    for root in "${CARGO_HOME:-$HOME/.cargo}" "$HOME" "$PWD"; do
        [ -n "$root" ] || continue
        case "$root" in
            "${CARGO_HOME:-$HOME/.cargo}") as=/cargo ;;
            "$PWD") as=/ghx ;;
            *) as=/home ;;
        esac
        if [ -z "$flags" ]; then
            flags="--remap-path-prefix=$root=$as"
        else
            flags="$flags$sep--remap-path-prefix=$root=$as"
        fi
    done
    printf '%s' "$flags"
}
export CARGO_ENCODED_RUSTFLAGS="$(remap)"

echo "==> cargo build --release"
cargo build --release

BIN="target/release/ghx"
if [ ! -f "$BIN" ]; then
    echo "Build succeeded but $BIN was not found." >&2
    exit 1
fi

# Vendored OpenSSL compiles its temporary install prefix into two fallback
# directory strings even though this static build disables modules. Replace
# only those inert defaults with stable runtime paths before signing. The
# replacement is padded to the original byte length so the executable layout
# does not move.
scrub_openssl_build_paths() {
    local binary="$1"
    local leaked_path replacement
    while IFS= read -r leaked_path; do
        case "$leaked_path" in
        */openssl-build/install/lib/engines-3)
            replacement="/usr/local/lib/ghx/openssl/engines-3"
            ;;
        */openssl-build/install/lib/ossl-modules)
            replacement="/usr/local/lib/ghx/openssl/ossl-modules"
            ;;
        *) continue ;;
        esac
        GHX_SCRUB_FROM="$leaked_path" GHX_SCRUB_TO="$replacement" perl -0pi -e '
            BEGIN {
                $from = $ENV{"GHX_SCRUB_FROM"};
                $to = $ENV{"GHX_SCRUB_TO"};
                die "replacement is longer than embedded path\n" if length($to) > length($from);
                $padded = $to . ("\0" x (length($from) - length($to)));
            }
            s/\Q$from\E/$padded/g;
        ' "$binary"
    done < <(strings "$binary" | grep '/openssl-build/install/lib/' || true)
}

scrub_openssl_build_paths "$BIN"

if strings "$BIN" | grep -F "$HOME/" >/dev/null; then
    echo "Build contains a private home-directory path." >&2
    exit 1
fi

OS="$(uname -s)"

case "$OS" in
Darwin)
    if [ -z "${GHX_SIGN_IDENTITY:-}" ]; then
        echo "==> Applying ad-hoc signature"
        codesign --force --sign - "$BIN"
        codesign --verify --verbose=2 "$BIN"
        echo "==> Done: $BIN (ad-hoc signed)"
        exit 0
    fi

    echo "==> codesign: $BIN"
    codesign --force --options runtime --timestamp \
        --sign "$GHX_SIGN_IDENTITY" "$BIN"

    echo "==> Verifying signature"
    codesign --verify --verbose=2 "$BIN"

    if [ -n "${GHX_NOTARY_PROFILE:-}" ]; then
        echo "==> Notarizing (this can take a few minutes)"
        ZIP="target/release/ghx-notarize.zip"
        ditto -c -k --keepParent "$BIN" "$ZIP"
        xcrun notarytool submit "$ZIP" --keychain-profile "$GHX_NOTARY_PROFILE" --wait
        rm -f "$ZIP"
        echo "NOTE: stapling only applies to .app/.pkg/.dmg bundles, not a bare"
        echo "CLI binary — Gatekeeper will verify the notarization ticket online"
        echo "instead, which is normal for a plain executable."
    fi

    echo "==> Done: $BIN (signed)"
    ;;

Linux)
    if [ -z "${GHX_SIGN_GPG_KEY:-}" ]; then
        echo "==> Skipping signature (GHX_SIGN_GPG_KEY not set). Binary: $BIN"
        exit 0
    fi

    echo "==> gpg --detach-sign: $BIN"
    gpg --local-user "$GHX_SIGN_GPG_KEY" --armor --detach-sign --output "$BIN.asc" "$BIN"

    echo "==> Verifying signature"
    gpg --verify "$BIN.asc" "$BIN"

    echo "==> Done: $BIN (signed, detached signature at $BIN.asc)"
    ;;

*)
    echo "Unrecognized OS '$OS' — built but not signed. Binary: $BIN"
    ;;
esac
