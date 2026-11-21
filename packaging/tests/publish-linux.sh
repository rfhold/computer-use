#!/usr/bin/env bash
set -euo pipefail

fail() {
    printf 'publish-linux test: %s\n' "$*" >&2
    exit 1
}

unset FORGEJO_ACCESS_TOKEN
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work"/{bin,packaging,target/packages}
cp "$repo/packaging/publish-linux.sh" "$work/packaging/"
cp "$repo/justfile" "$work/"
export PATH="$work/bin:$PATH"
export CURL_LOG="$work/curl.log"
export MOCK_TOKEN=MockForgejoToken123
out="$work/target/packages"
amd="$out/computer-use_7.8.9-1_amd64.deb"
arm="$out/computer-use_7.8.9-1_arm64.deb"
arch="$out/computer-use-7.8.9-1-x86_64.pkg.tar.zst"
deb_url=https://git.holdenitdown.net/api/packages/rfhold/debian/pool/trixie/main/upload
arch_url=https://git.holdenitdown.net/api/packages/rfhold/arch/computer-use

cat >"$work/bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -eu
[[ $* == 'metadata --format-version 1 --frozen --no-deps' ]]
[[ ! ${FORGEJO_ACCESS_TOKEN+x} ]]
printf '%s\n' '{"packages":[{"name":"computer-use-native","version":"7.8.9"},{"name":"computer-use-mcp","version":"7.8.9"}]}'
EOF

cat >"$work/bin/dpkg-deb" <<'EOF'
#!/usr/bin/env bash
set -eu
[[ $1 == --field && $# == 3 && ! ${FORGEJO_ACCESS_TOKEN+x} ]]
sed -n "s/^$3: //p" "$2"
EOF

cat >"$work/bin/bsdtar" <<'EOF'
#!/usr/bin/env bash
set -eu
[[ $1 == -xOf && $3 == .PKGINFO && $# == 3 && ! ${FORGEJO_ACCESS_TOKEN+x} ]]
cat -- "$2"
EOF

# Use a strict curl stand-in so no test can accidentally reach a server.
cat >"$work/bin/curl" <<'EOF'
#!/usr/bin/env bash
set -eu
printf 'attempt\n' >>"$CURL_LOG"
[[ ! ${FORGEJO_ACCESS_TOKEN+x} && ! ${token+x} && $* != *"$MOCK_TOKEN"* ]]
[[ $# == 22 && $1 == --disable && $2 == --silent && $3 == --proto && $4 == '=https' ]]
[[ $5 == --http1.1 && $6 == --connect-timeout && $7 == 15 && $8 == --max-time && $9 == 300 ]]
[[ ${10} == --header && ${11} == @- && ${12} == --header && ${13} == Expect: &&
    ${14} == --header && ${15} == 'Content-Type: application/octet-stream' ]]
[[ ${16} == --upload-file && ${18} == --output && ${19} == /dev/null &&
    ${20} == --write-out && ${21} == '%{http_code}' ]]
IFS= read -r header
[[ $header == "Authorization: token $MOCK_TOKEN" ]]
printf 'PUT %s -> %s\n' "${17}" "${22}" >>"$CURL_LOG"
cat -- "${17}" >>"$CURL_LOG"
if [[ $(grep -c '^attempt$' "$CURL_LOG") == "${MOCK_FAIL_AT:-0}" ]]; then
    if [[ ${MOCK_STATUS:-} == transport ]]; then
        printf 'transport failure: %s\n' "$header" >&2
        exit 28
    fi
    printf '%s' "$MOCK_STATUS"
else
    printf '201'
fi
EOF
chmod +x "$work/bin/"*

fixtures() {
    printf 'Package: computer-use\nVersion: 7.8.9-1\nArchitecture: amd64\n' >"$amd"
    printf 'Package: computer-use\nVersion: 7.8.9-1\nArchitecture: arm64\n' >"$arm"
    printf 'pkgname = computer-use\npkgver = 7.8.9-1\narch = x86_64\n' >"$arch"
    : >"$CURL_LOG"
}

publish() {
    if [[ -n ${JUST:-} ]]; then
        (cd -- "$work" && "$JUST" publish linux "$@")
    else
        bash "$work/packaging/publish-linux.sh" "$@"
    fi
}

expect_failure() {
    local reason=$1
    if result=$(FORGEJO_ACCESS_TOKEN="$MOCK_TOKEN" publish 2>&1); then
        fail "expected failure: $reason"
    fi
    [[ $result == *"$reason"* ]] || fail "wrong failure, expected: $reason"
    [[ $result != *"$MOCK_TOKEN"* ]] || fail "token appeared in a failure message"
}

fixtures
plan=$(publish --dry-run) || fail "dry run failed"
[[ $plan == "$(printf 'Would upload %s -> %s\n' "$amd" "$deb_url" "$arm" "$deb_url" "$arch" "$arch_url")" ]] ||
    fail "dry run reported the wrong files or endpoints"
[[ ! -s $CURL_LOG ]] || fail "dry run invoked curl"

result=$(FORGEJO_ACCESS_TOKEN="$MOCK_TOKEN" token="$MOCK_TOKEN" publish) || fail "expected successful upload"
[[ $result == "$(printf 'Uploaded %s -> %s\n' "$amd" "$deb_url" "$arm" "$deb_url" "$arch" "$arch_url")" ]] ||
    fail "success output did not report the uploads"
{
    printf 'attempt\nPUT %s -> %s\n' "$amd" "$deb_url"
    cat "$amd"
    printf 'attempt\nPUT %s -> %s\n' "$arm" "$deb_url"
    cat "$arm"
    printf 'attempt\nPUT %s -> %s\n' "$arch" "$arch_url"
    cat "$arch"
} | diff - "$CURL_LOG" || fail "wrong upload method, endpoints, or data"

fixtures
rm -- "$arch"
expect_failure 'missing, empty, or unreadable package'
[[ ! -s $CURL_LOG ]] || fail "uploaded with a package missing"

fixtures
sed -i 's/^pkgname = .*/pkgname = other/' "$arch"
expect_failure 'expected pkgname=computer-use, pkgver=7.8.9-1, arch=x86_64'
[[ ! -s $CURL_LOG ]] || fail "uploaded before discovering bad Arch metadata"

fixtures
sed -i 's/^Version: .*/Version: 7.8.9-2/' "$amd"
expect_failure 'Version=7.8.9-1, Architecture=amd64'
[[ ! -s $CURL_LOG ]] || fail "uploaded with a wrong Debian version"

fixtures
sed -i 's/^Architecture: .*/Architecture: amd64/' "$arm"
expect_failure 'Version=7.8.9-1, Architecture=arm64'
[[ ! -s $CURL_LOG ]] || fail "uploaded before discovering a wrong Debian architecture"

fixtures
MOCK_FAIL_AT=2 MOCK_STATUS=409 expect_failure 'already exists; no overwrite'
[[ $result == *"Uploaded $amd -> $deb_url"* && $result != *"Uploaded $arm"* ]] ||
    fail "conflict output did not report which upload succeeded"
[[ $(grep -c '^attempt$' "$CURL_LOG") == 2 ]] || fail "continued or retried after a conflict"

fixtures
MOCK_FAIL_AT=1 MOCK_STATUS=302 expect_failure 'Forgejo upload failed (HTTP 302)'
[[ $(grep -c '^attempt$' "$CURL_LOG") == 1 ]] || fail "continued or retried after a redirect"

fixtures
MOCK_FAIL_AT=2 MOCK_STATUS=500 expect_failure 'the file may already exist; check Forgejo before retrying'
[[ $result == *"Uploaded $amd -> $deb_url"* && $result == *'HTTP 500'* && $result != *"Uploaded $arm"* ]] ||
    fail "server error output did not report the HTTP status and which upload succeeded"
[[ $(grep -c '^attempt$' "$CURL_LOG") == 2 ]] || fail "continued or retried after a server error"

fixtures
MOCK_FAIL_AT=2 MOCK_STATUS=transport expect_failure 'upload outcome unknown'
[[ $result == *"Uploaded $amd -> $deb_url"* && $result != *"Uploaded $arm"* ]] ||
    fail "transport error output did not report which upload succeeded"
[[ $(grep -c '^attempt$' "$CURL_LOG") == 2 ]] || fail "continued or retried after a transport error"

printf 'publish-linux mock tests passed\n'
