#!/bin/sh
# Installs the kordlet binary for this machine from a release (P11-03). POSIX sh.
#
#   sh install.sh [--from <dir or https URL>] [--prefix <dir>] [--signers <allowed_signers file>]
#                 [--dry-run] [--purge] [--yes]
#
# What it does, in order, and nothing else:
#   1. picks the artifact for this machine (macOS on Apple silicon or Intel, Linux on x86_64 or arm64);
#   2. fetches SHA256SUMS, SHA256SUMS.sig and the artifact from --from (a release URL or a local dist directory);
#   3. verifies the signature of SHA256SUMS with the release signers file (ssh-keygen -Y verify, namespace
#      kordlet-release) and then the artifact's SHA-256 against SHA256SUMS; any failure stops before anything is
#      installed;
#   4. installs the binary as <prefix>/bin/kordlet (a temp file renamed into place) and records what it installed in
#      <prefix>/share/kordlet/install-manifest.
#
# It never writes, overwrites or removes configuration or data: `kordlet setup` writes configuration, and --purge
# removes only the files listed in the install manifest. --dry-run verifies what it can and prints every step
# without changing anything.

set -eu

FROM="${KORDLET_RELEASE_URL:-}"
PREFIX="${KORDLET_PREFIX:-$HOME/.local}"
SIGNERS="${KORDLET_RELEASE_SIGNERS:-}"
DRY_RUN=0
PURGE=0
YES=0
NAMESPACE="kordlet-release"
IDENTITY="kordlet-release"

say() { printf 'kordlet install: %s\n' "$*"; }
fail() { printf 'kordlet install: %s\n' "$*" >&2; exit 1; }
run() {
    if [ "$DRY_RUN" -eq 1 ]; then
        say "would run: $*"
    else
        "$@"
    fi
}

while [ $# -gt 0 ]; do
    case "$1" in
        --from) [ $# -ge 2 ] || fail "--from needs a directory or URL"; FROM="$2"; shift 2 ;;
        --prefix) [ $# -ge 2 ] || fail "--prefix needs a directory"; PREFIX="$2"; shift 2 ;;
        --signers) [ $# -ge 2 ] || fail "--signers needs a file"; SIGNERS="$2"; shift 2 ;;
        --dry-run) DRY_RUN=1; shift ;;
        --purge) PURGE=1; shift ;;
        --yes) YES=1; shift ;;
        -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
        *) fail "unknown argument: $1" ;;
    esac
done

MANIFEST="$PREFIX/share/kordlet/install-manifest"

if [ "$PURGE" -eq 1 ]; then
    if [ ! -f "$MANIFEST" ]; then
        say "nothing to purge: no install manifest at $MANIFEST"
        exit 0
    fi
    while IFS= read -r installed; do
        case "$installed" in
            "$PREFIX"/*) run rm -f "$installed" ;;
            *) say "skipping $installed: not under $PREFIX" ;;
        esac
    done < "$MANIFEST"
    run rm -f "$MANIFEST"
    say "purged the files this installer installed; configuration and data are untouched"
    exit 0
fi

[ -n "$FROM" ] || fail "--from is required (a release URL or a local dist directory)"

os=$(uname -s)
arch=$(uname -m)
case "$os/$arch" in
    Darwin/arm64) triple="aarch64-apple-darwin" ;;
    Darwin/x86_64) triple="x86_64-apple-darwin" ;;
    Linux/x86_64|Linux/amd64) triple="x86_64-unknown-linux-musl" ;;
    Linux/aarch64|Linux/arm64) triple="aarch64-unknown-linux-musl" ;;
    *) fail "no release artifact for $os/$arch; on Windows use install.ps1" ;;
esac
artifact="kordlet-$triple"
say "this machine is $os/$arch: artifact $artifact"

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d' ' -f1
    else
        fail "neither sha256sum nor shasum is available"
    fi
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT INT TERM

fetch() {
    name="$1"
    case "$FROM" in
        https://*)
            if [ "$DRY_RUN" -eq 1 ]; then
                say "would download $FROM/$name"
                return 1
            fi
            command -v curl >/dev/null 2>&1 || fail "curl is needed to download a release"
            curl --proto '=https' --tlsv1.2 -fsSL "$FROM/$name" -o "$work/$name" || fail "cannot download $name"
            ;;
        http://*) fail "a release is fetched over https only" ;;
        *)
            if [ -f "$FROM/$name" ]; then
                cp "$FROM/$name" "$work/$name"
            elif [ "$DRY_RUN" -eq 1 ]; then
                say "would read $FROM/$name (not there yet)"
                return 1
            else
                fail "$FROM/$name is missing"
            fi
            ;;
    esac
    return 0
}

have_sums=0
fetch SHA256SUMS && have_sums=1
have_sig=0
fetch SHA256SUMS.sig && have_sig=1
have_bin=0
fetch "$artifact" && have_bin=1

# 3. Signature first, then the checksum: nothing is installed unless both hold.
if [ "$have_sums" -eq 1 ] && [ "$have_sig" -eq 1 ]; then
    [ -n "$SIGNERS" ] || fail "--signers names the release signers file (allowed_signers format)"
    [ -f "$SIGNERS" ] || fail "the signers file $SIGNERS does not exist"
    command -v ssh-keygen >/dev/null 2>&1 || fail "ssh-keygen (OpenSSH 8 or later) is needed to verify the release"
    ssh-keygen -Y verify -f "$SIGNERS" -I "$IDENTITY" -n "$NAMESPACE" -s "$work/SHA256SUMS.sig" \
        < "$work/SHA256SUMS" >/dev/null 2>&1 || fail "the signature of SHA256SUMS does not verify; nothing installed"
    say "the signature of SHA256SUMS verifies"
elif [ "$DRY_RUN" -eq 1 ]; then
    say "would verify SHA256SUMS.sig with ${SIGNERS:-the signers file}"
else
    fail "SHA256SUMS and SHA256SUMS.sig are both required"
fi

if [ "$have_sums" -eq 1 ] && [ "$have_bin" -eq 1 ]; then
    want=$(awk -v f="$artifact" '$2 == f || $2 == "*" f { print $1 }' "$work/SHA256SUMS")
    [ -n "$want" ] || fail "$artifact is not listed in SHA256SUMS"
    got=$(sha256 "$work/$artifact")
    [ "$want" = "$got" ] || fail "$artifact does not match SHA256SUMS; nothing installed"
    say "$artifact matches SHA256SUMS"
elif [ "$DRY_RUN" -eq 1 ]; then
    say "would check $artifact against SHA256SUMS"
fi

# 4. Install the binary only; configuration is never written here.
target="$PREFIX/bin/kordlet"
if [ -e "$target" ] && [ "$YES" -ne 1 ] && [ "$DRY_RUN" -ne 1 ]; then
    say "replacing the existing $target (pass --yes to skip this notice)"
fi
run mkdir -p "$PREFIX/bin" "$PREFIX/share/kordlet"
if [ "$DRY_RUN" -eq 1 ]; then
    say "would install $artifact as $target and record it in $MANIFEST"
    say "dry run: nothing was changed"
    exit 0
fi
cp "$work/$artifact" "$target.new"
chmod 0755 "$target.new"
mv -f "$target.new" "$target"
printf '%s\n' "$target" > "$MANIFEST"
say "installed $target; run \`kordlet setup\` to configure (existing configuration is kept as it is)"
