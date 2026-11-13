#!/bin/sh
# Exercises install.sh end to end in a scratch directory (P11-03): a dry run against an empty dist directory, an
# install from a locally signed release, a tampered artifact and a wrong signer refused with nothing installed, a
# purge that keeps configuration. The release workflow runs it in clean Debian and Alpine containers.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT INT TERM
installer="$here/install.sh"

case "$(uname -s)/$(uname -m)" in
    Darwin/arm64) triple=aarch64-apple-darwin ;;
    Darwin/x86_64) triple=x86_64-apple-darwin ;;
    Linux/x86_64|Linux/amd64) triple=x86_64-unknown-linux-musl ;;
    Linux/aarch64|Linux/arm64) triple=aarch64-unknown-linux-musl ;;
    *) echo "skipped: no artifact for this machine"; exit 0 ;;
esac

# 1. A dry run against a dist directory that holds nothing yet changes nothing.
mkdir -p "$scratch/empty"
sh "$installer" --dry-run --from "$scratch/empty" --prefix "$scratch/prefix" > "$scratch/dry.log"
grep -q "dry run: nothing was changed" "$scratch/dry.log"
[ ! -e "$scratch/prefix" ] || { echo "a dry run created the prefix"; exit 1; }

# 2. A release signed with a throwaway key installs.
dist="$scratch/dist"
mkdir -p "$dist"
printf '#!/bin/sh\necho kordlet test build\n' > "$dist/kordlet-$triple"
if command -v sha256sum >/dev/null; then
    (cd "$dist" && sha256sum "kordlet-$triple" > SHA256SUMS)
else
    (cd "$dist" && shasum -a 256 "kordlet-$triple" > SHA256SUMS)
fi
ssh-keygen -q -t ed25519 -N '' -C kordlet-release -f "$scratch/release-key"
printf 'kordlet-release namespaces="kordlet-release" %s\n' "$(cut -d' ' -f1,2 "$scratch/release-key.pub")" > "$scratch/signers"
ssh-keygen -q -Y sign -f "$scratch/release-key" -n kordlet-release "$dist/SHA256SUMS"
mkdir -p "$scratch/home/.config/kordlet"
echo "keep = true" > "$scratch/home/.config/kordlet/worker.toml"
HOME="$scratch/home" sh "$installer" --from "$dist" --prefix "$scratch/prefix" --signers "$scratch/signers" > "$scratch/install.log"
[ "$("$scratch/prefix/bin/kordlet")" = "kordlet test build" ]
grep -qx "keep = true" "$scratch/home/.config/kordlet/worker.toml"

# 3. A tampered artifact, or a signature from another key, installs nothing.
rm -rf "$scratch/prefix2"
cp -R "$dist" "$scratch/tampered"
echo "# changed" >> "$scratch/tampered/kordlet-$triple"
if sh "$installer" --from "$scratch/tampered" --prefix "$scratch/prefix2" --signers "$scratch/signers" 2>/dev/null; then
    echo "a tampered artifact was installed"; exit 1
fi
[ ! -e "$scratch/prefix2/bin/kordlet" ]
ssh-keygen -q -t ed25519 -N '' -C other -f "$scratch/other-key"
printf 'kordlet-release namespaces="kordlet-release" %s\n' "$(cut -d' ' -f1,2 "$scratch/other-key.pub")" > "$scratch/other-signers"
if sh "$installer" --from "$dist" --prefix "$scratch/prefix2" --signers "$scratch/other-signers" 2>/dev/null; then
    echo "a release signed by another key was installed"; exit 1
fi
[ ! -e "$scratch/prefix2/bin/kordlet" ]

# 4. Purge removes what was installed and keeps configuration.
HOME="$scratch/home" sh "$installer" --purge --prefix "$scratch/prefix" > /dev/null
[ ! -e "$scratch/prefix/bin/kordlet" ]
grep -qx "keep = true" "$scratch/home/.config/kordlet/worker.toml"
echo "install.sh: all checks passed"
