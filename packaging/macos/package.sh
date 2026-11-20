#!/usr/bin/env bash
set -euo pipefail
umask 022

die() {
    printf 'package macos: %s\n' "$*" >&2
    exit 1
}

[[ $(uname -s) == Darwin ]] || die "the app must be built natively on macOS"
identity=${COMPUTER_USE_MACOS_SIGN_IDENTITY:-}
[[ -n $identity ]] ||
    die "set COMPUTER_USE_MACOS_SIGN_IDENTITY to an Apple Development certificate name or SHA-1 hash"

# Accept an exact name only when it selects one identity. Pass its hash to codesign.
identities=$(/usr/bin/security find-identity -v -p codesigning)
signer=$(printf '%s\n' "$identities" | awk -F '"' -v identity="$identity" '
    $2 ~ /^Apple Development: / {
        split($1, fields, " ")
        hash = fields[2]
        if ($2 == identity || tolower(hash) == tolower(identity)) {
            selected = hash
            count++
        }
    }
    END { if (count == 1) print selected; else exit 1 }
') || die "identity must select exactly one valid Apple Development certificate with a private key in Keychain"

for tool in cargo jq swift; do
    command -v "$tool" >/dev/null || die "required tool not found: $tool"
done

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
cd -- "$repo"
version=$(cargo metadata --format-version 1 --frozen --no-deps |
    jq -er '.packages[] | select(.name == "computer-use-mcp") | .version')
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
    die "unsupported package version: $version (expected MAJOR.MINOR.PATCH)"
build_version=${COMPUTER_USE_MACOS_BUILD_VERSION:-1}
[[ $build_version =~ ^[1-9][0-9]*(\.[0-9]+){0,2}$ ]] ||
    die "COMPUTER_USE_MACOS_BUILD_VERSION must contain one to three dot-separated integers and start with a positive integer"

swift build --package-path native/macos --configuration release --force-resolved-versions >&2
swift_bin=$(swift build --package-path native/macos --configuration release --show-bin-path)
cargo build --locked --release --target-dir "$repo/target" -p computer-use-mcp >&2

out="$repo/target/packages"
mkdir -p -- "$out"
artifact="$out/Computer Use.app"
work=$(mktemp -d "$out/.build-macos.XXXXXXXX")
previous="$work/Previous.app"
cleanup() {
    if [[ -d $previous && ! -e $artifact && ! -L $artifact ]]; then
        mv -- "$previous" "$artifact" || return
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT

app="$work/Computer Use.app"
contents="$app/Contents"
mkdir -p -- "$contents/MacOS" "$contents/Helpers"
install -m 644 packaging/macos/Info.plist "$contents/Info.plist"
install -m 755 "$swift_bin/ComputerUseMacOS" "$contents/MacOS/ComputerUseMacOS"
install -m 755 target/release/computer-use-mcp "$contents/Helpers/computer-use-mcp"
/usr/bin/plutil -insert CFBundleShortVersionString -string "$version" "$contents/Info.plist"
/usr/bin/plutil -insert CFBundleVersion -string "$build_version" "$contents/Info.plist"
bundle_id=$(/usr/bin/plutil -extract CFBundleIdentifier raw -o - "$contents/Info.plist")

sign=(/usr/bin/codesign --force --sign "$signer" --timestamp=none)
"${sign[@]}" --identifier "$bundle_id.mcp" "$contents/Helpers/computer-use-mcp"
"${sign[@]}" "$app"
/usr/bin/codesign --verify --deep --strict "$app"

if [[ -e $artifact || -L $artifact ]]; then
    [[ -d $artifact && ! -L $artifact ]] &&
        [[ $(/usr/bin/plutil -extract CFBundleIdentifier raw -o - "$artifact/Contents/Info.plist") == "$bundle_id" ]] ||
        die "refusing to replace an unexpected entry at $artifact"
    mv -- "$artifact" "$previous"
fi
mv -- "$app" "$artifact"
printf '%s\n' "$artifact"
