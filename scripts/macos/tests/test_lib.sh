# shellcheck shell=bash
# shellcheck source=/dev/null
. "$SCRIPTS_DIR/lib.sh"

test_valid_product_accepts_both_products() {
    valid_product xearthlayer || fail "xearthlayer rejected"
    valid_product xearthlayer-publish || fail "xearthlayer-publish rejected"
}

test_valid_product_rejects_other_names() {
    local rc=0
    valid_product xearthlayer-cli 2>/dev/null || rc=$?
    assert_eq "$rc" 2
}

test_select_identity_picks_the_one_application_identity() {
    local got
    got=$(printf '%s\n%s\n' "$APP_ID" "$INSTALLER_ID" | select_identity "Developer ID Application" MACOS_SIGN_IDENTITY)
    assert_eq "$got" "$(printf '1111111111111111111111111111111111111111\tDeveloper ID Application: Sam de Freyssinet (Y7DVMR5MEX)')"
}

test_select_identity_picks_the_one_installer_identity() {
    local got
    got=$(printf '%s\n%s\n' "$APP_ID" "$INSTALLER_ID" | select_identity "Developer ID Installer" MACOS_INSTALLER_IDENTITY)
    assert_eq "$(printf '%s' "$got" | cut -f2)" "Developer ID Installer: Sam de Freyssinet (Y7DVMR5MEX)"
}

test_select_identity_refuses_none() {
    local err rc=0
    err=$(printf '%s\n' "$APP_ID" | select_identity "Developer ID Installer" MACOS_INSTALLER_IDENTITY 2>&1 >/dev/null) || rc=$?
    assert_eq "$rc" 1
    assert_contains "$err" "no valid 'Developer ID Installer' identity"
}

test_select_identity_refuses_several() {
    local err rc=0
    err=$(printf '%s\n%s\n' "$INSTALLER_ID" "$OTHER_INSTALLER_ID" | select_identity "Developer ID Installer" MACOS_INSTALLER_IDENTITY 2>&1 >/dev/null) || rc=$?
    assert_eq "$rc" 1
    assert_contains "$err" "2 'Developer ID Installer' identities found; set MACOS_INSTALLER_IDENTITY"
}

test_notary_args_from_profile() {
    MACOS_NOTARY_PROFILE=xearthlayer set_notary_args
    assert_eq "${NOTARY_ARGS[*]}" "--keychain-profile xearthlayer"
}

test_notary_args_from_api_key() {
    unset MACOS_NOTARY_PROFILE
    MACOS_NOTARY_KEY=/k.p8 MACOS_NOTARY_KEY_ID=KID MACOS_NOTARY_ISSUER_ID=ISS set_notary_args
    assert_eq "${NOTARY_ARGS[*]}" "--key /k.p8 --key-id KID --issuer ISS"
}

test_notary_args_refuse_key_without_ids() {
    local rc=0
    unset MACOS_NOTARY_PROFILE MACOS_NOTARY_KEY_ID MACOS_NOTARY_ISSUER_ID
    MACOS_NOTARY_KEY=/k.p8 set_notary_args 2>/dev/null || rc=$?
    assert_eq "$rc" 1
}

test_notary_args_refuse_no_credentials() {
    local err rc=0
    unset MACOS_NOTARY_PROFILE MACOS_NOTARY_KEY
    err=$(set_notary_args 2>&1) || rc=$?
    assert_eq "$rc" 1
    assert_contains "$err" "no notary credentials"
}

test_notarize_accepted() {
    setup_fakes
    NOTARY_ARGS=(--keychain-profile p)
    local work
    work=$(mktemp -d)
    # shellcheck disable=SC2064  # expand now: locals are gone when the trap fires
    trap "rm -rf '$FAKE_DIR' '$work'" EXIT
    : >"$work/x.pkg"
    notarize "$work/x.pkg" "$work" >/dev/null || fail "accepted submission reported as failure"
    assert_contains "$(cat "$FAKE_LOG")" "xcrun notarytool submit $work/x.pkg --keychain-profile p --wait --timeout 30m"
}

test_notarize_rejected_prints_log() {
    setup_fakes
    NOTARY_ARGS=(--keychain-profile p)
    local work rc=0
    work=$(mktemp -d)
    # shellcheck disable=SC2064  # expand now: locals are gone when the trap fires
    trap "rm -rf '$FAKE_DIR' '$work'" EXIT
    : >"$work/x.pkg"
    FAKE_NOTARY_STATUS=Invalid notarize "$work/x.pkg" "$work" >/dev/null 2>&1 || rc=$?
    assert_eq "$rc" 1
    assert_contains "$(cat "$FAKE_LOG")" "xcrun notarytool log 4f1e-test"
}

test_notarize_failure_without_submission_id_still_reports() {
    setup_fakes
    NOTARY_ARGS=(--keychain-profile p)
    local work err rc
    work=$(mktemp -d)
    # shellcheck disable=SC2064  # expand now: locals are gone when the trap fires
    trap "rm -rf '$FAKE_DIR' '$work'" EXIT
    : >"$work/x.pkg"
    # The caller runs under set -e and pipefail; a missing id line must not abort it
    # silently. A separate bash, because run.sh calls tests inside an `if`, which
    # switches set -e off in everything below it.
    err=$(FAKE_NOTARY_NO_ID=1 bash -c 'set -eo pipefail; . "$1/lib.sh"; NOTARY_ARGS=(--keychain-profile p); notarize "$2" "$3"' \
        _ "$SCRIPTS_DIR" "$work/x.pkg" "$work" 2>&1 >/dev/null)
    rc=$?
    assert_eq "$rc" 1
    assert_contains "$err" "did not succeed"
    assert_not_contains "$(cat "$FAKE_LOG")" "notarytool log"
}

test_distribution_for_runtime() {
    local xml
    xml=$(render_distribution xearthlayer 0.5.0-rc.1)
    assert_contains "$xml" '<title>XEarthLayer</title>'
    assert_contains "$xml" '<welcome file="welcome.html" mime-type="text/html"/>'
    assert_contains "$xml" '<readme file="readme.html" mime-type="text/html"/>'
    assert_contains "$xml" '<license file="LICENSE.txt" mime-type="text/plain"/>'
    assert_contains "$xml" '<conclusion file="conclusion.html" mime-type="text/html"/>'
    assert_contains "$xml" '<background file="background.png" alignment="bottomleft" scaling="none"/>'
    assert_contains "$xml" '<background-darkAqua file="background.png" alignment="bottomleft" scaling="none"/>'
    assert_contains "$xml" 'hostArchitectures="arm64"'
    assert_contains "$xml" '<os-version min="15.4"/>'
    assert_contains "$xml" '<pkg-ref id="net.defreyssi.xearthlayer" version="0.5.0-rc.1" onConclusion="none">xearthlayer.pkg</pkg-ref>'
    if command -v xmllint >/dev/null 2>&1; then
        printf '%s' "$xml" | xmllint --noout - || fail "distribution.xml is not well formed"
    fi
}

test_distribution_for_publisher_has_license_only() {
    local xml
    xml=$(render_distribution xearthlayer-publish 0.5.0)
    assert_contains "$xml" '<title>XEarthLayer Publishing Tools</title>'
    assert_contains "$xml" 'net.defreyssi.xearthlayer-publish'
    assert_contains "$xml" '<os-version min="12.0"/>'
    assert_contains "$xml" '<license file="LICENSE.txt" mime-type="text/plain"/>'
    assert_not_contains "$xml" '<welcome'
    assert_not_contains "$xml" '<readme'
    assert_not_contains "$xml" '<conclusion'
    assert_contains "$xml" '<background file="background.png" alignment="bottomleft" scaling="none"/>'
    assert_contains "$xml" '<background-darkAqua file="background.png" alignment="bottomleft" scaling="none"/>'
    if command -v xmllint >/dev/null 2>&1; then
        printf '%s' "$xml" | xmllint --noout - || fail "distribution.xml is not well formed"
    fi
}

test_unwrap_paragraphs_joins_lines_within_a_paragraph() {
    assert_eq "$(printf 'Title\n\nfirst line\nsecond line\n\nthird\nfourth\n' | unwrap_paragraphs)" \
        "$(printf 'Title\n\nfirst line second line\n\nthird fourth')"
}

test_unwrap_paragraphs_collapses_repeated_blank_lines() {
    assert_eq "$(printf 'a\n\n\n\nb\n' | unwrap_paragraphs)" "$(printf 'a\n\nb')"
}

test_unwrap_paragraphs_trims_line_edges() {
    assert_eq "$(printf '  a  \n  b\n' | unwrap_paragraphs)" "a b"
}

test_distribution_rejects_unknown_product() {
    local rc=0
    render_distribution nope 1.0 >/dev/null 2>&1 || rc=$?
    assert_eq "$rc" 2
}

test_entitlements_for_the_runtime_is_the_library_validation_file() {
    assert_eq "$(entitlements_for target/release/xearthlayer)" "$(cd "$SCRIPTS_DIR/../.." && pwd)/pkg/macos/xearthlayer.entitlements"
}

test_entitlements_for_the_publisher_is_none() {
    assert_eq "$(entitlements_for target/release/xearthlayer-publish)" ""
}

test_the_runtime_entitlements_hold_only_disable_library_validation() {
    local file keys
    file="$(cd "$SCRIPTS_DIR/../.." && pwd)/pkg/macos/xearthlayer.entitlements"
    [ -f "$file" ] || fail "missing $file"
    keys=$(grep -o '<key>[^<]*</key>' "$file")
    assert_eq "$keys" "<key>com.apple.security.cs.disable-library-validation</key>"
    assert_contains "$(tr -d ' \t\n' <"$file")" "<key>com.apple.security.cs.disable-library-validation</key><true/>"
}

test_keychain_args_are_empty_without_a_keychain() {
    . "$SCRIPTS_DIR/lib.sh"
    set_keychain_args
    assert_eq "${#KEYCHAIN_SIGN_ARGS[@]}" 0
    assert_eq "${#KEYCHAIN_LOOKUP_ARGS[@]}" 0
}

test_keychain_args_name_the_keychain() {
    . "$SCRIPTS_DIR/lib.sh"
    local kc
    kc=$(mktemp)
    MACOS_KEYCHAIN="$kc" set_keychain_args || fail "a keychain file was refused"
    MACOS_KEYCHAIN="$kc"
    set_keychain_args
    assert_eq "${KEYCHAIN_SIGN_ARGS[*]}" "--keychain $kc"
    assert_eq "${KEYCHAIN_LOOKUP_ARGS[*]}" "$kc"
    rm -f "$kc"
}

test_keychain_args_refuse_a_missing_file() {
    . "$SCRIPTS_DIR/lib.sh"
    # shellcheck disable=SC2034  # read by set_keychain_args
    MACOS_KEYCHAIN=/nonexistent/x.keychain-db
    ! set_keychain_args 2>/dev/null || fail "a missing keychain was accepted"
}

test_select_identity_names_the_keychain_in_its_error() {
    . "$SCRIPTS_DIR/lib.sh"
    local err
    err=$(MACOS_KEYCHAIN=/k/x.keychain-db select_identity "Developer ID Application" X </dev/null 2>&1) || true
    assert_contains "$err" "/k/x.keychain-db"
    err=$(select_identity "Developer ID Application" X </dev/null 2>&1) || true
    assert_contains "$err" "keychain search list"
}
