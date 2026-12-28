# Helpers shared by the macOS release scripts (sign-and-notarize.sh and
# build-pkg.sh). Sourced, never run. Nothing here checks for Darwin, so the
# tests in scripts/macos/tests run it on Linux against fake tools.
# shellcheck shell=bash

valid_product() {
    case "$1" in
        xearthlayer | xearthlayer-publish) return 0 ;;
        *)
            echo "error: product must be xearthlayer or xearthlayer-publish, not '$1'" >&2
            return 2
            ;;
    esac
}

# Prints the absolute path of the entitlements file a binary is signed with,
# or nothing for a binary that needs none. Only the runtime has any: fuse3
# dlopens macFUSE's MFMount.framework when it mounts, and the hardened
# runtime's library validation refuses a framework signed by another team
# ("mapping process and mapped file (non-platform) have different Team
# IDs"), so a signed xearthlayer could not mount without
# com.apple.security.cs.disable-library-validation. The publisher never
# mounts and keeps library validation.
entitlements_for() {
    case "$(basename "$1")" in
        xearthlayer)
            local root
            root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
            echo "$root/pkg/macos/xearthlayer.entitlements"
            ;;
        *) ;;
    esac
}

# Sets the keychain arguments from MACOS_KEYCHAIN, the one statement of how a
# keychain is named. Unset or empty: both arrays are empty and every tool uses
# the keychain search list, as before. Set: KEYCHAIN_LOOKUP_ARGS is the path
# for `security find-identity` and KEYCHAIN_SIGN_ARGS is `--keychain PATH` for
# codesign and productbuild. The house Macs' job processes run in the system
# security session, which ignores the user's search list, so the release
# workflow names its keychain. A set path that is not a file is an error here,
# before anything is built. Expand the arrays as ${A[@]+"${A[@]}"}: bash 3.2
# (macOS) fails on an empty array under `set -u`.
set_keychain_args() {
    KEYCHAIN_LOOKUP_ARGS=()
    KEYCHAIN_SIGN_ARGS=()
    if [ -n "${MACOS_KEYCHAIN:-}" ]; then
        if [ ! -f "$MACOS_KEYCHAIN" ]; then
            echo "error: MACOS_KEYCHAIN is not a file: $MACOS_KEYCHAIN" >&2
            return 1
        fi
        # shellcheck disable=SC2034  # read by the scripts that source lib.sh
        KEYCHAIN_LOOKUP_ARGS=("$MACOS_KEYCHAIN")
        # shellcheck disable=SC2034  # read by the scripts that source lib.sh
        KEYCHAIN_SIGN_ARGS=(--keychain "$MACOS_KEYCHAIN")
    fi
}

# Reads `security find-identity -v` output on stdin and prints
# "<sha1><TAB><name>" for the one valid identity of the given kind
# ("Developer ID Application" or "Developer ID Installer"). Zero or several
# is an error, never a guess; the message names the variable that overrides.
select_identity() {
    local kind=$1 override=$2 matches count where="the keychain search list"
    [ -z "${MACOS_KEYCHAIN:-}" ] || where="the keychain $MACOS_KEYCHAIN"
    matches=$(grep -F "\"$kind: " || true)
    count=$(printf '%s' "$matches" | grep -c . || true)
    if [ "$count" -eq 0 ]; then
        echo "error: no valid '$kind' identity in $where" >&2
        echo "       (security find-identity -v). See docs/dev/macos-signing-runbook.md." >&2
        return 1
    fi
    if [ "$count" -gt 1 ]; then
        echo "error: $count '$kind' identities found; set $override:" >&2
        printf '%s\n' "$matches" >&2
        return 1
    fi
    printf '%s\t%s\n' \
        "$(printf '%s' "$matches" | awk '{print $2}')" \
        "$(printf '%s' "$matches" | sed -E 's/^[^"]*"(.*)"$/\1/')"
}

# Sets NOTARY_ARGS for notarytool: a saved keychain profile, or an App Store
# Connect API key with its key ID and issuer ID.
set_notary_args() {
    NOTARY_ARGS=()
    if [ -n "${MACOS_NOTARY_PROFILE:-}" ]; then
        NOTARY_ARGS=(--keychain-profile "$MACOS_NOTARY_PROFILE")
    elif [ -n "${MACOS_NOTARY_KEY:-}" ]; then
        if [ -z "${MACOS_NOTARY_KEY_ID:-}" ] || [ -z "${MACOS_NOTARY_ISSUER_ID:-}" ]; then
            echo "error: MACOS_NOTARY_KEY needs MACOS_NOTARY_KEY_ID and MACOS_NOTARY_ISSUER_ID" >&2
            return 1
        fi
        NOTARY_ARGS=(--key "$MACOS_NOTARY_KEY" --key-id "$MACOS_NOTARY_KEY_ID" --issuer "$MACOS_NOTARY_ISSUER_ID")
    else
        echo "error: no notary credentials: set MACOS_NOTARY_PROFILE, or MACOS_NOTARY_KEY/_KEY_ID/_ISSUER_ID," >&2
        echo "       or MACOS_SKIP_NOTARIZE=1 to sign only" >&2
        return 1
    fi
}

# Submits one file (a zip of binaries, or a package) and waits for Apple's
# verdict. On anything but Accepted, prints the submission's log and fails.
notarize() {
    local file=$1 work=$2 log status id
    log="$work/submit-$(basename "$file").log"
    echo "==> notarytool submit $(basename "$file")"
    set +e
    xcrun notarytool submit "$file" "${NOTARY_ARGS[@]}" --wait --timeout 30m 2>&1 | tee "$log"
    status=${PIPESTATUS[0]}
    set -e
    id=$(grep -m1 -E '^ *id: ' "$log" | awk '{print $2}' || true)
    if [ "$status" -ne 0 ] || ! grep -qE '^ *status: Accepted' "$log"; then
        echo "error: notarization of $(basename "$file") did not succeed (exit $status)" >&2
        if [ -n "$id" ]; then
            echo "==> notarytool log $id" >&2
            xcrun notarytool log "$id" "${NOTARY_ARGS[@]}" >&2 || true
        fi
        return 1
    fi
    echo "Notarized: submission $id accepted"
}

# Joins the lines of each paragraph of stdin into one line, keeping one blank
# line between paragraphs. The Installer wraps plain text to its own width and
# also breaks at every newline, so hard-wrapped text breaks early.
unwrap_paragraphs() {
    awk '
        NF {
            gsub(/^[ \t]+|[ \t]+$/, "")
            if (open) printf " %s", $0
            else { if (seen) printf "\n"; printf "%s", $0; open = 1; seen = 1 }
            next
        }
        open { printf "\n"; open = 0 }
        END { if (open) printf "\n" }
    '
}

# Prints the productbuild distribution for one product's package: arm64
# only, one hidden choice, no customisation, no scripts. Both packages show the GPL
# (LICENSE.txt) for the user to accept. The runtime also gets the
# welcome, readme and conclusion pages from pkg/macos/, which cover macFUSE:
# the publisher does not mount anything, so it needs none of them. The
# runtime needs macOS 15.4 or later, the first with the FSKit macFUSE mounts
# through (#369); the publisher runs on macOS 12 or later. The casks state the
# same floors, to the major version only.
render_distribution() {
    local product=$1 version=$2 title min_os id="net.defreyssi.$1"
    local pages='    <license file="LICENSE.txt" mime-type="text/plain"/>
'
    case "$product" in
        xearthlayer)
            title="XEarthLayer"
            min_os="15.4"
            pages='    <welcome file="welcome.html" mime-type="text/html"/>
    <readme file="readme.html" mime-type="text/html"/>
'"$pages"'    <conclusion file="conclusion.html" mime-type="text/html"/>
'
            ;;
        xearthlayer-publish)
            title="XEarthLayer Publishing Tools"
            min_os="12.0"
            ;;
        *)
            valid_product "$product"
            return 2
            ;;
    esac
    cat <<EOT
<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
    <title>$title</title>
${pages}    <background file="background.png" alignment="bottomleft" scaling="none"/>
    <background-darkAqua file="background.png" alignment="bottomleft" scaling="none"/>
    <options customize="never" require-scripts="false" hostArchitectures="arm64"/>
    <domains enable_localSystem="true" enable_anywhere="false" enable_currentUserHome="false"/>
    <volume-check>
        <allowed-os-versions>
            <os-version min="$min_os"/>
        </allowed-os-versions>
    </volume-check>
    <choices-outline>
        <line choice="$id"/>
    </choices-outline>
    <choice id="$id" visible="false" title="$title">
        <pkg-ref id="$id"/>
    </choice>
    <pkg-ref id="$id" version="$version" onConclusion="none">$product.pkg</pkg-ref>
</installer-gui-script>
EOT
}
