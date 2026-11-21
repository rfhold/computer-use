#!/usr/bin/env bash
set +x
set -euo pipefail

die() {
    printf 'publish linux: %s\n' "$*" >&2
    exit 1
}

dry_run=false
case $#:${1:-} in
    0:) ;;
    1:--dry-run) dry_run=true ;;
    *) die "usage: just publish linux [--dry-run]" ;;
esac

if ! $dry_run; then
    token=${FORGEJO_ACCESS_TOKEN:-}
    export -n token
    [[ $token =~ ^[a-zA-Z0-9]+$ ]] ||
        die "set FORGEJO_ACCESS_TOKEN to a Forgejo token with package write access"
fi
unset FORGEJO_ACCESS_TOKEN

for tool in cargo jq dpkg-deb bsdtar awk; do
    command -v "$tool" >/dev/null || die "required tool not found: $tool"
done

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
cd -- "$repo"
version=$(cargo metadata --format-version 1 --frozen --no-deps |
    jq -er '[.packages[] | select(.name == "computer-use-native" or .name == "computer-use-mcp") | .version]
        | select(length == 2) | unique | select(length == 1) | .[0]') ||
    die "could not determine a common workspace version for both binaries"
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
    die "unsupported package version: $version (expected MAJOR.MINOR.PATCH)"

out="$repo/target/packages"
debs=("$out/computer-use_${version}-1_amd64.deb" "$out/computer-use_${version}-1_arm64.deb")
arch_pkg="$out/computer-use-$version-1-x86_64.pkg.tar.zst"
files=("${debs[@]}" "$arch_pkg")
base=https://git.holdenitdown.net/api/packages/rfhold
deb_url="$base/debian/pool/trixie/main/upload"
urls=("$deb_url" "$deb_url" "$base/arch/computer-use")

for file in "${files[@]}"; do
    [[ -f $file && -r $file && -s $file ]] || die "missing, empty, or unreadable package: $file"
done

check_deb() {
    local file=$1 arch=$2 name release architecture
    name=$(dpkg-deb --field "$file" Package) &&
        release=$(dpkg-deb --field "$file" Version) &&
        architecture=$(dpkg-deb --field "$file" Architecture) ||
        die "could not read Debian package metadata: $file"
    [[ $name == computer-use && $release == "$version-1" && $architecture == "$arch" ]] ||
        die "expected Package=computer-use, Version=$version-1, Architecture=$arch in $file"
}

check_deb "${debs[0]}" amd64
check_deb "${debs[1]}" arm64
bsdtar -xOf "$arch_pkg" .PKGINFO |
    awk -F ' = ' -v release="$version-1" '
        $1 == "pkgname" { names++; if (NF == 2) name = $2 }
        $1 == "pkgver"  { versions++; if (NF == 2) version = $2 }
        $1 == "arch"    { arches++; if (NF == 2) arch = $2 }
        END { exit !(names == 1 && name == "computer-use" &&
                     versions == 1 && version == release &&
                     arches == 1 && arch == "x86_64") }
    ' || die "expected pkgname=computer-use, pkgver=$version-1, arch=x86_64 in $arch_pkg"

if $dry_run; then
    for i in "${!files[@]}"; do
        printf 'Would upload %s -> %s\n' "${files[i]}" "${urls[i]}"
    done
    exit
fi

command -v curl >/dev/null || die "required tool not found: curl"
for i in "${!files[@]}"; do
    file=${files[i]}
    url=${urls[i]}
    status=$(printf 'Authorization: token %s\n' "$token" |
        curl --disable --silent --proto '=https' --http1.1 --connect-timeout 15 --max-time 300 \
            --header @- --header 'Expect:' --header 'Content-Type: application/octet-stream' \
            --upload-file "$file" --output /dev/null --write-out '%{http_code}' "$url" 2>/dev/null) ||
        die "upload outcome unknown for $file -> $url; check Forgejo before retrying"
    case $status in
        201) printf 'Uploaded %s -> %s\n' "$file" "$url" ;;
        409) die "package file already exists; no overwrite: $file -> $url" ;;
        5[0-9][0-9]) die "Forgejo returned HTTP $status for $file -> $url; the file may already exist; check Forgejo before retrying" ;;
        [1-9][0-9][0-9]) die "Forgejo upload failed (HTTP $status): $file -> $url" ;;
        *) die "upload outcome unknown for $file -> $url; check Forgejo before retrying" ;;
    esac
done
