# shellcheck shell=bash
SCRIPT="$SCRIPTS_DIR/build-pkg.sh"

# The Installer wraps the license text itself and keeps every newline it is
# given, so each paragraph must be one line. The words must be exactly those
# of the repository's LICENSE, whose GPL text opens with an indented title.
words() { tr -s '[:space:]' ' ' <"$1" | sed 's/^ //; s/ $//'; }

assert_license_is_unwrapped() {
    local license="$SCRIPTS_DIR/../../LICENSE"
    [ -f "$1" ] || fail "no LICENSE.txt in the resources"
    assert_eq "$(words "$1")" "$(words "$license")"
    assert_eq "$(grep -c . "$1")" "$(awk 'NF && !p {n++} {p = NF} END {print n}' "$license")"
}

ids() { printf '%s\n%s' "$APP_ID" "$INSTALLER_ID"; }

test_refuses_non_darwin() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local rc=0
    FAKE_UNAME=Linux "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" >/dev/null 2>&1 || rc=$?
    assert_eq "$rc" 1
}

test_usage_errors_exit_2() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local rc=0
    "$SCRIPT" xearthlayer >/dev/null 2>&1 || rc=$?
    assert_eq "$rc" 2
    rc=0
    "$SCRIPT" nope "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" >/dev/null 2>&1 || rc=$?
    assert_eq "$rc" 2
    rc=0
    "$SCRIPT" xearthlayer "$FAKE_DIR/bin/missing" 0.5.0 "$FAKE_DIR/out/x.pkg" >/dev/null 2>&1 || rc=$?
    assert_eq "$rc" 2
    rc=0
    "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.tar.gz" >/dev/null 2>&1 || rc=$?
    assert_eq "$rc" 2
}

test_builds_signs_notarizes_and_staples_the_runtime() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local out="$FAKE_DIR/out/xearthlayer-v0.5.0-rc.1-arm64-macos.pkg" log
    FAKE_IDENTITIES="$(ids)" FAKE_SPCTL_STATUS="assessments enabled" MACOS_NOTARY_PROFILE=p \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0-rc.1 "$out" >/dev/null 2>&1 || fail "build failed"
    [ -f "$out" ] || fail "no package written"
    log=$(cat "$FAKE_LOG")
    assert_contains "$log" "--identifier net.defreyssi.xearthlayer --version 0.5.0-rc.1 --install-location /"
    assert_contains "$log" "staged: xearthlayer"
    assert_contains "$log" "--timestamp --sign Developer ID Installer: Sam de Freyssinet (Y7DVMR5MEX) $out"
    assert_contains "$log" "xcrun notarytool submit $out --keychain-profile p"
    assert_contains "$log" "xcrun stapler staple $out"
    assert_contains "$log" "xcrun stapler validate $out"
    assert_contains "$log" "spctl --assess --type install -vv $out"
    assert_contains "$(cat "$FAKE_DIR/distribution.xml")" '<welcome file="welcome.html"'
    assert_eq "$(LC_ALL=C sort "$FAKE_DIR/resources.txt")" \
        "$(printf '%s\n' LICENSE.txt background.png conclusion.html readme.html welcome.html | LC_ALL=C sort)"
    assert_license_is_unwrapped "$FAKE_DIR/resources/LICENSE.txt"
}

test_publisher_package_has_license_page_only() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer-publish"
    FAKE_IDENTITIES="$(ids)" MACOS_SKIP_NOTARIZE=1 \
        "$SCRIPT" xearthlayer-publish "$FAKE_DIR/bin/xearthlayer-publish" 0.5.0 "$FAKE_DIR/out/p.pkg" >/dev/null 2>&1 \
        || fail "build failed"
    assert_contains "$(cat "$FAKE_LOG")" "staged: xearthlayer-publish"
    assert_not_contains "$(cat "$FAKE_DIR/distribution.xml")" "<welcome"
    assert_eq "$(LC_ALL=C sort "$FAKE_DIR/resources.txt")" "$(printf '%s\n' LICENSE.txt background.png)"
    assert_license_is_unwrapped "$FAKE_DIR/resources/LICENSE.txt"
}

test_explicit_identity_skips_lookup() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    MACOS_INSTALLER_IDENTITY="Developer ID Installer: X (Y)" MACOS_SKIP_NOTARIZE=1 \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" >/dev/null 2>&1 || fail "build failed"
    assert_not_contains "$(cat "$FAKE_LOG")" "security find-identity"
    assert_contains "$(cat "$FAKE_LOG")" "--timestamp --sign Developer ID Installer: X (Y)"
}

test_refuses_two_installer_identities() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local err rc=0
    err=$(FAKE_IDENTITIES="$(printf '%s\n%s' "$INSTALLER_ID" "$OTHER_INSTALLER_ID")" MACOS_SKIP_NOTARIZE=1 \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" 2>&1) || rc=$?
    assert_eq "$rc" 1
    assert_contains "$err" "set MACOS_INSTALLER_IDENTITY"
    assert_not_contains "$(cat "$FAKE_LOG")" "productbuild"
}

test_skip_notarize_signs_only() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    FAKE_IDENTITIES="$(ids)" MACOS_SKIP_NOTARIZE=1 \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" >/dev/null 2>&1 || fail "build failed"
    assert_contains "$(cat "$FAKE_LOG")" "productbuild"
    assert_not_contains "$(cat "$FAKE_LOG")" "notarytool"
    assert_not_contains "$(cat "$FAKE_LOG")" "stapler"
}

test_fails_when_notarization_is_rejected() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local rc=0
    FAKE_IDENTITIES="$(ids)" FAKE_NOTARY_STATUS=Invalid MACOS_NOTARY_PROFILE=p \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" >/dev/null 2>&1 || rc=$?
    assert_eq "$rc" 1
    assert_not_contains "$(cat "$FAKE_LOG")" "stapler staple"
}

test_fails_when_gatekeeper_does_not_see_notarization() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local err rc=0
    err=$(FAKE_IDENTITIES="$(ids)" FAKE_SPCTL_STATUS="assessments enabled" FAKE_SPCTL_SOURCE="Unnotarized Developer ID" MACOS_NOTARY_PROFILE=p \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" 2>&1) || rc=$?
    assert_eq "$rc" 1
    assert_contains "$err" "Gatekeeper does not report"
}

test_refuses_without_notary_credentials_before_building() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local rc=0
    unset MACOS_NOTARY_PROFILE MACOS_NOTARY_KEY
    FAKE_IDENTITIES="$(ids)" "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" >/dev/null 2>&1 || rc=$?
    assert_eq "$rc" 1
    assert_not_contains "$(cat "$FAKE_LOG")" "pkgbuild"
}

test_skips_assessment_when_gatekeeper_assessments_are_disabled() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local out rc=0
    out=$(FAKE_IDENTITIES="$(ids)" MACOS_NOTARY_PROFILE=p \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" 2>&1) || rc=$?
    assert_eq "$rc" 0
    assert_contains "$out" "Gatekeeper assessments are disabled on this host"
    assert_contains "$(cat "$FAKE_LOG")" "stapler validate"
    assert_not_contains "$(cat "$FAKE_LOG")" "spctl --assess"
}

test_fails_when_gatekeeper_rejects_the_package() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local err rc=0
    err=$(FAKE_IDENTITIES="$(ids)" FAKE_SPCTL_STATUS="assessments enabled" FAKE_SPCTL_REJECT=1 MACOS_NOTARY_PROFILE=p \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" 2>&1) || rc=$?
    assert_eq "$rc" 1
    assert_contains "$err" "Gatekeeper rejected"
}

test_retries_stapling_after_a_transient_failure() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local rc=0 n
    FAKE_IDENTITIES="$(ids)" FAKE_STAPLE_FAILURES=1 MACOS_STAPLE_RETRY_DELAY=0 MACOS_NOTARY_PROFILE=p \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" >/dev/null 2>&1 || rc=$?
    assert_eq "$rc" 0
    n=$(grep -c "xcrun stapler staple" "$FAKE_LOG")
    assert_eq "$n" 2
}

test_fails_when_stapling_never_succeeds() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local err rc=0 n
    err=$(FAKE_IDENTITIES="$(ids)" FAKE_STAPLE_FAILURES=3 MACOS_STAPLE_RETRY_DELAY=0 MACOS_NOTARY_PROFILE=p \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" 2>&1) || rc=$?
    assert_eq "$rc" 1
    assert_contains "$err" "attempt 1: stapler staple failed"
    n=$(grep -c "xcrun stapler staple" "$FAKE_LOG")
    assert_eq "$n" 3
}

# The Installer's pages send users to the website's docs, never to the source
# repository: the docs are written for users and follow the release.
test_installer_pages_link_to_the_website_docs() {
    local page links
    for page in "$SCRIPTS_DIR"/../../pkg/macos/*.html; do
        assert_not_contains "$(cat "$page")" "github.com"
    done
    links=$(grep -ho 'href="[^"]*"' "$SCRIPTS_DIR"/../../pkg/macos/*.html | grep -v 'href="https://macfuse.io"' | sort -u)
    [ -n "$links" ] || fail "no documentation links found"
    while IFS= read -r link; do
        case "$link" in
            'href="https://xearthlayer.app/docs/'*) ;;
            *) fail "link outside xearthlayer.app/docs: $link" ;;
        esac
    done <<<"$links"
}

test_names_the_keychain_when_one_is_set() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    : >"$FAKE_DIR/signing.keychain-db"
    local kc="$FAKE_DIR/signing.keychain-db" log
    FAKE_IDENTITIES="$(ids)" MACOS_KEYCHAIN="$kc" MACOS_SKIP_NOTARIZE=1 \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" >/dev/null 2>&1 || fail "build failed"
    log=$(cat "$FAKE_LOG")
    assert_contains "$log" "security find-identity -v -p basic $kc"
    assert_contains "$log" "--timestamp --keychain $kc --sign Developer ID Installer: Sam de Freyssinet (Y7DVMR5MEX) $FAKE_DIR/out/x.pkg"
}

test_does_not_name_a_keychain_when_none_is_set() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    FAKE_IDENTITIES="$(ids)" MACOS_SKIP_NOTARIZE=1 \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" >/dev/null 2>&1 || fail "build failed"
    assert_not_contains "$(cat "$FAKE_LOG")" "--keychain "
    assert_contains "$(cat "$FAKE_LOG")" "security find-identity -v -p basic"$'\n'
}

test_refuses_a_keychain_that_is_not_a_file() {
    setup_fakes
    make_exe "$FAKE_DIR/bin/xearthlayer"
    local err rc=0
    err=$(FAKE_IDENTITIES="$(ids)" MACOS_KEYCHAIN="$FAKE_DIR/missing.keychain-db" MACOS_SKIP_NOTARIZE=1 \
        "$SCRIPT" xearthlayer "$FAKE_DIR/bin/xearthlayer" 0.5.0 "$FAKE_DIR/out/x.pkg" 2>&1) || rc=$?
    assert_eq "$rc" 1
    assert_contains "$err" "MACOS_KEYCHAIN"
    assert_not_contains "$(cat "$FAKE_LOG")" "productbuild"
}
