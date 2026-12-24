#!/bin/bash
set -euo pipefail
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH

die() {
    printf 'build-preview-dmg: ' >&2
    printf '%s' "$*" | LC_ALL=C tr '\000-\037\177' ' ' >&2
    printf '\n' >&2
    exit 1
}

usage() {
    cat <<EOF
Usage: packaging/macos/build-preview-dmg.sh --app PATH/TO/$BRAND_APP_BUNDLE [--output PATH.dmg] [--sign IDENTITY] [--no-timestamp]

Creates a local signed preview DMG for hands-on testing. It is not a
Developer ID release, is not notarized, never changes the source bundle, and
never overwrites an existing output. The default output is
dist/macos/$BRAND_PRODUCT_NAME-preview.dmg; names come from packaging/macos/brand.env.

Signing identity precedence:
  1. --sign IDENTITY
  2. ${BRAND_ENV_PREFIX}_PREVIEW_SIGN_IDENTITY environment variable
  3. "-" (ad-hoc, default for public CI preview builds)

Ad-hoc signing ("-") always uses --options runtime --timestamp=none.
Non-ad-hoc certificate identities default to --options runtime --timestamp;
pass --no-timestamp for offline local builds or certificates whose issuer is
not accepted by Apple's timestamp authority. Note that macOS 0x200 login
keychains require an Apple-issued Team ID certificate (Apple Development or
Developer ID) for stable cross-update Keychain ACLs; self-signed certificates
without a Team ID still receive cdhash: partition ACLs and re-prompt after
rebuilds.
EOF
}

require_mode() {
    local path=$1
    local expected=$2
    local actual
    actual=$(/usr/bin/stat -f '%Mp%Lp' "$path") ||
        die "cannot inspect permissions: $path"
    [ "$actual" = "$expected" ] ||
        die "unexpected permissions on $path: mode $actual, expected $expected"
}

verify_signed_component() {
    local label=$1
    local target=$2
    local expected_id=$3
    local details
    /usr/bin/codesign --verify --strict=all --verbose=4 "$target" >/dev/null 2>&1 ||
        die "$label signature verification failed"
    details=$(/usr/bin/codesign --display --verbose=4 "$target" 2>&1) ||
        die "cannot inspect $label signature"
    printf '%s\n' "$details" | LC_ALL=C grep -Fqx "Identifier=$expected_id" ||
        die "$label signing identifier is not $expected_id"
    printf '%s\n' "$details" | LC_ALL=C grep -Eq \
        '^CodeDirectory .* flags=.*[(].*runtime.*[)]' ||
        die "$label does not enable the hardened runtime"
}

validate_output_parent() {
    local leaf=$1
    local current=$1
    local current_uid
    current_uid=$(/usr/bin/id -u)
    while :; do
        local owner mode_text mode
        owner=$(/usr/bin/stat -f '%u' "$current") ||
            die "cannot inspect output ancestor: $current"
        mode_text=$(/usr/bin/stat -f '%Mp%Lp' "$current") ||
            die "cannot inspect output ancestor permissions: $current"
        mode=$((mode_text))
        if [ "$current" = "$leaf" ]; then
            [ "$owner" -eq "$current_uid" ] ||
                die "output parent must be owned by the current user: $current"
            [ $((mode & 0022)) -eq 0 ] ||
                die "output parent must not be group/world writable: $current"
        else
            { [ "$owner" -eq "$current_uid" ] || [ "$owner" -eq 0 ]; } ||
                die "output ancestor must be owned by the current user or root: $current"
            if [ $((mode & 0022)) -ne 0 ]; then
                [ "$owner" -eq 0 ] && [ $((mode & 01000)) -ne 0 ] ||
                    die "writable output ancestor must be root-owned and sticky: $current"
            fi
        fi
        [ "$current" != / ] || break
        current=$(dirname -- "$current")
    done
}

[ "$(uname -s)" = Darwin ] || die 'macOS is required'
for tool in /usr/bin/codesign /usr/bin/ditto /usr/bin/hdiutil /usr/bin/id /usr/bin/plutil /usr/bin/stat; do
    [ -x "$tool" ] || die "required system tool is missing: $tool"
done

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
repo_root=$(CDPATH= cd -- "$script_dir/../.." && pwd -P)
# shellcheck source=brand.env
. "$script_dir/brand.env"
app=
output="$repo_root/dist/macos/$BRAND_PRODUCT_NAME-preview.dmg"
sign_identity=
sign_identity_from_cli=false
no_timestamp=false
while [ "$#" -gt 0 ]; do
    case "$1" in
        --app)
            [ "$#" -ge 2 ] || die '--app requires a path'
            app=$2
            shift 2
            ;;
        --output)
            [ "$#" -ge 2 ] || die '--output requires a path'
            output=$2
            shift 2
            ;;
        --sign)
            [ "$#" -ge 2 ] || die '--sign requires an identity'
            sign_identity=$2
            sign_identity_from_cli=true
            [ -n "${sign_identity//[[:space:]]/}" ] || die '--sign must not be empty'
            shift 2
            ;;
        --no-timestamp)
            no_timestamp=true
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *) die "unknown argument: $1" ;;
    esac
done

sign_identity_env="${BRAND_ENV_PREFIX}_PREVIEW_SIGN_IDENTITY"
if [ "$sign_identity_from_cli" = false ]; then
    if [ -n "${!sign_identity_env+x}" ]; then
        sign_identity=${!sign_identity_env}
        [ -n "${sign_identity//[[:space:]]/}" ] ||
            die "$sign_identity_env must not be empty"
    else
        sign_identity='-'
    fi
fi
case "$sign_identity" in
    *$'\n'*|*$'\r'*) die 'signing identity must be a single line' ;;
esac
if [ "$sign_identity" = '-' ] || [ "$no_timestamp" = true ]; then
    timestamp_arg='--timestamp=none'
else
    timestamp_arg='--timestamp'
fi

[ -n "$app" ] || die '--app is required'
[ ! -L "$app" ] && [ -d "$app" ] || die "input must be a non-symlink $BRAND_APP_BUNDLE directory"
[ "$(basename -- "$app")" = "$BRAND_APP_BUNDLE" ] ||
    die "input final component must be $BRAND_APP_BUNDLE"
[ "${output##*.}" = dmg ] || die 'output must end in .dmg'

output_parent=$(dirname -- "$output")
umask 077
mkdir -p -- "$output_parent"
output_parent=$(CDPATH= cd -- "$output_parent" && pwd -P)
validate_output_parent "$output_parent"
output="$output_parent/$(basename -- "$output")"
[ ! -e "$output" ] && [ ! -L "$output" ] || die "output already exists: $output"

work=$(mktemp -d "$output_parent/.$BRAND_SLUG-preview.XXXXXX") ||
    die 'cannot create preview staging directory'
chmod 0700 "$work"
cleanup() {
    rm -rf -- "$work"
}
trap cleanup EXIT HUP INT TERM

# Keep the outer private temporary directory 0700 while preparing the DMG payload,
# signatures, recovery checksum, and image under scoped umask 022 so _CodeSignature
# (0755), CodeResources (0644), and the DMG root (0755) never leak 0700/0600 modes.
umask 022
root="$work/root"
mkdir -m 0755 -- "$root"
/usr/bin/ditto --noqtn --noextattr --noacl "$app" "$root/$BRAND_APP_BUNDLE"
preview="$root/$BRAND_APP_BUNDLE"
agent="$preview/Contents/Library/LoginItems/$BRAND_AGENT_BUNDLE"
ui="$preview/Contents/Resources/frontends/$BRAND_UI_BUNDLE_ID/$BRAND_UI_BUNDLE"
host_ui="$preview/Contents/MacOS/$BRAND_UI_BIN"
short_version=$(/usr/bin/plutil -extract CFBundleShortVersionString raw \
    "$preview/Contents/Info.plist") || die 'cannot read bundle short version'
build_version=$(/usr/bin/plutil -extract CFBundleVersion raw \
    "$preview/Contents/Info.plist") || die 'cannot read bundle build version'
short_version_env="${BRAND_ENV_PREFIX}_BUNDLE_SHORT_VERSION"
build_version_env="${BRAND_ENV_PREFIX}_BUNDLE_BUILD_VERSION"
env "$short_version_env=$short_version" "$build_version_env=$build_version" \
    "$script_dir/verify-bundle.sh" "$preview" >/dev/null

# Preview signing is inside-out across all 4 code objects. Formal release uses
# release-bundle.sh (Developer ID + timestamp + notary + staple).
# Signing rewrites the UI Mach-O, so reseal its recovery checksum before sealing the app.
/usr/bin/codesign --force --sign "$sign_identity" --options runtime "$timestamp_arg" \
    "$ui" >/dev/null
"$script_dir/seal-recovery-payload.sh" "$preview"
/usr/bin/codesign --force --sign "$sign_identity" --options runtime "$timestamp_arg" \
    "$agent" >/dev/null
# Signing the app only seals its CFBundleExecutable (the launcher). The single-host UI
# sibling must be signed explicitly with the hardened runtime first; a linker ad-hoc
# signature would otherwise survive `codesign --verify --deep` without runtime.
/usr/bin/codesign --force --sign "$sign_identity" --identifier "$BRAND_UI_BUNDLE_ID" \
    --options runtime "$timestamp_arg" "$host_ui" >/dev/null
/usr/bin/codesign --force --sign "$sign_identity" --options runtime "$timestamp_arg" \
    "$preview" >/dev/null

# Explicitly normalize DMG root and signature metadata modes before verification and
# hdiutil create, without altering executable bits on binaries.
chmod 0755 "$root"
for sig_dir in \
    "$ui/Contents/_CodeSignature" \
    "$agent/Contents/_CodeSignature" \
    "$preview/Contents/_CodeSignature"; do
    chmod 0755 "$sig_dir"
    chmod 0644 "$sig_dir/CodeResources"
done

require_mode "$work" 0700
require_mode "$root" 0755
for sig_dir in \
    "$ui/Contents/_CodeSignature" \
    "$agent/Contents/_CodeSignature" \
    "$preview/Contents/_CodeSignature"; do
    require_mode "$sig_dir" 0755
    require_mode "$sig_dir/CodeResources" 0644
done

env "$short_version_env=$short_version" "$build_version_env=$build_version" \
    "$script_dir/verify-bundle.sh" "$preview" >/dev/null
/usr/bin/codesign --verify --deep --strict=all --verbose=4 "$preview" >/dev/null 2>&1 ||
    die 'preview signature verification failed'
verify_signed_component "bundled $BRAND_UI_BUNDLE" "$ui" "$BRAND_UI_BUNDLE_ID"
verify_signed_component "$BRAND_AGENT_BUNDLE" "$agent" "$BRAND_AGENT_BUNDLE_ID"
verify_signed_component "host $BRAND_UI_BIN" "$host_ui" "$BRAND_UI_BUNDLE_ID"
verify_signed_component "$BRAND_APP_BUNDLE" "$preview" "$BRAND_APP_BUNDLE_ID"

ln -s /Applications "$root/Applications"
temporary="$work/$BRAND_PRODUCT_NAME-preview.dmg"
/usr/bin/hdiutil create -quiet -fs HFS+ -format UDZO -volname "$BRAND_PRODUCT_NAME Preview" \
    -srcfolder "$root" "$temporary" || die 'hdiutil failed to create preview image'
umask 077
[ ! -e "$output" ] && [ ! -L "$output" ] || die 'output appeared during build'
mv -n -- "$temporary" "$output" || die 'cannot publish preview DMG'
[ -f "$output" ] || die 'preview DMG publication failed'
printf '%s\n' "$output"
