#!/bin/bash
set -euo pipefail

if [ "$(uname -s)" != Darwin ]; then
    printf 'test_release: SKIP (macOS required)\n'
    exit 0
fi

test_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
packaging_dir=$(CDPATH= cd -- "$test_dir/.." && pwd -P)
# shellcheck source=../brand.env
. "$packaging_dir/brand.env"
work=$(mktemp -d "${TMPDIR:-/tmp}/$BRAND_SLUG-release-test.XXXXXX")
preview_mount="$work/preview-mount"
cleanup() {
    /usr/bin/hdiutil detach -force "$preview_mount" >/dev/null 2>&1 || true
    rm -rf -- "$work"
}
trap cleanup EXIT HUP INT TERM
umask 022

fail() {
    printf 'test_release: %s\n' "$*" >&2
    exit 1
}

for tool in cc codesign ditto git lipo perl plutil; do
    command -v "$tool" >/dev/null 2>&1 || fail "$tool is required"
done

hostile_bin="$work/hostile-bin"
hostile_marker="$work/hostile-tool-used"
mkdir -m 0700 -- "$hostile_bin"
for tool in codesign ditto git lipo plutil stat xcrun; do
    printf '#!/bin/sh\nprintf used >%s\nexit 99\n' "$hostile_marker" >"$hostile_bin/$tool"
    chmod 0755 "$hostile_bin/$tool"
done

mkdir -p -- "$work/bin" "$work/output"
agent_bundle_id=$BRAND_AGENT_BUNDLE_ID
ui_id=$BRAND_UI_BUNDLE_ID
launcher_name=$BRAND_LAUNCHER_BIN
agent_name=$BRAND_AGENT_BIN
ui_name=$BRAND_UI_BIN
app_bundle=$BRAND_APP_BUNDLE
agent_rel="Contents/Library/LoginItems/$BRAND_AGENT_BUNDLE"
ui_rel="Contents/Resources/frontends/$ui_id/$BRAND_UI_BUNDLE"
host_ui_rel="Contents/MacOS/$ui_name"
icon_rel="Contents/Resources/$BRAND_ICON_NAME.icns"
versions=("${BRAND_ENV_PREFIX}_BUNDLE_SHORT_VERSION=0.4.0" "${BRAND_ENV_PREFIX}_BUNDLE_BUILD_VERSION=0.4.0")

# Usage: universal_fixture OUTPUT MARKER; an empty MARKER builds an unmarked (dev-form) binary.
universal_fixture() {
    local output=$1
    local marker=$2
    local architecture
    for architecture in arm64 x86_64; do
        if [ -n "$marker" ]; then
            printf '%s\n' \
                "__attribute__((used)) static const char identity[] = \"$marker\";" \
                'int main(void) { return identity[0] == 0; }'
        else
            printf '%s\n' 'int main(void) { return 0; }'
        fi | cc -arch "$architecture" -x c - -o "$output-$architecture"
    done
    lipo -create "$output-arm64" "$output-x86_64" -output "$output"
    chmod 0755 "$output"
}
universal_fixture "$work/bin/$launcher_name" "maild-agent-bundle-id:$agent_bundle_id"
universal_fixture "$work/bin/$agent_name" "maild-agent-bundle-id:$agent_bundle_id"
universal_fixture "$work/bin/$ui_name" "maild-ui-embedded:$ui_id"
universal_fixture "$work/bin/$ui_name-dev-form" ''

bundle="$work/output/unsigned/$app_bundle"
env "${versions[@]}" \
    "$packaging_dir/build-bundle.sh" \
        --launcher-bin "$work/bin/$launcher_name" \
        --agent-bin "$work/bin/$agent_name" \
        --output "$bundle" >/dev/null

partial="$work/output/partial/$app_bundle"
mkdir -p -- "$(dirname -- "$partial")"
ditto --noqtn --noextattr --noacl "$bundle" "$partial"
partial_agent="$partial/$agent_rel"
/usr/bin/codesign --force --sign - --options runtime --timestamp=none "$partial_agent" >/dev/null
if env "${versions[@]}" \
    "$packaging_dir/verify-bundle.sh" "$partial" >/dev/null 2>&1; then
    fail 'structural verifier accepted a partially signed bundle'
fi

signed="$work/output/signed/$app_bundle"
mkdir -p -- "$(dirname -- "$signed")"
ditto --noqtn --noextattr --noacl "$bundle" "$signed"
signed_agent="$signed/$agent_rel"
signed_ui="$signed/$ui_rel"
/usr/bin/codesign --force --sign - --options runtime --timestamp=none "$signed_ui" >/dev/null
# Signing rewrote the UI Mach-O: the stale recovery checksum must be rejected until resealed.
if env "${versions[@]}" \
    "$packaging_dir/verify-bundle.sh" "$signed" >/dev/null 2>&1; then
    fail 'structural verifier accepted a signed UI with a stale recovery checksum'
fi
"$packaging_dir/seal-recovery-payload.sh" "$signed"
/usr/bin/codesign --force --sign - --options runtime --timestamp=none "$signed_agent" >/dev/null
/usr/bin/codesign --force --sign - --identifier "$ui_id" --options runtime --timestamp=none \
    "$signed/$host_ui_rel" >/dev/null
/usr/bin/codesign --force --sign - --options runtime --timestamp=none "$signed" >/dev/null
host_ui_details=$(/usr/bin/codesign --display --verbose=4 "$signed/$host_ui_rel" 2>&1)
printf '%s\n' "$host_ui_details" | LC_ALL=C grep -Eq \
    '^CodeDirectory .* flags=.*[(].*runtime.*[)]' ||
    fail 'single-host UI was not signed with the hardened runtime'
printf '%s\n' "$host_ui_details" | LC_ALL=C grep -Fqx "Identifier=$ui_id" ||
    fail "single-host UI signing identifier is not $ui_id"
signed_details=$(/usr/bin/codesign --display --verbose=4 "$signed_agent" 2>&1)
printf '%s\n' "$signed_details" | LC_ALL=C grep -Eq \
    '^CodeDirectory .* flags=.*[(].*runtime.*[)]' ||
    fail 'codesign details did not expose the hardened runtime flag'
entitlements_file="$work/extracted-entitlements.plist"
: >"$entitlements_file"
/usr/bin/codesign --display --entitlements "$entitlements_file" "$signed_agent" \
    >/dev/null 2>&1 || fail 'codesign could not extract entitlements to a file'
[ ! -s "$entitlements_file" ] || fail 'ad hoc fixture unexpectedly contains entitlements'
env "${versions[@]}" \
    "$packaging_dir/verify-bundle.sh" "$signed" >/dev/null
/usr/bin/codesign --verify --deep --strict=all --verbose=4 "$signed" >/dev/null 2>&1 ||
    fail 'inside-out ad hoc fixture did not verify'

# Signed bundles must carry 0755 _CodeSignature directories and 0644 CodeResources files;
# default verify-bundle.sh rejects restrictive 0600/0700 modes leaked by older preview builds,
# while --allow-missing-helper-icons accepts legacy 0600/0700 on already-installed pre-upgrade
# bundles (and still rejects insecure modes like 0666/0777).
for sig_dir in \
    "$signed/Contents/_CodeSignature" \
    "$signed_agent/Contents/_CodeSignature" \
    "$signed_ui/Contents/_CodeSignature"; do
    chmod 0600 "$sig_dir/CodeResources"
    if env "${versions[@]}" \
        "$packaging_dir/verify-bundle.sh" "$signed" >/dev/null 2>"$work/sig-mode.stderr"; then
        fail "structural verifier accepted 0600 CodeResources: $sig_dir/CodeResources"
    fi
    grep -F 'unexpected permissions' "$work/sig-mode.stderr" >/dev/null ||
        fail "0600 CodeResources failed at the wrong gate: $sig_dir/CodeResources"
    env "${versions[@]}" \
        "$packaging_dir/verify-bundle.sh" --allow-missing-helper-icons "$signed" >/dev/null ||
        fail "legacy verifier rejected pre-upgrade 0600 CodeResources: $sig_dir/CodeResources"

    chmod 0666 "$sig_dir/CodeResources"
    if env "${versions[@]}" \
        "$packaging_dir/verify-bundle.sh" "$signed" >/dev/null 2>&1; then
        fail "structural verifier accepted world-writable 0666 CodeResources: $sig_dir/CodeResources"
    fi
    if env "${versions[@]}" \
        "$packaging_dir/verify-bundle.sh" --allow-missing-helper-icons "$signed" \
        >/dev/null 2>"$work/sig-insecure-file.stderr"; then
        fail "legacy verifier accepted insecure 0666 CodeResources: $sig_dir/CodeResources"
    fi
    grep -F 'unexpected permissions' "$work/sig-insecure-file.stderr" >/dev/null ||
        fail "0666 CodeResources failed at the wrong gate under legacy mode: $sig_dir/CodeResources"
    chmod 0644 "$sig_dir/CodeResources"

    chmod 0700 "$sig_dir"
    if env "${versions[@]}" \
        "$packaging_dir/verify-bundle.sh" "$signed" >/dev/null 2>"$work/sig-dir-mode.stderr"; then
        fail "structural verifier accepted 0700 _CodeSignature: $sig_dir"
    fi
    grep -F 'unexpected permissions' "$work/sig-dir-mode.stderr" >/dev/null ||
        fail "0700 _CodeSignature failed at the wrong gate: $sig_dir"
    env "${versions[@]}" \
        "$packaging_dir/verify-bundle.sh" --allow-missing-helper-icons "$signed" >/dev/null ||
        fail "legacy verifier rejected pre-upgrade 0700 _CodeSignature: $sig_dir"

    chmod 0777 "$sig_dir"
    if env "${versions[@]}" \
        "$packaging_dir/verify-bundle.sh" "$signed" >/dev/null 2>&1; then
        fail "structural verifier accepted world-writable 0777 _CodeSignature: $sig_dir"
    fi
    if env "${versions[@]}" \
        "$packaging_dir/verify-bundle.sh" --allow-missing-helper-icons "$signed" \
        >/dev/null 2>"$work/sig-insecure-dir.stderr"; then
        fail "legacy verifier accepted insecure 0777 _CodeSignature: $sig_dir"
    fi
    grep -F 'unexpected permissions' "$work/sig-insecure-dir.stderr" >/dev/null ||
        fail "0777 _CodeSignature failed at the wrong gate under legacy mode: $sig_dir"
    chmod 0755 "$sig_dir"
done
env "${versions[@]}" \
    "$packaging_dir/verify-bundle.sh" "$signed" >/dev/null

# Copy the sealed fixture, apply one mutation, and require the deep verifier to reject it.
reject_signed_variant() {
    local name=$1
    local description=$2
    local variant="$work/output/$name/$app_bundle"
    shift 2
    mkdir -p -- "$(dirname -- "$variant")"
    ditto --noqtn --noextattr --noacl "$signed" "$variant"
    "$@" "$variant"
    if /usr/bin/codesign --verify --deep --strict=all --verbose=4 "$variant" \
        >/dev/null 2>&1; then
        fail "deep signature verification accepted $description"
    fi
}
tamper_host_ui() { printf 'x' >>"$1/$host_ui_rel"; }
unsign_host_ui() { /usr/bin/codesign --remove-signature "$1/$host_ui_rel"; }
swap_dev_form_host_ui() {
    cp -X -- "$work/bin/$ui_name-dev-form" "$1/$host_ui_rel"
    chmod 0755 "$1/$host_ui_rel"
}
drop_app_icon() { rm -- "$1/$icon_rel"; }
drop_agent_icon() { rm -- "$1/$agent_rel/$icon_rel"; }
reject_signed_variant tampered-host-ui "a tampered $host_ui_rel" tamper_host_ui
reject_signed_variant unsigned-host-ui "an unsigned $host_ui_rel" unsign_host_ui
reject_signed_variant dev-form-host-ui "a substituted non-embedded $ui_name" \
    swap_dev_form_host_ui
if env "${versions[@]}" \
    "$packaging_dir/verify-bundle.sh" "$work/output/dev-form-host-ui/$app_bundle" \
    >/dev/null 2>&1; then
    fail "structural verifier accepted a non-embedded signed $host_ui_rel"
fi
reject_signed_variant missing-icon "a removed $icon_rel" drop_app_icon
if env "${versions[@]}" \
    "$packaging_dir/verify-bundle.sh" "$work/output/missing-icon/$app_bundle" \
    >/dev/null 2>&1; then
    fail "structural verifier accepted a signed bundle without $BRAND_ICON_NAME.icns"
fi
reject_signed_variant missing-agent-icon "a removed $agent_rel/$icon_rel" drop_agent_icon
if env "${versions[@]}" \
    "$packaging_dir/verify-bundle.sh" "$work/output/missing-agent-icon/$app_bundle" \
    >/dev/null 2>&1; then
    fail "structural verifier accepted a signed bundle without $agent_rel/$icon_rel"
fi

# Non-default short-version + monotonic build-version (preview CI pattern) propagates into all 3
# plists and passes verify-bundle.sh only when the matching version pair is supplied.
preview_versioned="$work/output/preview-versioned/$app_bundle"
env "${BRAND_ENV_PREFIX}_BUNDLE_SHORT_VERSION=0.4.0" \
    "${BRAND_ENV_PREFIX}_BUNDLE_BUILD_VERSION=123" \
    "$packaging_dir/build-bundle.sh" \
        --launcher-bin "$work/bin/$launcher_name" \
        --agent-bin "$work/bin/$agent_name" \
        --output "$preview_versioned" >/dev/null
for plist in \
    "$preview_versioned/Contents/Info.plist" \
    "$preview_versioned/$agent_rel/Contents/Info.plist" \
    "$preview_versioned/$ui_rel/Contents/Info.plist"; do
    [ "$(plutil -extract CFBundleShortVersionString raw "$plist")" = 0.4.0 ] ||
        fail "preview short version did not propagate to $plist"
    [ "$(plutil -extract CFBundleVersion raw "$plist")" = 123 ] ||
        fail "preview monotonic build version did not propagate to $plist"
done
env "${BRAND_ENV_PREFIX}_BUNDLE_SHORT_VERSION=0.4.0" \
    "${BRAND_ENV_PREFIX}_BUNDLE_BUILD_VERSION=123" \
    "$packaging_dir/verify-bundle.sh" "$preview_versioned" >/dev/null
if env "${BRAND_ENV_PREFIX}_BUNDLE_SHORT_VERSION=0.4.0" \
    "${BRAND_ENV_PREFIX}_BUNDLE_BUILD_VERSION=1" \
    "$packaging_dir/verify-bundle.sh" "$preview_versioned" >/dev/null 2>&1; then
    fail 'verifier accepted a preview bundle under a mismatched build version'
fi

# Legacy pre-upgrade bundle without Agent icon: verify-release.sh rejects it by default, and
# forwards --allow-missing-helper-icons (and legacy --allow-missing-agent-icon) to verify-bundle.sh.
legacy_no_agent_icon="$work/output/legacy-no-agent-icon/$app_bundle"
mkdir -p -- "$(dirname -- "$legacy_no_agent_icon")"
ditto --noqtn --noextattr --noacl "$bundle" "$legacy_no_agent_icon"
rm -- "$legacy_no_agent_icon/$agent_rel/$icon_rel"
rmdir -- "$legacy_no_agent_icon/$agent_rel/Contents/Resources"
plutil -remove CFBundleIconFile "$legacy_no_agent_icon/$agent_rel/Contents/Info.plist"
if "$packaging_dir/verify-release.sh" --app "$legacy_no_agent_icon" --version 0.4.0 \
    >/dev/null 2>"$work/legacy-strict.stderr"; then
    fail 'release verifier accepted a bundle without Agent icon by default'
fi
grep -F 'provisional App bundle identifier cannot be released' \
    "$work/legacy-strict.stderr" >/dev/null &&
    fail 'strict release verifier skipped missing Agent icon check'
for legacy_flag in --allow-missing-helper-icons --allow-missing-agent-icon; do
    if "$packaging_dir/verify-release.sh" --app "$legacy_no_agent_icon" --version 0.4.0 "$legacy_flag" \
        >/dev/null 2>"$work/legacy-allowed.stderr"; then
        fail "release verifier accepted provisional bundle with $legacy_flag"
    fi
    grep -F 'provisional App bundle identifier cannot be released' \
        "$work/legacy-allowed.stderr" >/dev/null ||
        fail "release verifier with $legacy_flag did not pass verify-bundle.sh"
done

bad_order="$work/output/bad-order/$app_bundle"
mkdir -p -- "$(dirname -- "$bad_order")"
ditto --noqtn --noextattr --noacl "$signed" "$bad_order"
bad_agent="$bad_order/$agent_rel"
plutil -replace CFBundleVersion -string 0.4.1 "$bad_agent/Contents/Info.plist"
/usr/bin/codesign --force --sign - --options runtime --timestamp=none "$bad_agent" >/dev/null
if /usr/bin/codesign --verify --deep --strict=all --verbose=4 "$bad_order" \
    >/dev/null 2>&1; then
    fail 'top-level signature survived mutation of the nested Agent'
fi

if PATH="$hostile_bin:$PATH" "$packaging_dir/verify-release.sh" \
    --app "$signed" --version 0.4.0 \
    >"$work/verify-release.stdout" 2>"$work/verify-release.stderr"; then
    fail 'release verifier accepted a provisional ad hoc bundle'
fi
grep -F 'provisional App bundle identifier cannot be released' \
    "$work/verify-release.stderr" >/dev/null ||
    fail 'release verifier did not fail at the provisional identity gate'
[ ! -e "$hostile_marker" ] || fail 'release verifier trusted an injected Apple tool path'

fixture_repo="$work/repo"
mkdir -p -- \
    "$fixture_repo/packaging" \
    "$fixture_repo/crates/maild" \
    "$fixture_repo/crates/maild-launcher" \
    "$fixture_repo/crates/maild-ui"
cp -R -- "$packaging_dir" "$fixture_repo/packaging/macos"
printf '[package]\nname = "maild"\nversion = "0.4.0"\nedition = "2021"\n' \
    >"$fixture_repo/crates/maild/Cargo.toml"
printf '[package]\nname = "maild-launcher"\nversion = "0.4.0"\nedition = "2021"\n' \
    >"$fixture_repo/crates/maild-launcher/Cargo.toml"
printf '[package]\nname = "maild-ui"\nversion = "0.4.0"\nedition = "2021"\n' \
    >"$fixture_repo/crates/maild-ui/Cargo.toml"
git -C "$fixture_repo" init -q
git -C "$fixture_repo" config user.name 'Packaging Test'
git -C "$fixture_repo" config user.email 'packaging-test@example.invalid'
git -C "$fixture_repo" add -A
git -C "$fixture_repo" commit -qm fixture
git -C "$fixture_repo" tag v0.4.0

if PATH="$hostile_bin:$PATH" "$fixture_repo/packaging/macos/release-bundle.sh" \
    --app "$bundle" --version 0.4.0 --preflight-only \
    >"$work/preflight.stdout" 2>"$work/preflight.stderr"; then
    fail 'release preflight accepted provisional identities'
fi
grep -F 'provisional App bundle identifier cannot be released' \
    "$work/preflight.stderr" >/dev/null ||
    fail 'release preflight did not reach the provisional identity gate'
[ ! -e "$hostile_marker" ] || fail 'release preflight trusted an injected Apple tool path'

printf 'dirty\n' >"$fixture_repo/untracked"
if "$fixture_repo/packaging/macos/release-bundle.sh" \
    --app "$bundle" --version 0.4.0 --preflight-only \
    >/dev/null 2>"$work/dirty.stderr"; then
    fail 'release preflight accepted a dirty worktree'
fi
grep -F 'release requires a clean worktree' "$work/dirty.stderr" >/dev/null ||
    fail 'dirty worktree failed at the wrong gate'
rm -- "$fixture_repo/untracked"

git -C "$fixture_repo" tag -d v0.4.0 >/dev/null
git -C "$fixture_repo" tag release-0.4.0
if "$fixture_repo/packaging/macos/release-bundle.sh" \
    --app "$bundle" --version 0.4.0 --preflight-only \
    >/dev/null 2>"$work/tag.stderr"; then
    fail 'release preflight accepted a non-vX.Y.Z tag'
fi
grep -F 'HEAD must have the exact release tag v0.4.0' "$work/tag.stderr" >/dev/null ||
    fail 'non-release tag failed at the wrong gate'

# Freeze non-provisional IDs (what editing brand.toml + sync-brand.sh produces) and rewrite
# the same-length identity marker in both fixture slices so a successful formal preflight can
# reach later security gates. The repository identity must still be the provisional
# dev.<slug>.* namespace, and dev. -> com. keeps every marker the same length.
git -C "$fixture_repo" tag -d release-0.4.0 >/dev/null
for provisional in "$BRAND_APP_BUNDLE_ID" "$BRAND_AGENT_BUNDLE_ID"; do
    case "$provisional" in
        "dev.$BRAND_SLUG".*) ;;
        *) fail "repository bundle identifier is not provisional dev.$BRAND_SLUG.*: $provisional" ;;
    esac
done
formal_app_id="com.${BRAND_APP_BUNDLE_ID#dev.}"
formal_agent_id="com.${BRAND_AGENT_BUNDLE_ID#dev.}"
printf '%s\n' "$formal_app_id" >"$fixture_repo/packaging/macos/app-bundle-id.txt"
printf '%s\n' "$formal_agent_id" >"$fixture_repo/packaging/macos/agent-bundle-id.txt"
sed -i '' \
    -e "s/^BRAND_APP_BUNDLE_ID=.*/BRAND_APP_BUNDLE_ID=$formal_app_id/" \
    -e "s/^BRAND_AGENT_BUNDLE_ID=.*/BRAND_AGENT_BUNDLE_ID=$formal_agent_id/" \
    "$fixture_repo/packaging/macos/brand.env"
git -C "$fixture_repo" add packaging/macos/app-bundle-id.txt \
    packaging/macos/agent-bundle-id.txt \
    packaging/macos/brand.env
git -C "$fixture_repo" commit -qm 'freeze fixture identities'
git -C "$fixture_repo" tag v0.4.0

formal_bundle="$work/output/formal/$app_bundle"
mkdir -p -- "$(dirname -- "$formal_bundle")"
ditto --noqtn --noextattr --noacl "$bundle" "$formal_bundle"
formal_agent="$formal_bundle/$agent_rel"
plutil -replace CFBundleIdentifier -string "$formal_app_id" \
    "$formal_bundle/Contents/Info.plist"
plutil -replace CFBundleIdentifier -string "$formal_agent_id" \
    "$formal_agent/Contents/Info.plist"
FROM_ID=$BRAND_AGENT_BUNDLE_ID TO_ID=$formal_agent_id perl -pi -e 's/\Q$ENV{FROM_ID}\E/$ENV{TO_ID}/g' \
    "$formal_bundle/Contents/MacOS/$launcher_name" \
    "$formal_agent/Contents/MacOS/$agent_name"
chmod 0755 "$formal_bundle/Contents/MacOS/$launcher_name" \
    "$formal_agent/Contents/MacOS/$agent_name"
env "${versions[@]}" \
    "$fixture_repo/packaging/macos/verify-bundle.sh" "$formal_bundle" >/dev/null
if "$fixture_repo/packaging/macos/release-bundle.sh" \
    --app "$formal_bundle" --version 0.4.0 --preflight-only \
    >/dev/null 2>"$work/team-unset.stderr"; then
    fail 'release preflight accepted an UNSET trusted Team ID'
fi
grep -F 'trusted Team ID is UNSET' "$work/team-unset.stderr" >/dev/null ||
    fail 'UNSET trusted Team ID failed at the wrong gate'

printf 'ABCDE12345\nSECONDTEAM\n' >"$fixture_repo/packaging/macos/team-id.txt"
git -C "$fixture_repo" add packaging/macos/team-id.txt
git -C "$fixture_repo" commit -qm 'add malformed fixture Team ID'
git -C "$fixture_repo" tag -f v0.4.0 >/dev/null
if "$fixture_repo/packaging/macos/release-bundle.sh" \
    --app "$formal_bundle" --version 0.4.0 --preflight-only \
    >/dev/null 2>"$work/team-lines.stderr"; then
    fail 'release preflight accepted multiple trusted Team ID lines'
fi
grep -F 'trusted Team ID manifest must contain exactly one line' \
    "$work/team-lines.stderr" >/dev/null ||
    fail 'multi-line trusted Team ID failed at the wrong gate'

printf 'ABCDE12345\n' >"$fixture_repo/packaging/macos/team-id.txt"
git -C "$fixture_repo" add packaging/macos/team-id.txt
git -C "$fixture_repo" commit -qm 'freeze fixture Team ID'
git -C "$fixture_repo" tag -f v0.4.0 >/dev/null
"$fixture_repo/packaging/macos/release-bundle.sh" \
    --app "$formal_bundle" --version 0.4.0 --preflight-only >/dev/null

formal_signed="$work/output/formal-signed/$app_bundle"
mkdir -p -- "$(dirname -- "$formal_signed")"
ditto --noqtn --noextattr --noacl "$formal_bundle" "$formal_signed"
formal_signed_agent="$formal_signed/$agent_rel"
formal_signed_ui="$formal_signed/$ui_rel"
/usr/bin/codesign --force --sign - --options runtime --timestamp=none \
    "$formal_signed_ui" >/dev/null
"$fixture_repo/packaging/macos/seal-recovery-payload.sh" "$formal_signed"
/usr/bin/codesign --force --sign - --options runtime --timestamp=none \
    "$formal_signed_agent" >/dev/null
formal_unsigned_host="$work/output/formal-unsigned-host/$app_bundle"
mkdir -p -- "$(dirname -- "$formal_unsigned_host")"
ditto --noqtn --noextattr --noacl "$formal_signed" "$formal_unsigned_host"
/usr/bin/codesign --force --sign - --identifier "$ui_id" --options runtime \
    --timestamp=none "$formal_signed/$host_ui_rel" >/dev/null
/usr/bin/codesign --force --sign - --options runtime --timestamp=none \
    "$formal_signed" >/dev/null
if "$fixture_repo/packaging/macos/verify-release.sh" \
    --app "$formal_signed" --version 0.4.0 \
    >/dev/null 2>"$work/trusted-team.stderr"; then
    fail 'release verifier accepted a candidate outside the trusted Team ID'
fi
grep -F 'TeamIdentifier does not match ABCDE12345' "$work/trusted-team.stderr" >/dev/null ||
    fail 'candidate Team mismatch failed at the wrong gate'

# Skipping the explicit host UI signature leaves only a plain (linker-style) ad hoc
# signature without the hardened runtime; the release verifier must name the host UI.
/usr/bin/codesign --force --sign - "$formal_unsigned_host/$host_ui_rel" >/dev/null
/usr/bin/codesign --force --sign - --options runtime --timestamp=none \
    "$formal_unsigned_host" >/dev/null
if "$fixture_repo/packaging/macos/verify-release.sh" \
    --app "$formal_unsigned_host" --version 0.4.0 \
    >/dev/null 2>"$work/unsigned-host.stderr"; then
    fail 'release verifier accepted a host UI without its explicit signature'
fi
grep -F "$BRAND_PRODUCT_NAME host UI signing identifier does not match $ui_id" \
    "$work/unsigned-host.stderr" >/dev/null ||
    fail 'host UI missing explicit signature failed at the wrong gate'

formal_stripped_host="$work/output/formal-stripped-host/$app_bundle"
mkdir -p -- "$(dirname -- "$formal_stripped_host")"
ditto --noqtn --noextattr --noacl "$formal_signed" "$formal_stripped_host"
/usr/bin/codesign --remove-signature "$formal_stripped_host/$host_ui_rel"
if "$fixture_repo/packaging/macos/verify-release.sh" \
    --app "$formal_stripped_host" --version 0.4.0 \
    >/dev/null 2>"$work/stripped-host.stderr"; then
    fail 'release verifier accepted a host UI whose signature was stripped after sealing'
fi
grep -F "$BRAND_PRODUCT_NAME host UI code signature is invalid" "$work/stripped-host.stderr" >/dev/null ||
    fail 'stripped host UI signature failed at the wrong gate'

printf '[package]\nname = "maild-launcher"\nversion = "0.4.1"\nedition = "2021"\n' \
    >"$fixture_repo/crates/maild-launcher/Cargo.toml"
git -C "$fixture_repo" add crates/maild-launcher/Cargo.toml
git -C "$fixture_repo" commit -qm 'drift launcher version'
git -C "$fixture_repo" tag -f v0.4.0 >/dev/null
if "$fixture_repo/packaging/macos/release-bundle.sh" \
    --app "$formal_bundle" --version 0.4.0 --preflight-only \
    >/dev/null 2>"$work/version-drift.stderr"; then
    fail 'release preflight accepted package version drift'
fi
grep -F 'package version does not match v0.4.0' "$work/version-drift.stderr" >/dev/null ||
    fail 'package version drift failed at the wrong gate'

printf '[package]\nname = "maild-launcher"\nversion = "0.4.0"\nedition = "2021"\n' \
    >"$fixture_repo/crates/maild-launcher/Cargo.toml"
git -C "$fixture_repo" add crates/maild-launcher/Cargo.toml
git -C "$fixture_repo" commit -qm 'restore launcher version'
git -C "$fixture_repo" tag -f v0.4.0 >/dev/null

credentials="$work/credentials"
mkdir -m 0700 -- "$credentials"
printf 'fixture\n' >"$credentials/signing.keychain-db"
printf 'fixture\n' >"$credentials/AuthKey_FIXTURE.p8"
chmod 0644 "$credentials/signing.keychain-db"
chmod 0600 "$credentials/AuthKey_FIXTURE.p8"
mkdir -m 0700 -- "$work/release-output"
if "$fixture_repo/packaging/macos/release-bundle.sh" \
    --app "$formal_bundle" --version 0.4.0 \
    --identity fixture \
    --keychain "$credentials/signing.keychain-db" \
    --notary-key "$credentials/AuthKey_FIXTURE.p8" \
    --notary-key-id ABCDE12345 \
    --notary-issuer 00000000-0000-0000-0000-000000000000 \
    --output-dir "$work/release-output" \
    >/dev/null 2>"$work/keychain-mode.stderr"; then
    fail 'release accepted a group-readable signing keychain'
fi
grep -F 'signing keychain permissions must not allow group/other access' \
    "$work/keychain-mode.stderr" >/dev/null ||
    fail 'insecure signing keychain failed at the wrong gate'

chmod 0600 "$credentials/signing.keychain-db"
ln -s -- "$credentials/AuthKey_FIXTURE.p8" "$credentials/notary-link.p8"
if "$fixture_repo/packaging/macos/release-bundle.sh" \
    --app "$formal_bundle" --version 0.4.0 \
    --identity fixture \
    --keychain "$credentials/signing.keychain-db" \
    --notary-key "$credentials/notary-link.p8" \
    --notary-key-id ABCDE12345 \
    --notary-issuer 00000000-0000-0000-0000-000000000000 \
    --output-dir "$work/release-output" \
    >/dev/null 2>"$work/notary-symlink.stderr"; then
    fail 'release accepted a symlinked notary API key'
fi
grep -F 'notary API key must not be a symbolic link' \
    "$work/notary-symlink.stderr" >/dev/null ||
    fail 'symlinked notary API key failed at the wrong gate'

mkdir -m 0700 -- "$work/release-real" "$work/release-real/output"
ln -s -- "$work/release-real" "$work/release-link"
if "$fixture_repo/packaging/macos/release-bundle.sh" \
    --app "$formal_bundle" --version 0.4.0 \
    --identity fixture \
    --keychain "$credentials/signing.keychain-db" \
    --notary-key "$credentials/AuthKey_FIXTURE.p8" \
    --notary-key-id ABCDE12345 \
    --notary-issuer 00000000-0000-0000-0000-000000000000 \
    --output-dir "$work/release-link/output" \
    >/dev/null 2>"$work/output-symlink.stderr"; then
    fail 'release accepted a symlinked output ancestor'
fi
grep -F 'output path ancestor must not be a symbolic link' \
    "$work/output-symlink.stderr" >/dev/null ||
    fail 'symlinked output ancestor failed at the wrong gate'

# Preview DMG signing options, empty/invalid rejection, hostile PATH resistance, and
# inside-out pass-through across all 4 codesign invocations + recovery reseal + mode hygiene.
preview_sign_env="${BRAND_ENV_PREFIX}_PREVIEW_SIGN_IDENTITY"
"$packaging_dir/build-preview-dmg.sh" --help | grep -F -- '--sign' >/dev/null ||
    fail 'build-preview-dmg.sh --help does not document --sign'
"$packaging_dir/build-preview-dmg.sh" --help | grep -F "$preview_sign_env" >/dev/null ||
    fail "build-preview-dmg.sh --help does not document $preview_sign_env"

if env -u "$preview_sign_env" "$packaging_dir/build-preview-dmg.sh" \
    --app "$bundle" --sign '' --output "$work/output/empty-cli-sign.dmg" \
    >/dev/null 2>"$work/empty-cli-sign.stderr"; then
    fail 'build-preview-dmg.sh accepted empty --sign ""'
fi
grep -F -- '--sign must not be empty' "$work/empty-cli-sign.stderr" >/dev/null ||
    fail 'empty --sign failed at the wrong gate'
[ ! -e "$work/output/empty-cli-sign.dmg" ] || fail 'empty --sign left a DMG artifact'

if env -u "$preview_sign_env" "$packaging_dir/build-preview-dmg.sh" \
    --app "$bundle" --sign '   ' --output "$work/output/ws-cli-sign.dmg" \
    >/dev/null 2>"$work/ws-cli-sign.stderr"; then
    fail 'build-preview-dmg.sh accepted whitespace-only --sign'
fi
grep -F -- '--sign must not be empty' "$work/ws-cli-sign.stderr" >/dev/null ||
    fail 'whitespace-only --sign failed at the wrong gate'
[ ! -e "$work/output/ws-cli-sign.dmg" ] || fail 'whitespace-only --sign left a DMG artifact'

if env -u "$preview_sign_env" "$packaging_dir/build-preview-dmg.sh" \
    --app "$bundle" --output "$work/output/missing-cli-sign.dmg" --sign \
    >/dev/null 2>"$work/missing-cli-sign.stderr"; then
    fail 'build-preview-dmg.sh accepted missing --sign value'
fi
grep -F -- '--sign requires an identity' "$work/missing-cli-sign.stderr" >/dev/null ||
    fail 'missing --sign value failed at the wrong gate'

if env "$preview_sign_env=" "$packaging_dir/build-preview-dmg.sh" \
    --app "$bundle" --output "$work/output/empty-env-sign.dmg" \
    >/dev/null 2>"$work/empty-env-sign.stderr"; then
    fail "build-preview-dmg.sh accepted empty $preview_sign_env"
fi
grep -F "$preview_sign_env must not be empty" "$work/empty-env-sign.stderr" >/dev/null ||
    fail "empty $preview_sign_env failed at the wrong gate"
[ ! -e "$work/output/empty-env-sign.dmg" ] || fail "empty $preview_sign_env left a DMG artifact"

if env -u "$preview_sign_env" "$packaging_dir/build-preview-dmg.sh" \
    --app "$bundle" --sign 'Nonexistent Preview Signing Identity 000000' \
    --no-timestamp --output "$work/output/nonexistent-sign.dmg" \
    >/dev/null 2>&1; then
    fail 'build-preview-dmg.sh silently downgraded an unresolved signing identity'
fi
[ ! -e "$work/output/nonexistent-sign.dmg" ] ||
    fail 'unresolved signing identity left a DMG artifact'

(
    umask 077
    PATH="$hostile_bin:$PATH" env -u "$preview_sign_env" \
        "$packaging_dir/build-preview-dmg.sh" \
            --app "$bundle" --output "$work/output/preview-hostile-path.dmg" >/dev/null
)
[ ! -e "$hostile_marker" ] || fail 'build-preview-dmg.sh trusted an injected Apple tool path'

# Hermetic codesign harness: redirect only /usr/bin/codesign in a temporary copy of
# build-preview-dmg.sh so we record exact argv, inside-out order, recovery reseal timing,
# outer staging dir mode (0700), and DMG root mode (0755) while still delegating real
# ad-hoc signing and verification to /usr/bin/codesign.
preview_harness="$work/preview-harness/packaging/macos"
mkdir -p -- "$(dirname -- "$preview_harness")"
cp -R -- "$packaging_dir" "$preview_harness"
rm -rf -- "$preview_harness/tests"
mock_codesign="$work/mock-codesign"
cat >"$mock_codesign" <<'EOF'
#!/bin/bash
set -euo pipefail
is_sign=false
for arg in "$@"; do
    if [ "$arg" = --force ]; then
        is_sign=true
        break
    fi
done
if [ "$is_sign" = false ]; then
    exec /usr/bin/codesign "$@"
fi

# Capture target (last arg) and derive preview staging dirs when signing inside root/.
target=
for arg in "$@"; do
    target=$arg
done
app_root=${target%%/${MOCK_APP_BUNDLE}*}
root_mode=missing
work_mode=missing
resealed=unknown
recorded_sha=missing
if [ "$app_root" != "$target" ]; then
    root_mode=$(/usr/bin/stat -f '%Mp%Lp' "$app_root")
    work_mode=$(/usr/bin/stat -f '%Mp%Lp' "$(dirname -- "$app_root")")
    preview_app="$app_root/$MOCK_APP_BUNDLE"
    ui_bin="$preview_app/$MOCK_UI_REL/Contents/MacOS/$MOCK_UI_BIN"
    checksum_file="$preview_app/Contents/Resources/frontends/$MOCK_UI_ID/recovery.sha256"
    if [ -f "$ui_bin" ] && [ -f "$checksum_file" ]; then
        actual_sha=$(/usr/bin/shasum -a 256 "$ui_bin" | awk '{print $1}')
        recorded_sha=$(cat -- "$checksum_file")
        if [ "$actual_sha" = "$recorded_sha" ]; then
            resealed=yes
        else
            resealed=no
        fi
    fi
fi

{
    printf 'SIGN'
    for arg in "$@"; do
        printf '|%s' "$arg"
    done
    printf '|WORK=%s|ROOT=%s|RESEALED=%s|SHA=%s\n' "$work_mode" "$root_mode" "$resealed" "$recorded_sha"
} >>"$MOCK_CODESIGN_LOG"

rewritten=()
skip_next=false
for arg in "$@"; do
    if [ "$skip_next" = true ]; then
        rewritten+=('-')
        skip_next=false
        continue
    fi
    case "$arg" in
        --sign)
            rewritten+=('--sign')
            skip_next=true
            ;;
        --timestamp|--timestamp=*)
            rewritten+=('--timestamp=none')
            ;;
        *)
            rewritten+=("$arg")
            ;;
    esac
done
exec /usr/bin/codesign "${rewritten[@]}"
EOF
chmod 0755 "$mock_codesign"
MOCK_BIN=$mock_codesign perl -pi -e 's|/usr/bin/codesign|$ENV{MOCK_BIN}|g' \
    "$preview_harness/build-preview-dmg.sh"
chmod 0755 "$preview_harness/build-preview-dmg.sh"
! cmp -s "$packaging_dir/build-preview-dmg.sh" "$preview_harness/build-preview-dmg.sh" ||
    fail 'preview harness failed to patch /usr/bin/codesign'

assert_preview_sign_log() {
    local log=$1
    local expected_identity=$2
    local expected_ts=$3
    local count
    count=$(wc -l <"$log" | tr -d ' ')
    [ "$count" -eq 4 ] || fail "expected 4 codesign invocations in $log, saw $count"

    local line1 line2 line3 line4 sha1 sha2 sha3 sha4
    line1=$(sed -n '1p' "$log")
    line2=$(sed -n '2p' "$log")
    line3=$(sed -n '3p' "$log")
    line4=$(sed -n '4p' "$log")

    case "$line1" in
        "SIGN|--force|--sign|${expected_identity}|--options|runtime|${expected_ts}|"*"/$ui_rel|WORK=0700|ROOT=0755|RESEALED=yes|SHA="*) ;;
        *) fail "codesign call 1 mismatch: $line1" ;;
    esac
    case "$line2" in
        "SIGN|--force|--sign|${expected_identity}|--options|runtime|${expected_ts}|"*"/$agent_rel|WORK=0700|ROOT=0755|RESEALED=yes|SHA="*) ;;
        *) fail "codesign call 2 mismatch (must run after resealing UI): $line2" ;;
    esac
    case "$line3" in
        "SIGN|--force|--sign|${expected_identity}|--identifier|${ui_id}|--options|runtime|${expected_ts}|"*"/$host_ui_rel|WORK=0700|ROOT=0755|RESEALED=yes|SHA="*) ;;
        *) fail "codesign call 3 mismatch: $line3" ;;
    esac
    case "$line4" in
        "SIGN|--force|--sign|${expected_identity}|--options|runtime|${expected_ts}|"*"/$app_bundle|WORK=0700|ROOT=0755|RESEALED=yes|SHA="*) ;;
        *) fail "codesign call 4 mismatch: $line4" ;;
    esac
    sha1=${line1##*|SHA=}
    sha2=${line2##*|SHA=}
    sha3=${line3##*|SHA=}
    sha4=${line4##*|SHA=}
    [ "$sha1" != "$sha2" ] ||
        fail 'recovery.sha256 did not update between UI signing (call 1) and Agent signing (call 2)'
    [ "$sha2" = "$sha3" ] && [ "$sha2" = "$sha4" ] ||
        fail 'recovery.sha256 unexpectedly changed after Agent signing'
}

run_preview_harness() {
    local name=$1
    local env_mode=$2
    local env_value=$3
    shift 3
    local log="$work/harness-$name.log"
    local dmg="$work/output/harness-$name.dmg"
    : >"$log"
    (
        umask 077
        export MOCK_CODESIGN_LOG=$log
        export MOCK_APP_BUNDLE=$app_bundle
        export MOCK_UI_REL=$ui_rel
        export MOCK_UI_BIN=$ui_name
        export MOCK_UI_ID=$ui_id
        if [ "$env_mode" = set ]; then
            export "$preview_sign_env=$env_value"
        else
            unset "$preview_sign_env" || true
        fi
        "$preview_harness/build-preview-dmg.sh" --app "$bundle" --output "$dmg" "$@" >/dev/null
    )
}

# 1. Default ad-hoc (env unset, no --sign) -> "-" + --timestamp=none across all 4 calls.
run_preview_harness default-adhoc unset ''
assert_preview_sign_log "$work/harness-default-adhoc.log" '-' '--timestamp=none'

# 2. Branded env var -> identity + --timestamp across all 4 calls.
env_identity='Apple Development: Env Preview (ABCDE12345)'
run_preview_harness env-cert set "$env_identity"
assert_preview_sign_log "$work/harness-env-cert.log" "$env_identity" '--timestamp'

# 3. CLI --sign overrides env var -> CLI identity + --timestamp across all 4 calls.
cli_identity='Apple Development: CLI Preview (ZZZZZ99999)'
run_preview_harness cli-override set "$env_identity" --sign "$cli_identity"
assert_preview_sign_log "$work/harness-cli-override.log" "$cli_identity" '--timestamp'

# 4. CLI --sign + --no-timestamp -> CLI identity + --timestamp=none across all 4 calls.
run_preview_harness cli-no-ts set "$env_identity" --sign "$cli_identity" --no-timestamp
assert_preview_sign_log "$work/harness-cli-no-ts.log" "$cli_identity" '--timestamp=none'

# 5. CLI --sign - overrides non-empty env var -> "-" + --timestamp=none across all 4 calls.
run_preview_harness cli-adhoc-override set "$env_identity" --sign -
assert_preview_sign_log "$work/harness-cli-adhoc-override.log" '-' '--timestamp=none'

# 6. CLI --sign overrides even an empty env var without failing.
run_preview_harness cli-over-empty-env set '' --sign "$cli_identity"
assert_preview_sign_log "$work/harness-cli-over-empty-env.log" "$cli_identity" '--timestamp'

# Mount a DMG built under caller umask 077 and verify published permissions inside the image.
mkdir -m 0755 -- "$preview_mount"
/usr/bin/hdiutil attach -nobrowse -readonly -noverify -mountpoint "$preview_mount" \
    "$work/output/preview-hostile-path.dmg" >/dev/null 2>&1
[ "$(/usr/bin/stat -f '%Mp%Lp' "$preview_mount")" = 0755 ] ||
    fail "mounted preview DMG root is not 0755: $(/usr/bin/stat -f '%Mp%Lp' "$preview_mount")"
mounted_release_preview="$preview_mount/$app_bundle"
for sig_dir in \
    "$mounted_release_preview/Contents/_CodeSignature" \
    "$mounted_release_preview/$agent_rel/Contents/_CodeSignature" \
    "$mounted_release_preview/$ui_rel/Contents/_CodeSignature"; do
    [ "$(/usr/bin/stat -f '%Mp%Lp' "$sig_dir")" = 0755 ] ||
        fail "mounted preview _CodeSignature is not 0755: $sig_dir"
    [ "$(/usr/bin/stat -f '%Mp%Lp' "$sig_dir/CodeResources")" = 0644 ] ||
        fail "mounted preview CodeResources is not 0644: $sig_dir/CodeResources"
done
env "${versions[@]}" "$packaging_dir/verify-bundle.sh" "$mounted_release_preview" >/dev/null
/usr/bin/hdiutil detach "$preview_mount" >/dev/null 2>&1

"$packaging_dir/build-universal.sh" --help >/dev/null
"$packaging_dir/verify-release.sh" --help >/dev/null
"$packaging_dir/release-bundle.sh" --help >/dev/null
"$packaging_dir/build-preview-dmg.sh" --help >/dev/null
printf 'test_release: PASS\n'
