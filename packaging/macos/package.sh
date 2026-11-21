#!/usr/bin/env bash
set -euo pipefail
umask 022

die() {
    printf 'package macos: %s\n' "$*" >&2
    exit 1
}

[[ $(uname -s) == Darwin ]] || die "the app must be built natively on macOS"
case ${1:-} in
    '') [[ $# == 0 ]] || die "unexpected arguments" ;;
    --upload)
        [[ $# == 1 ]] || die "unexpected arguments"
        token=${FORGEJO_ACCESS_TOKEN:-}
        [[ $token =~ ^[[:alnum:]]+$ ]] ||
            die "set FORGEJO_ACCESS_TOKEN to a Forgejo token with package write access"
        ;;
    *) die "unexpected arguments" ;;
esac
unset FORGEJO_ACCESS_TOKEN

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
cd -- "$repo"
version=$(cargo metadata --format-version 1 --frozen --no-deps |
    jq -er '.packages[] | select(.name == "computer-use-mcp") | .version')
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "unsupported package version: $version"
arch=$(uname -m)
out="$repo/target/packages"
filename="computer-use-$version-macos-$arch.zip"
archive="$out/$filename"
url="https://git.holdenitdown.net/api/packages/rfhold/generic/computer-use/$version/$filename"

if [[ ${1:-} == --upload ]]; then
    [[ -f $archive ]] || die "archive not found; run just package macos first"
    status=$(printf 'Authorization: token %s\n' "$token" |
        /usr/bin/curl --disable --silent --show-error --proto '=https' \
            --connect-timeout 15 --max-time 300 --header @- --upload-file "$archive" \
            --output /dev/null --write-out '%{http_code}' "$url") ||
        die "upload outcome unknown; check $url before retrying"
    case $status in
        201) printf '%s\n' "$url" ;;
        409) die "package file already exists; no overwrite: $url" ;;
        *) die "Forgejo upload failed (HTTP $status)" ;;
    esac
    exit
fi

identity=${COMPUTER_USE_MACOS_SIGN_IDENTITY:-}
profile=${COMPUTER_USE_MACOS_NOTARY_PROFILE:-}
[[ -n $identity && -n $profile ]] ||
    die "set COMPUTER_USE_MACOS_SIGN_IDENTITY and COMPUTER_USE_MACOS_NOTARY_PROFILE"
identities=$(/usr/bin/security find-identity -v -p codesigning)
signer=$(printf '%s\n' "$identities" | awk -F '"' -v identity="$identity" '
    $2 ~ /^Developer ID Application: / {
        split($1, fields, " ")
        hash = fields[2]
        if ($2 == identity || tolower(hash) == tolower(identity)) selected[hash] = 1
    }
    END {
        for (hash in selected) { result = hash; count++ }
        if (count == 1) print result; else exit 1
    }
') || die "select exactly one valid Developer ID Application identity; use its SHA-1 hash if the name is ambiguous"

build_version=${COMPUTER_USE_MACOS_BUILD_VERSION:-1}
[[ $build_version =~ ^[1-9][0-9]*(\.[0-9]+){0,2}$ ]] ||
    die "COMPUTER_USE_MACOS_BUILD_VERSION must start with a positive integer and contain at most three components"

swift build --package-path native/macos --configuration release --force-resolved-versions
swift_bin=$(swift build --package-path native/macos --configuration release --show-bin-path)
cargo build --locked --release --target-dir "$repo/target" -p computer-use-mcp

mkdir -p -- "$out"
work=$(mktemp -d "$out/.build-macos.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
app="$work/Computer Use.app"
contents="$app/Contents"
helper="$contents/Helpers/computer-use-mcp"
plist="$contents/Info.plist"
mkdir -p -- "$contents/MacOS" "$contents/Helpers"
install -m 644 packaging/macos/Info.plist "$plist"
install -m 755 "$swift_bin/ComputerUseMacOS" "$contents/MacOS/ComputerUseMacOS"
install -m 755 target/release/computer-use-mcp "$helper"
/usr/bin/plutil -insert CFBundleShortVersionString -string "$version" "$plist"
/usr/bin/plutil -insert CFBundleVersion -string "$build_version" "$plist"
bundle_id=$(/usr/bin/plutil -extract CFBundleIdentifier raw -o - "$plist")
/usr/bin/lipo -verify_arch "$arch" "$contents/MacOS/ComputerUseMacOS"
/usr/bin/lipo -verify_arch "$arch" "$helper"

sign=(/usr/bin/codesign --force --sign "$signer" --options runtime --timestamp)
"${sign[@]}" --identifier "$bundle_id.mcp" "$helper"
"${sign[@]}" "$app"
/usr/bin/codesign --verify --deep --strict "$app"

/usr/bin/ditto -c -k --keepParent "$app" "$work/submission.zip"
if ! reply=$(xcrun notarytool submit "$work/submission.zip" --keychain-profile "$profile" \
    --wait --timeout 12m --output-format json); then
    [[ -z $reply ]] || printf '%s\n' "$reply" >&2
    die "notarization did not complete"
fi
printf '%s\n' "$reply"
printf '%s\n' "$reply" | jq -e '.status == "Accepted"' >/dev/null ||
    die "Apple did not accept the notarization submission"
xcrun stapler staple "$app"
xcrun stapler validate "$app"
/usr/sbin/spctl --assess --type execute -v "$app"
/usr/bin/ditto -c -k --keepParent "$app" "$work/$filename"
mv -f -- "$work/$filename" "$archive"
/usr/bin/shasum -a 256 "$archive"
printf '%s\n' "$url"
