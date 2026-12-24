# shellcheck shell=bash
# Shared default CFBundleShortVersionString resolver for packaging/macos/*.sh.
# Returns max_semver(highest vX.Y.Z* git tag, crates/maild/Cargo.toml version),
# falling back to 0.6.0 if neither a git tag nor a Cargo manifest is present.
# Uses absolute Apple/POSIX tool paths so callers with hostile PATH remain isolated.

default_short_version() {
    local repo_root=${1:-}
    local manifest version tags best candidates=
    if [ -n "$repo_root" ]; then
        manifest="$repo_root/crates/maild/Cargo.toml"
        if [ ! -L "$manifest" ] && [ -f "$manifest" ]; then
            version=$(/usr/bin/sed -n 's/^version = "\([^"]*\)"$/\1/p' "$manifest" | /usr/bin/head -n 1)
            if [ -n "$version" ]; then
                candidates="$version"
            fi
        fi
        if /usr/bin/git -C "$repo_root" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
            tags=$(/usr/bin/git -C "$repo_root" tag --list 'v*' 2>/dev/null || true)
            if [ -n "$tags" ]; then
                if [ -n "$candidates" ]; then
                    candidates="${candidates}"$'\n'"${tags}"
                else
                    candidates="$tags"
                fi
            fi
        fi
    fi
    best=
    if [ -n "$candidates" ]; then
        best=$(printf '%s\n' "$candidates" | /usr/bin/awk '
            function compare_ver(a, b,    pa, pb, na, nb, i, va, vb) {
                na = split(a, pa, ".")
                nb = split(b, pb, ".")
                for (i = 1; i <= 3; i++) {
                    va = (i <= na) ? (pa[i] + 0) : 0
                    vb = (i <= nb) ? (pb[i] + 0) : 0
                    if (va != vb) return va - vb
                }
                return 0
            }
            {
                v = $0
                if (v ~ /^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$/) {
                    sub(/^v/, "", v)
                    sub(/[-+].*$/, "", v)
                } else if (v ~ /^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$/) {
                    sub(/[-+].*$/, "", v)
                } else if (v !~ /^[0-9]+(\.[0-9]+){0,2}$/) {
                    next
                }
                if (best == "" || compare_ver(v, best) > 0) {
                    best = v
                }
            }
            END {
                if (best != "") printf "%s", best
            }
        ')
    fi
    if [ -n "$best" ]; then
        printf '%s' "$best"
    else
        printf '%s' '0.6.0'
    fi
}
