#!/bin/bash
set -euo pipefail

if [ "$(uname -s)" != Darwin ]; then
    printf 'test_bundle: SKIP (macOS required)\n'
    exit 0
fi
command -v cc >/dev/null 2>&1 || {
    printf 'test_bundle: C compiler is required for the fixture\n' >&2
    exit 1
}

test_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
packaging_dir=$(CDPATH= cd -- "$test_dir/.." && pwd -P)
repo_root=$(CDPATH= cd -- "$packaging_dir/../.." && pwd -P)
# shellcheck source=../brand.env
. "$packaging_dir/brand.env"
# shellcheck source=../default-version.sh
. "$packaging_dir/default-version.sh"
work=$(mktemp -d "${TMPDIR:-/tmp}/$BRAND_SLUG-bundle-test.XXXXXX")
cleanup() {
    rm -rf -- "$work"
}
trap cleanup EXIT HUP INT TERM

fail() {
    printf 'test_bundle: %s\n' "$*" >&2
    exit 1
}

# C fixture carrying one compiled identity contract (maild-brand *_contract! markers).
# Usage: fixture OUTPUT MARKER [cc options...]; an empty MARKER builds an unmarked binary.
fixture() {
    local output=$1
    local marker=$2
    shift 2
    if [ -n "$marker" ]; then
        printf '%s\n' \
            "__attribute__((used)) static const char identity[] = \"$marker\";" \
            'int main(void) { return identity[0] == 0; }'
    else
        printf '%s\n' 'int main(void) { return 0; }'
    fi | cc "$@" -x c - -o "$output"
    chmod 0755 "$output"
}

mkdir -p -- "$work/bin" "$work/home" "$work/output"
agent_bundle_id=$BRAND_AGENT_BUNDLE_ID
menu_bundle_id=$BRAND_MENU_BUNDLE_ID
agent_marker="maild-agent-bundle-id:$agent_bundle_id"
menu_marker="maild-menu-bundle-id:$menu_bundle_id"
ui_marker="maild-ui-embedded:$BRAND_UI_BUNDLE_ID"
launcher_name=$BRAND_LAUNCHER_BIN
agent_name=$BRAND_AGENT_BIN
menu_name=$BRAND_MENU_BIN
ui_name=$BRAND_UI_BIN
agent_rel="Contents/Library/LoginItems/$BRAND_AGENT_BUNDLE"
menu_rel="Contents/Library/Helpers/$BRAND_MENU_BUNDLE"
payload_rel="Contents/Resources/frontends/$BRAND_UI_BUNDLE_ID"
fixture "$work/bin/$launcher_name" "$agent_marker"
fixture "$work/bin/$agent_name" "$agent_marker"
fixture "$work/bin/$menu_name" "$menu_marker"
fixture "$work/bin/$ui_name" "$ui_marker"
fixture "$work/bin/$ui_name-dev-form" ''
xattr -w com.example.fixture launcher "$work/bin/$launcher_name"

export HOME="$work/home"
short_version_env="${BRAND_ENV_PREFIX}_BUNDLE_SHORT_VERSION"
build_version_env="${BRAND_ENV_PREFIX}_BUNDLE_BUILD_VERSION"
unset_versions=(env -u "$short_version_env" -u "$build_version_env"
    -u MAILD_BUNDLE_SHORT_VERSION -u MAILD_BUNDLE_BUILD_VERSION
    -u "${BRAND_ENV_PREFIX}_APP_BUNDLE_ID" -u "${BRAND_ENV_PREFIX}_AGENT_BUNDLE_ID"
    -u MAILD_APP_BUNDLE_ID -u MAILD_AGENT_BUNDLE_ID)
default_bundle="$work/output/default/$BRAND_APP_BUNDLE"
"${unset_versions[@]}" \
    "$packaging_dir/build-bundle.sh" \
        --launcher-bin "$work/bin/$launcher_name" \
        --agent-bin "$work/bin/$agent_name" \
        --output "$default_bundle" >/dev/null
"${unset_versions[@]}" \
    "$packaging_dir/verify-bundle.sh" "$default_bundle" >/dev/null
for pair in "app-bundle-id.txt:Contents/Info.plist:$BRAND_APP_BUNDLE_ID" \
    "agent-bundle-id.txt:$agent_rel/Contents/Info.plist:$BRAND_AGENT_BUNDLE_ID" \
    "menu-bundle-id.txt:$menu_rel/Contents/Info.plist:$BRAND_MENU_BUNDLE_ID"; do
    manifest=${pair%%:*}
    rest=${pair#*:}
    expected=${rest#*:}
    [ "$(cat -- "$packaging_dir/$manifest")" = "$expected" ] ||
        fail "$manifest drifted from brand.env"
    [ "$(plutil -extract CFBundleIdentifier raw "$default_bundle/${rest%%:*}")" = "$expected" ] ||
        fail "default bundle identifier drifted: ${rest%%:*}"
done
[ "$(plutil -extract CFBundleIdentifier raw \
    "$default_bundle/$payload_rel/$BRAND_UI_BUNDLE/Contents/Info.plist")" = "$BRAND_UI_BUNDLE_ID" ] ||
    fail 'default UI bundle identifier drifted'
expected_default_short_version=$(default_short_version "$repo_root")
actual_default_short_version=$(plutil -extract CFBundleShortVersionString raw "$default_bundle/Contents/Info.plist")
[ "$actual_default_short_version" = "$expected_default_short_version" ] ||
    fail "default short version is '$actual_default_short_version', expected '$expected_default_short_version'"
# Default version in this repo must never silently fall behind the repo's v0.6.0* tags.
if /usr/bin/git -C "$repo_root" tag --list 'v0.6.0*' 2>/dev/null | grep -q .; then
    printf '%s\n' "$actual_default_short_version" | /usr/bin/awk '
        {
            n = split($0, p, ".")
            maj = (n >= 1) ? (p[1] + 0) : 0
            min = (n >= 2) ? (p[2] + 0) : 0
            exit (maj > 0 || (maj == 0 && min >= 6)) ? 0 : 1
        }
    ' || fail "default short version '$actual_default_short_version' fell behind v0.6.0* tag"
fi

# Legacy MAILD_BUNDLE_* is still honoured as a fallback; the branded name wins when both are set.
legacy_bundle="$work/output/legacy/$BRAND_APP_BUNDLE"
"${unset_versions[@]}" MAILD_BUNDLE_SHORT_VERSION=3.4.5 MAILD_BUNDLE_BUILD_VERSION=7 \
    "$packaging_dir/build-bundle.sh" \
        --launcher-bin "$work/bin/$launcher_name" \
        --agent-bin "$work/bin/$agent_name" \
        --output "$legacy_bundle" >/dev/null
[ "$(plutil -extract CFBundleShortVersionString raw "$legacy_bundle/Contents/Info.plist")" = 3.4.5 ] ||
    fail 'legacy MAILD_BUNDLE_SHORT_VERSION fallback was ignored'
"${unset_versions[@]}" "$short_version_env=3.4.5" "$build_version_env=7" \
    MAILD_BUNDLE_SHORT_VERSION=9.9.9 MAILD_BUNDLE_BUILD_VERSION=99 \
    "$packaging_dir/verify-bundle.sh" "$legacy_bundle" >/dev/null ||
    fail 'branded version variables did not take precedence over legacy ones'

export "$short_version_env=2.3.4"
export "$build_version_env=42"
build_version_value=42

bundle="$work/output/$BRAND_APP_BUNDLE"
"$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name" \
    --agent-bin "$work/bin/$agent_name" \
    --output "$bundle" >/dev/null
"$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null

cmp -s "$work/bin/$launcher_name" "$bundle/Contents/MacOS/$launcher_name" ||
    fail 'launcher executable was not copied byte-for-byte'
cmp -s "$work/bin/$agent_name" "$bundle/$agent_rel/Contents/MacOS/$agent_name" ||
    fail 'agent executable was not copied byte-for-byte'
cmp -s "$work/bin/$menu_name" "$bundle/$menu_rel/Contents/MacOS/$menu_name" ||
    fail 'menu executable was not copied byte-for-byte'
if xattr -p com.example.fixture "$bundle/Contents/MacOS/$launcher_name" >/dev/null 2>&1; then
    fail 'builder copied an input extended attribute into the bundle'
fi
payload="$bundle/$payload_rel"
ui_executable="$payload/$BRAND_UI_BUNDLE/Contents/MacOS/$ui_name"
cmp -s "$work/bin/$ui_name" "$ui_executable" ||
    fail 'UI executable was not copied byte-for-byte'
[ "$(cat -- "$payload/recovery.sha256")" = "$(shasum -a 256 "$work/bin/$ui_name" | awk '{print $1}')" ] ||
    fail 'recovery checksum does not describe the bundled UI executable'
[ "$(wc -c <"$payload/recovery.sha256" | tr -d ' ')" = 65 ] || fail 'recovery checksum is not 65 bytes'
grep -Fqx 'version = "2.3.4"' "$payload/frontend.toml" || fail 'bundled manifest version drifted'
grep -Fqx 'lifecycle = "on_demand"' "$payload/frontend.toml" || fail 'bundled manifest is not on_demand'
grep -Fqx "id = \"$BRAND_UI_BUNDLE_ID\"" "$payload/frontend.toml" || fail 'bundled manifest id drifted'
grep -Fqx "name = \"$BRAND_PRODUCT_NAME\"" "$payload/frontend.toml" || fail 'bundled manifest name drifted'
grep -Fqx "path = \"$BRAND_UI_BUNDLE\"" "$payload/frontend.toml" || fail 'bundled manifest launch path drifted'
! grep -Fq '__' "$payload/frontend.toml" || fail 'bundled manifest kept a template placeholder'
[ "$(plutil -extract CFBundleShortVersionString raw "$payload/$BRAND_UI_BUNDLE/Contents/Info.plist")" = 2.3.4 ] ||
    fail 'bundled UI plist version drifted'
[ "$(plutil -extract CFBundleExecutable raw "$bundle/Contents/Info.plist")" = "$launcher_name" ] ||
    fail 'top-level executable is not the native launcher'
[ "$(plutil -extract CFBundleDisplayName raw "$bundle/Contents/Info.plist")" = "$BRAND_PRODUCT_NAME" ] ||
    fail 'top-level display name is not the brand product name'
host_ui="$bundle/Contents/MacOS/$ui_name"
app_icon="$bundle/Contents/Resources/$BRAND_ICON_NAME.icns"
agent_plist="$bundle/$agent_rel/Contents/Info.plist"
agent_icon="$bundle/$agent_rel/Contents/Resources/$BRAND_ICON_NAME.icns"
menu_plist="$bundle/$menu_rel/Contents/Info.plist"
menu_icon="$bundle/$menu_rel/Contents/Resources/$BRAND_ICON_NAME.icns"
ui_plist="$payload/$BRAND_UI_BUNDLE/Contents/Info.plist"
ui_icon="$payload/$BRAND_UI_BUNDLE/Contents/Resources/$BRAND_ICON_NAME.icns"
for versioned_plist in "$bundle/Contents/Info.plist" "$agent_plist" "$menu_plist" "$ui_plist"; do
    [ "$(plutil -extract CFBundleShortVersionString raw "$versioned_plist")" = 2.3.4 ] ||
        fail "non-default CFBundleShortVersionString did not propagate: $versioned_plist"
    [ "$(plutil -extract CFBundleVersion raw "$versioned_plist")" = "$build_version_value" ] ||
        fail "non-default CFBundleVersion did not propagate: $versioned_plist"
    [ "$(plutil -extract NSHighResolutionCapable raw -expect bool "$versioned_plist")" = true ] ||
        fail "NSHighResolutionCapable is not true: $versioned_plist"
done
cmp -s "$work/bin/$ui_name" "$host_ui" ||
    fail 'single-host UI executable was not copied byte-for-byte'
[ "$(stat -f '%Lp' "$host_ui")" = 755 ] || fail 'single-host UI executable is not 0755'
cmp -s "$packaging_dir/assets/AppIcon.icns" "$app_icon" ||
    fail 'application icon was not copied byte-for-byte'
[ "$(stat -f '%Lp' "$app_icon")" = 644 ] || fail 'application icon is not 0644'
[ "$(plutil -extract CFBundleIconFile raw "$bundle/Contents/Info.plist")" = "$BRAND_ICON_NAME" ] ||
    fail "top-level CFBundleIconFile is not $BRAND_ICON_NAME"
cmp -s "$app_icon" "$agent_icon" || fail 'Agent icon differs from the application icon'
[ "$(stat -f '%Lp' "$agent_icon")" = 644 ] || fail 'Agent icon is not 0644'
[ "$(plutil -extract CFBundleIconFile raw "$agent_plist")" = "$BRAND_ICON_NAME" ] ||
    fail "Agent CFBundleIconFile is not $BRAND_ICON_NAME"
cmp -s "$app_icon" "$menu_icon" || fail 'Menu icon differs from the application icon'
[ "$(stat -f '%Lp' "$menu_icon")" = 644 ] || fail 'Menu icon is not 0644'
[ "$(plutil -extract CFBundleIconFile raw "$menu_plist")" = "$BRAND_ICON_NAME" ] ||
    fail "Menu CFBundleIconFile is not $BRAND_ICON_NAME"
cmp -s "$app_icon" "$ui_icon" || fail 'UI icon differs from the application icon'
[ "$(stat -f '%Lp' "$ui_icon")" = 644 ] || fail 'UI icon is not 0644'
[ "$(plutil -extract CFBundleIconFile raw "$ui_plist")" = "$BRAND_ICON_NAME" ] ||
    fail "UI CFBundleIconFile is not $BRAND_ICON_NAME"
[ "$(plutil -extract CFBundleDisplayName raw "$ui_plist")" = "${BRAND_UI_BUNDLE%.app}" ] ||
    fail "UI CFBundleDisplayName is not ${BRAND_UI_BUNDLE%.app}"

[ -z "$(find "$work/home" -mindepth 1 -print -quit)" ] ||
    fail 'bundle scripts wrote under HOME'

printf 'keep-me\n' >"$bundle/sentinel"
sentinel_before=$(shasum -a 256 "$bundle/sentinel")
if "$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name" \
    --agent-bin "$work/bin/$agent_name" \
    --output "$bundle" >/dev/null 2>&1; then
    fail 'builder overwrote an existing destination'
fi
sentinel_after=$(shasum -a 256 "$bundle/sentinel")
[ "$sentinel_before" = "$sentinel_after" ] || fail 'existing destination bytes changed'
rm -- "$bundle/sentinel"

for override in "${BRAND_ENV_PREFIX}_AGENT_BUNDLE_ID" MAILD_AGENT_BUNDLE_ID "${BRAND_ENV_PREFIX}_UI_BUNDLE_ID"; do
    if env "$override=com.example.override" \
        "$packaging_dir/build-bundle.sh" \
            --launcher-bin "$work/bin/$launcher_name" \
            --agent-bin "$work/bin/$agent_name" \
            --output "$work/output/invalid/$BRAND_APP_BUNDLE" >/dev/null 2>&1; then
        fail "builder accepted an unverifiable $override override"
    fi
    [ ! -e "$work/output/invalid/$BRAND_APP_BUNDLE" ] || fail 'invalid build left an artifact'
done

cp -X -- /usr/bin/true "$work/bin/$launcher_name-without-identity"
chmod 0755 "$work/bin/$launcher_name-without-identity"
if "$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name-without-identity" \
    --agent-bin "$work/bin/$agent_name" \
    --output "$work/output/stale-identity/$BRAND_APP_BUNDLE" >/dev/null 2>&1; then
    fail 'builder accepted a launcher without the compiled Agent identity contract'
fi
[ ! -e "$work/output/stale-identity/$BRAND_APP_BUNDLE" ] || fail 'identity mismatch left an artifact'

if "$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name" \
    --agent-bin "$work/bin/$agent_name" \
    --ui-bin "$work/bin/$ui_name-dev-form" \
    --output "$work/output/dev-form-ui/$BRAND_APP_BUNDLE" >/dev/null 2>&1; then
    fail 'builder accepted a UI without the embedded-assets contract'
fi
[ ! -e "$work/output/dev-form-ui/$BRAND_APP_BUNDLE" ] || fail 'dev-form UI left an artifact'

cp -X -- /usr/bin/true "$work/bin/$agent_name-without-identity"
chmod 0755 "$work/bin/$agent_name-without-identity"
if "$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name" \
    --agent-bin "$work/bin/$agent_name-without-identity" \
    --output "$work/output/stale-agent-identity/$BRAND_APP_BUNDLE" >/dev/null 2>&1; then
    fail 'builder accepted an Agent without its compiled identity contract'
fi
[ ! -e "$work/output/stale-agent-identity/$BRAND_APP_BUNDLE" ] ||
    fail 'missing Agent identity left an artifact'

cp -X -- /usr/bin/true "$work/bin/$menu_name-without-identity"
chmod 0755 "$work/bin/$menu_name-without-identity"
if "$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name" \
    --agent-bin "$work/bin/$agent_name" \
    --menu-bin "$work/bin/$menu_name-without-identity" \
    --output "$work/output/stale-menu-identity/$BRAND_APP_BUNDLE" >/dev/null 2>&1; then
    fail 'builder accepted a Menu companion without its compiled identity contract'
fi
[ ! -e "$work/output/stale-menu-identity/$BRAND_APP_BUNDLE" ] ||
    fail 'missing Menu identity left an artifact'

for arch in arm64 x86_64; do
    fixture "$work/bin/$launcher_name-$arch" "$agent_marker" -arch "$arch"
    fixture "$work/bin/$agent_name-$arch" "$agent_marker" -arch "$arch"
    fixture "$work/bin/$menu_name-$arch" "$menu_marker" -arch "$arch"
    fixture "$work/bin/$ui_name-$arch" "$ui_marker" -arch "$arch"
done
lipo -create "$work/bin/$launcher_name-arm64" "$work/bin/$launcher_name-x86_64" \
    -output "$work/bin/$launcher_name-universal"
lipo -create "$work/bin/$agent_name-arm64" "$work/bin/$agent_name-x86_64" \
    -output "$work/bin/$agent_name-universal"
lipo -create "$work/bin/$menu_name-arm64" "$work/bin/$menu_name-x86_64" \
    -output "$work/bin/$menu_name-universal"
lipo -create "$work/bin/$ui_name-arm64" "$work/bin/$ui_name-x86_64" \
    -output "$work/bin/$ui_name-universal"
chmod 0755 "$work/bin/$launcher_name-universal" "$work/bin/$agent_name-universal" \
    "$work/bin/$menu_name-universal" "$work/bin/$ui_name-universal"
universal_bundle="$work/output/universal/$BRAND_APP_BUNDLE"
"$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name-universal" \
    --agent-bin "$work/bin/$agent_name-universal" \
    --menu-bin "$work/bin/$menu_name-universal" \
    --ui-bin "$work/bin/$ui_name-universal" \
    --output "$universal_bundle" >/dev/null
"$packaging_dir/verify-bundle.sh" "$universal_bundle" >/dev/null
if "$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name-universal" \
    --agent-bin "$work/bin/$agent_name-universal" \
    --menu-bin "$work/bin/$menu_name-universal" \
    --ui-bin "$work/bin/$ui_name-arm64" \
    --output "$work/output/ui-mismatch/$BRAND_APP_BUNDLE" >/dev/null 2>&1; then
    fail 'builder accepted a UI executable with different architectures'
fi
[ ! -e "$work/output/ui-mismatch/$BRAND_APP_BUNDLE" ] || fail 'UI architecture mismatch left an artifact'

fixture "$work/bin/$launcher_name-stale-x86_64" "maild-agent-bundle-id:dev.$BRAND_SLUG.stale" -arch x86_64
lipo -create "$work/bin/$launcher_name-arm64" "$work/bin/$launcher_name-stale-x86_64" \
    -output "$work/bin/$launcher_name-mixed-identity"
chmod 0755 "$work/bin/$launcher_name-mixed-identity"
if "$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name-mixed-identity" \
    --agent-bin "$work/bin/$agent_name-universal" \
    --menu-bin "$work/bin/$menu_name-universal" \
    --ui-bin "$work/bin/$ui_name-universal" \
    --output "$work/output/mixed-identity/$BRAND_APP_BUNDLE" >/dev/null 2>&1; then
    fail 'builder accepted a universal launcher with mixed compiled Agent identities'
fi
[ ! -e "$work/output/mixed-identity/$BRAND_APP_BUNDLE" ] ||
    fail 'mixed universal identity left an artifact'

fixture "$work/bin/$agent_name-unmarked-x86_64" '' -arch x86_64
lipo -create "$work/bin/$agent_name-arm64" "$work/bin/$agent_name-unmarked-x86_64" \
    -output "$work/bin/$agent_name-missing-slice-identity"
chmod 0755 "$work/bin/$agent_name-missing-slice-identity"
if "$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name-universal" \
    --agent-bin "$work/bin/$agent_name-missing-slice-identity" \
    --menu-bin "$work/bin/$menu_name-universal" \
    --ui-bin "$work/bin/$ui_name-universal" \
    --output "$work/output/missing-slice-identity/$BRAND_APP_BUNDLE" >/dev/null 2>&1; then
    fail 'builder accepted a universal Agent with an unmarked slice'
fi
[ ! -e "$work/output/missing-slice-identity/$BRAND_APP_BUNDLE" ] ||
    fail 'missing slice identity left an artifact'

universal_host_ui="$universal_bundle/Contents/MacOS/$ui_name"
cp -X -- "$universal_host_ui" "$work/bin/$ui_name-universal-host-copy"
cp -X -- "$work/bin/$ui_name-arm64" "$universal_host_ui"
chmod 0755 "$universal_host_ui"
if "$packaging_dir/verify-bundle.sh" "$universal_bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a single-host UI with different architectures'
fi
cp -X -- "$work/bin/$ui_name-universal-host-copy" "$universal_host_ui"
chmod 0755 "$universal_host_ui"
"$packaging_dir/verify-bundle.sh" "$universal_bundle" >/dev/null

embedded_universal_agent="$universal_bundle/$agent_rel/Contents/MacOS/$agent_name"
cp -X -- "$embedded_universal_agent" "$work/bin/$agent_name-universal-valid-copy"
cp -X -- "$work/bin/$agent_name-missing-slice-identity" "$embedded_universal_agent"
chmod 0755 "$embedded_universal_agent"
if "$packaging_dir/verify-bundle.sh" "$universal_bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a universal Agent with an unmarked slice'
fi
cp -X -- "$work/bin/$agent_name-universal-valid-copy" "$embedded_universal_agent"
chmod 0755 "$embedded_universal_agent"
"$packaging_dir/verify-bundle.sh" "$universal_bundle" >/dev/null

mkdir -- "$work/unsafe-output"
chmod 0777 "$work/unsafe-output"
if "$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name" \
    --agent-bin "$work/bin/$agent_name" \
    --output "$work/unsafe-output/$BRAND_APP_BUNDLE" >/dev/null 2>&1; then
    fail 'builder accepted a group/world-writable output parent'
fi
[ ! -e "$work/unsafe-output/$BRAND_APP_BUNDLE" ] || fail 'unsafe output parent left an artifact'

launcher_architectures=$(lipo -archs "$work/bin/$launcher_name")
case " $launcher_architectures " in
    *' arm64 '*) mismatched_arch=x86_64 ;;
    *) mismatched_arch=arm64 ;;
esac
fixture "$work/bin/$agent_name-mismatched" "$agent_marker" -arch "$mismatched_arch"
if "$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name" \
    --agent-bin "$work/bin/$agent_name-mismatched" \
    --output "$work/output/mismatched/$BRAND_APP_BUNDLE" >/dev/null 2>&1; then
    fail 'builder accepted mismatched executable architectures'
fi
[ ! -e "$work/output/mismatched/$BRAND_APP_BUNDLE" ] ||
    fail 'architecture mismatch left an artifact'

# A corrupted/substituted UI executable is caught until the payload is explicitly resealed.
cp -X -- "$ui_executable" "$work/ui-original"
printf 'x' >>"$ui_executable"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a UI executable that no longer matches recovery.sha256'
fi
"$packaging_dir/seal-recovery-payload.sh" "$bundle"
"$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null
cp -X -- "$work/ui-original" "$ui_executable"
"$packaging_dir/seal-recovery-payload.sh" "$bundle"
cp -X -- "$payload/frontend.toml" "$work/manifest-original"
printf 'permissions = ["plugins_manage"]\n' >>"$payload/frontend.toml"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a hand-edited bundled manifest'
fi
cp -X -- "$work/manifest-original" "$payload/frontend.toml"
"$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null

# Single-host UI: a missing, symlinked, non-executable or non-embedded (devUrl) build at
# Contents/MacOS/<ui_bin> is rejected even though the recovery copy is still valid.
cp -X -- "$host_ui" "$work/host-ui-original"
rm -- "$host_ui"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail "verifier accepted a bundle without Contents/MacOS/$ui_name"
fi
cp -X -- "$work/bin/$ui_name-dev-form" "$host_ui"
chmod 0755 "$host_ui"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>"$work/host-dev-form.stderr"; then
    fail "verifier accepted a non-embedded Contents/MacOS/$ui_name"
fi
grep -F "$ui_name (host)" "$work/host-dev-form.stderr" >/dev/null ||
    fail 'non-embedded host UI failed at the wrong gate'
rm -- "$host_ui"
ln -s -- "Resources/frontends/$BRAND_UI_BUNDLE_ID/$BRAND_UI_BUNDLE/Contents/MacOS/$ui_name" "$host_ui"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail "verifier accepted a symlinked Contents/MacOS/$ui_name"
fi
rm -- "$host_ui"
cp -X -- "$work/host-ui-original" "$host_ui"
chmod 0644 "$host_ui"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail "verifier accepted a non-executable Contents/MacOS/$ui_name"
fi
chmod 0755 "$host_ui"
"$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null

# Application icon: missing file, symlink, or a drifted CFBundleIconFile is rejected.
mv -- "$app_icon" "$work/icon-original.icns"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail "verifier accepted a bundle without Contents/Resources/$BRAND_ICON_NAME.icns"
fi
ln -s -- "$work/icon-original.icns" "$app_icon"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail "verifier accepted a symlinked Contents/Resources/$BRAND_ICON_NAME.icns"
fi
rm -- "$app_icon"
mv -- "$work/icon-original.icns" "$app_icon"
plutil -replace CFBundleIconFile -string "$BRAND_ICON_NAME-drift" "$bundle/Contents/Info.plist"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a drifted CFBundleIconFile'
fi
plutil -replace CFBundleIconFile -string "$BRAND_ICON_NAME" "$bundle/Contents/Info.plist"
"$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null

mv -- "$agent_icon" "$work/agent-icon-original.icns"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail "verifier accepted a bundle without the Agent icon"
fi
if "$packaging_dir/verify-bundle.sh" --allow-missing-helper-icons "$bundle" >/dev/null 2>&1 ||
    "$packaging_dir/verify-bundle.sh" --allow-missing-agent-icon "$bundle" >/dev/null 2>&1; then
    fail 'legacy verification accepted an incomplete Agent icon'
fi
mv -- "$work/agent-icon-original.icns" "$agent_icon"
plutil -replace CFBundleIconFile -string "$BRAND_ICON_NAME-drift" "$agent_plist"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a drifted Agent CFBundleIconFile'
fi
if "$packaging_dir/verify-bundle.sh" --allow-missing-helper-icons "$bundle" >/dev/null 2>&1 ||
    "$packaging_dir/verify-bundle.sh" --allow-missing-agent-icon "$bundle" >/dev/null 2>&1; then
    fail 'legacy verification accepted a drifted Agent CFBundleIconFile'
fi
plutil -replace CFBundleIconFile -string "$BRAND_ICON_NAME" "$agent_plist"
"$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null

# Menu icon: missing file, symlink, byte drift, or drifted CFBundleIconFile is rejected.
mv -- "$menu_icon" "$work/menu-icon-original.icns"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a bundle without the Menu icon'
fi
if "$packaging_dir/verify-bundle.sh" --allow-missing-helper-icons "$bundle" >/dev/null 2>&1 ||
    "$packaging_dir/verify-bundle.sh" --allow-missing-agent-icon "$bundle" >/dev/null 2>&1; then
    fail 'legacy verification accepted an incomplete Menu icon'
fi
ln -s -- "$work/menu-icon-original.icns" "$menu_icon"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a symlinked Menu icon'
fi
rm -- "$menu_icon"
printf 'drifted-menu-icon\n' >"$menu_icon"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a Menu icon whose bytes differ from the application icon'
fi
rm -- "$menu_icon"
mv -- "$work/menu-icon-original.icns" "$menu_icon"
plutil -replace CFBundleIconFile -string "$BRAND_ICON_NAME-drift" "$menu_plist"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a drifted Menu CFBundleIconFile'
fi
if "$packaging_dir/verify-bundle.sh" --allow-missing-helper-icons "$bundle" >/dev/null 2>&1 ||
    "$packaging_dir/verify-bundle.sh" --allow-missing-agent-icon "$bundle" >/dev/null 2>&1; then
    fail 'legacy verification accepted a drifted Menu CFBundleIconFile'
fi
plutil -replace CFBundleIconFile -string "$BRAND_ICON_NAME" "$menu_plist"
"$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null

# Legacy pre-upgrade bundle compatibility: bundles built before Menu (or both Agent and Menu)
# icons existed fail default strict verification, but pass with the explicit legacy flag.
legacy_helper_bundle="$work/output/legacy-helper-icons/$BRAND_APP_BUNDLE"
mkdir -p -- "$(dirname -- "$legacy_helper_bundle")"
ditto --noqtn --noextattr --noacl "$bundle" "$legacy_helper_bundle"
rm -- "$legacy_helper_bundle/$menu_rel/Contents/Resources/$BRAND_ICON_NAME.icns"
rmdir -- "$legacy_helper_bundle/$menu_rel/Contents/Resources"
plutil -remove CFBundleIconFile "$legacy_helper_bundle/$menu_rel/Contents/Info.plist"
if "$packaging_dir/verify-bundle.sh" "$legacy_helper_bundle" >/dev/null 2>&1; then
    fail 'default strict verifier accepted a legacy bundle without a Menu icon'
fi
"$packaging_dir/verify-bundle.sh" --allow-missing-helper-icons "$legacy_helper_bundle" >/dev/null ||
    fail 'legacy verifier rejected a pre-upgrade bundle without a Menu icon'
"$packaging_dir/verify-bundle.sh" --allow-missing-agent-icon "$legacy_helper_bundle" >/dev/null ||
    fail 'legacy alias --allow-missing-agent-icon rejected a pre-upgrade bundle without a Menu icon'
rm -- "$legacy_helper_bundle/$agent_rel/Contents/Resources/$BRAND_ICON_NAME.icns"
rmdir -- "$legacy_helper_bundle/$agent_rel/Contents/Resources"
plutil -remove CFBundleIconFile "$legacy_helper_bundle/$agent_rel/Contents/Info.plist"
if "$packaging_dir/verify-bundle.sh" "$legacy_helper_bundle" >/dev/null 2>&1; then
    fail 'default strict verifier accepted a legacy bundle without Agent and Menu icons'
fi
"$packaging_dir/verify-bundle.sh" --allow-missing-helper-icons "$legacy_helper_bundle" >/dev/null ||
    fail 'legacy verifier rejected a pre-upgrade bundle without Agent and Menu icons'
"$packaging_dir/verify-bundle.sh" --allow-missing-agent-icon "$legacy_helper_bundle" >/dev/null ||
    fail 'legacy alias --allow-missing-agent-icon rejected a pre-upgrade bundle without Agent and Menu icons'

touch "$bundle/Contents/unexpected"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted an unexpected bundle entry'
fi
rm -- "$bundle/Contents/unexpected"
"$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null

plutil -replace LSMinimumSystemVersion -string 12.0 "$agent_plist"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a mismatched minimum system version'
fi
plutil -replace LSMinimumSystemVersion -string 13.0 "$agent_plist"
plutil -replace LSUIElement -bool false "$agent_plist"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted LSUIElement=false for the agent'
fi
plutil -replace LSUIElement -bool true "$agent_plist"
main_plist="$bundle/Contents/Info.plist"
[ "$(plutil -extract LSUIElement raw -expect bool "$main_plist")" = true ] ||
    fail "generated top-level $BRAND_APP_BUNDLE is not LSUIElement=true"
plutil -replace LSUIElement -bool false "$main_plist"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted LSUIElement=false for the top-level app'
fi
plutil -replace LSUIElement -string true "$main_plist"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a non-boolean LSUIElement for the top-level app'
fi
plutil -remove LSUIElement "$main_plist"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted a top-level app without LSUIElement'
fi
plutil -insert LSUIElement -bool true "$main_plist"
"$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null
plutil -replace CFBundleVersion -string 43 "$agent_plist"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail 'verifier accepted mismatched app and agent build versions'
fi
plutil -replace CFBundleVersion -string "$build_version_value" "$agent_plist"
"$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null

# ADR-0048 decision 8: both the top-level app (which hosts UI/Studio in place) and the UI bundle
# declare both UI languages, falling back to zh-Hans.
for localized_plist in "$main_plist" "$bundle/$payload_rel/$BRAND_UI_BUNDLE/Contents/Info.plist"; do
    [ "$(plutil -extract CFBundleLocalizations json -o - "$localized_plist")" = '["en","zh-Hans"]' ] ||
        fail "generated plist does not declare en and zh-Hans: $localized_plist"
    [ "$(plutil -extract CFBundleDevelopmentRegion raw "$localized_plist")" = zh-Hans ] ||
        fail "generated plist does not fall back to zh-Hans: $localized_plist"
    plutil -replace CFBundleLocalizations -json '["zh-Hans"]' "$localized_plist"
    if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
        fail "verifier accepted a plist without the en localization: $localized_plist"
    fi
    plutil -remove CFBundleLocalizations "$localized_plist"
    if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
        fail "verifier accepted a plist without CFBundleLocalizations: $localized_plist"
    fi
    plutil -insert CFBundleLocalizations -json '["en","zh-Hans"]' "$localized_plist"
    plutil -replace CFBundleDevelopmentRegion -string en "$localized_plist"
    if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
        fail "verifier accepted a plist whose development region is not zh-Hans: $localized_plist"
    fi
    plutil -replace CFBundleDevelopmentRegion -string zh-Hans "$localized_plist"
    "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null
done

# Rebrand without touching a script: a copy of packaging/macos with another brand.env (what
# `scripts/sync-brand.sh` writes after a brand.toml edit) must build and verify a bundle whose
# every name, identifier, icon and manifest comes from that brand.env. Spaces and `&` in the
# product name exercise path quoting and XML escaping.
rebrand="$work/rebrand/packaging/macos"
mkdir -p -- "$(dirname -- "$rebrand")"
cp -R -- "$packaging_dir" "$rebrand"
rm -rf -- "$rebrand/tests"
cat >"$rebrand/brand.env" <<'EOF'
BRAND_PRODUCT_NAME='Quill & Ink'
BRAND_SLUG=quill-ink
BRAND_ENV_PREFIX=QUILL_INK
BRAND_CLI_DAEMON=quilld
BRAND_CLI_CTL=quillctl
BRAND_LAUNCHER_BIN=quill-launcher
BRAND_AGENT_BIN=quill-agent
BRAND_MENU_BIN=quill-menu
BRAND_UI_BIN=quill-ui
BRAND_APP_BUNDLE='Quill & Ink.app'
BRAND_AGENT_BUNDLE='Quill & Ink Agent.app'
BRAND_MENU_BUNDLE='Quill & Ink Menu.app'
BRAND_UI_BUNDLE='Quill & Ink UI.app'
BRAND_ICON_NAME='Quill Ink'
BRAND_APP_BUNDLE_ID=org.example.quill.desktop
BRAND_AGENT_BUNDLE_ID=org.example.quill.agent
BRAND_MENU_BUNDLE_ID=org.example.quill.menu
BRAND_UI_BUNDLE_ID=org.example.quill.ui
EOF
printf 'org.example.quill.desktop\n' >"$rebrand/app-bundle-id.txt"
printf 'org.example.quill.agent\n' >"$rebrand/agent-bundle-id.txt"
printf 'org.example.quill.menu\n' >"$rebrand/menu-bundle-id.txt"
mkdir -- "$work/rebrand/bin"
fixture "$work/rebrand/bin/quill-launcher" 'maild-agent-bundle-id:org.example.quill.agent'
fixture "$work/rebrand/bin/quill-agent" 'maild-agent-bundle-id:org.example.quill.agent'
fixture "$work/rebrand/bin/quill-menu" 'maild-menu-bundle-id:org.example.quill.menu'
fixture "$work/rebrand/bin/quill-ui" 'maild-ui-embedded:org.example.quill.ui'
rebrand_bundle="$work/rebrand/output/Quill & Ink.app"
QUILL_INK_BUNDLE_SHORT_VERSION=5.6.7 QUILL_INK_BUNDLE_BUILD_VERSION=8 \
    "$rebrand/build-bundle.sh" \
        --launcher-bin "$work/rebrand/bin/quill-launcher" \
        --agent-bin "$work/rebrand/bin/quill-agent" \
        --output "$rebrand_bundle" >/dev/null ||
    fail 'builder could not package an alternate brand.env'
QUILL_INK_BUNDLE_SHORT_VERSION=5.6.7 QUILL_INK_BUNDLE_BUILD_VERSION=8 \
    "$rebrand/verify-bundle.sh" "$rebrand_bundle" >/dev/null ||
    fail 'verifier rejected an alternate brand.env bundle'
rebrand_payload="$rebrand_bundle/Contents/Resources/frontends/org.example.quill.ui"
for path in \
    "Contents/MacOS/quill-launcher" \
    "Contents/MacOS/quill-ui" \
    "Contents/Resources/Quill Ink.icns" \
    "Contents/Library/LoginItems/Quill & Ink Agent.app/Contents/MacOS/quill-agent" \
    "Contents/Library/LoginItems/Quill & Ink Agent.app/Contents/Resources/Quill Ink.icns" \
    "Contents/Library/Helpers/Quill & Ink Menu.app/Contents/MacOS/quill-menu" \
    "Contents/Library/Helpers/Quill & Ink Menu.app/Contents/Resources/Quill Ink.icns" \
    "Contents/Resources/frontends/org.example.quill.ui/Quill & Ink UI.app/Contents/MacOS/quill-ui" \
    "Contents/Resources/frontends/org.example.quill.ui/Quill & Ink UI.app/Contents/Resources/Quill Ink.icns"; do
    [ -f "$rebrand_bundle/$path" ] || fail "alternate brand bundle is missing $path"
done
[ "$(plutil -extract CFBundleDisplayName raw "$rebrand_bundle/Contents/Info.plist")" = 'Quill & Ink' ] ||
    fail 'alternate brand display name was not XML-escaped and restored'
[ "$(plutil -extract CFBundleIdentifier raw "$rebrand_bundle/Contents/Info.plist")" = \
    org.example.quill.desktop ] || fail 'alternate brand app identifier drifted'
[ "$(plutil -extract CFBundleIconFile raw "$rebrand_bundle/Contents/Info.plist")" = 'Quill Ink' ] ||
    fail 'alternate brand icon name drifted'
grep -Fqx 'path = "Quill & Ink UI.app"' "$rebrand_payload/frontend.toml" ||
    fail 'alternate brand manifest launch path drifted'
grep -Fqx 'version = "5.6.7"' "$rebrand_payload/frontend.toml" ||
    fail 'alternate brand manifest version drifted'
if LC_ALL=C grep -qi -e maild -e "$BRAND_SLUG" "$rebrand_bundle/Contents/Info.plist" \
    "$rebrand_bundle/Contents/Library/LoginItems/Quill & Ink Agent.app/Contents/Info.plist" \
    "$rebrand_bundle/Contents/Library/Helpers/Quill & Ink Menu.app/Contents/Info.plist" \
    "$rebrand_payload/Quill & Ink UI.app/Contents/Info.plist"; then
    fail 'alternate brand plists still name the repository brand'
fi
# Comments may cite repository paths (crates/maild-ui); the manifest values may not.
if grep -v '^#' "$rebrand_payload/frontend.toml" | LC_ALL=C grep -qi -e maild -e "$BRAND_SLUG"; then
    fail 'alternate brand manifest still names the repository brand'
fi
# Identity manifests that drifted from brand.env (sync-brand.sh not re-run) are rejected.
printf 'org.example.stale.agent\n' >"$rebrand/agent-bundle-id.txt"
if QUILL_INK_BUNDLE_SHORT_VERSION=5.6.7 QUILL_INK_BUNDLE_BUILD_VERSION=8 \
    "$rebrand/verify-bundle.sh" "$rebrand_bundle" >/dev/null 2>"$work/rebrand-drift.stderr"; then
    fail 'verifier accepted *-bundle-id.txt drift from brand.env'
fi
grep -F 'agent-bundle-id.txt differs from brand.env' "$work/rebrand-drift.stderr" >/dev/null ||
    fail 'identity manifest drift failed at the wrong gate'

# Retired legacy UI binary cannot impersonate the sole built-in frontend.
fixture "$work/bin/retired-legacy-ui" 'maild-ui-embedded:dev.featherpost.ui'
if "${unset_versions[@]}" "$packaging_dir/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name" \
    --agent-bin "$work/bin/$agent_name" \
    --ui-bin "$work/bin/retired-legacy-ui" \
    --output "$work/output/retired-ui/$BRAND_APP_BUNDLE" >/dev/null 2>&1; then
    fail 'builder accepted a retired dev.featherpost.ui binary as the built-in UI'
fi
[ ! -e "$work/output/retired-ui/$BRAND_APP_BUNDLE" ] ||
    fail 'retired UI build left an artifact'
cp -X -- "$work/bin/retired-legacy-ui" "$host_ui"
chmod 0755 "$host_ui"
if "$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null 2>&1; then
    fail "verifier accepted a retired dev.featherpost.ui binary at Contents/MacOS/$ui_name"
fi
cp -X -- "$work/host-ui-original" "$host_ui"
chmod 0755 "$host_ui"
"$packaging_dir/verify-bundle.sh" "$bundle" >/dev/null

"${unset_versions[@]}" "$packaging_dir/build-preview-dmg.sh" --app "$default_bundle" \
    --output "$work/output/preview.dmg" >/dev/null
hdiutil verify "$work/output/preview.dmg" >/dev/null

# Local packaging default short-version resolution (build-universal.sh & build-bundle.sh):
# - Never silently falls behind v0.6.0* git tags when crates/maild/Cargo.toml is older (0.4.0);
# - Uses numeric semver max(highest vX.Y.Z* tag, Cargo.toml version);
# - Explicit --short-version overrides always win;
# - Falls back cleanly to Cargo.toml when no git tag exists, and 0.6.0 outside any repo/manifest.
stub_bin="$work/universal-stub-bin"
mkdir -p -- "$stub_bin"
cat >"$stub_bin/pnpm" <<'EOF'
#!/bin/sh
exit 0
EOF
cat >"$stub_bin/cargo" <<'EOF'
#!/bin/sh
set -eu
target=
bin=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --target) target=$2; shift 2 ;;
        --bin) bin=$2; shift 2 ;;
        *) shift ;;
    esac
done
case "$target" in
    aarch64-apple-darwin) arch=arm64 ;;
    x86_64-apple-darwin) arch=x86_64 ;;
    *) exit 1 ;;
esac
mkdir -p -- "$CARGO_TARGET_DIR/$target/release"
cp -X -- "$FIXTURE_SLICE_DIR/${bin}-${arch}" "$CARGO_TARGET_DIR/$target/release/$bin"
chmod 0755 "$CARGO_TARGET_DIR/$target/release/$bin"
EOF
chmod 0755 "$stub_bin/pnpm" "$stub_bin/cargo"

universal_repo="$work/universal-repo"
mkdir -p -- "$universal_repo/packaging" "$universal_repo/crates/maild"
cp -R -- "$packaging_dir" "$universal_repo/packaging/macos"
rm -rf -- "$universal_repo/packaging/macos/tests"
printf '[package]\nname = "maild"\nversion = "0.4.0"\nedition = "2021"\n' \
    >"$universal_repo/crates/maild/Cargo.toml"
git -C "$universal_repo" init -q
git -C "$universal_repo" config user.name 'Packaging Test'
git -C "$universal_repo" config user.email 'packaging-test@example.invalid'
git -C "$universal_repo" add -A
git -C "$universal_repo" commit -qm 'initial 0.4.0'

run_universal_stub() {
    local out=$1
    shift
    "${unset_versions[@]}" \
        PATH="$stub_bin:$PATH" \
        FIXTURE_SLICE_DIR="$work/bin" \
        CARGO_TARGET_DIR="$work/universal-target" \
        "$universal_repo/packaging/macos/build-universal.sh" \
            --output "$out" "$@" >/dev/null
}

# 1. No git tags yet -> falls back to Cargo.toml (0.4.0).
uv_notags="$work/output/uv-notags/$BRAND_APP_BUNDLE"
run_universal_stub "$uv_notags"
[ "$(plutil -extract CFBundleShortVersionString raw "$uv_notags/Contents/Info.plist")" = 0.4.0 ] ||
    fail 'build-universal.sh did not fall back to Cargo.toml when no git tag exists'

# 2. v0.6.0-preview.3 tag overrides stale Cargo.toml 0.4.0 -> 0.6.0.
git -C "$universal_repo" tag v0.6.0-preview.3
uv_tagged="$work/output/uv-tagged/$BRAND_APP_BUNDLE"
run_universal_stub "$uv_tagged"
[ "$(plutil -extract CFBundleShortVersionString raw "$uv_tagged/Contents/Info.plist")" = 0.6.0 ] ||
    fail 'build-universal.sh default short version fell behind v0.6.0-preview.3 tag'
"${unset_versions[@]}" "$universal_repo/packaging/macos/verify-bundle.sh" "$uv_tagged" >/dev/null ||
    fail 'verify-bundle.sh default short version disagreed with build-universal.sh'

# 3. Explicit --short-version override always wins over git tag default.
uv_override="$work/output/uv-override/$BRAND_APP_BUNDLE"
run_universal_stub "$uv_override" --short-version 1.2.3 --build-version 9
[ "$(plutil -extract CFBundleShortVersionString raw "$uv_override/Contents/Info.plist")" = 1.2.3 ] ||
    fail 'build-universal.sh ignored explicit --short-version override'
[ "$(plutil -extract CFBundleVersion raw "$uv_override/Contents/Info.plist")" = 9 ] ||
    fail 'build-universal.sh ignored explicit --build-version override'

# 4. Numeric semver comparison: v0.10.0-preview.1 > v0.6.0-preview.3 -> 0.10.0.
git -C "$universal_repo" tag v0.10.0-preview.1
uv_semver="$work/output/uv-semver/$BRAND_APP_BUNDLE"
run_universal_stub "$uv_semver"
[ "$(plutil -extract CFBundleShortVersionString raw "$uv_semver/Contents/Info.plist")" = 0.10.0 ] ||
    fail 'build-universal.sh did not compare semver numerically (0.10.0 vs 0.6.0)'

# 5. Cargo.toml newer than tags (0.11.0 > v0.10.0-preview.1) -> picks 0.11.0 via max_semver.
printf '[package]\nname = "maild"\nversion = "0.11.0"\nedition = "2021"\n' \
    >"$universal_repo/crates/maild/Cargo.toml"
uv_cargo_newer="$work/output/uv-cargo-newer/$BRAND_APP_BUNDLE"
run_universal_stub "$uv_cargo_newer"
[ "$(plutil -extract CFBundleShortVersionString raw "$uv_cargo_newer/Contents/Info.plist")" = 0.11.0 ] ||
    fail 'build-universal.sh did not pick newer Cargo.toml version over older git tag'

# 6. Standalone packaging/macos copy (non-git, no Cargo.toml, unset env vars) -> 0.6.0 fallback.
standalone_pkg="$work/standalone/packaging/macos"
mkdir -p -- "$(dirname -- "$standalone_pkg")"
cp -R -- "$packaging_dir" "$standalone_pkg"
rm -rf -- "$standalone_pkg/tests"
standalone_bundle="$work/output/standalone/$BRAND_APP_BUNDLE"
"${unset_versions[@]}" "$standalone_pkg/build-bundle.sh" \
    --launcher-bin "$work/bin/$launcher_name" \
    --agent-bin "$work/bin/$agent_name" \
    --output "$standalone_bundle" >/dev/null
[ "$(plutil -extract CFBundleShortVersionString raw "$standalone_bundle/Contents/Info.plist")" = 0.6.0 ] ||
    fail 'standalone build-bundle.sh fallback short version is not 0.6.0'
"${unset_versions[@]}" "$standalone_pkg/verify-bundle.sh" "$standalone_bundle" >/dev/null

"$packaging_dir/dry-run.sh" >/dev/null
printf 'test_bundle: PASS\n'
