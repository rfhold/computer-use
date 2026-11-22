#!/usr/bin/env bash
set -euo pipefail
umask 022

die() {
    printf 'package: %s\n' "$*" >&2
    exit 1
}

need() {
    local tool
    for tool in "$@"; do
        command -v "$tool" >/dev/null || die "required tool not found: $tool"
    done
}

[[ $# == 1 ]] || die "usage: $0 arch|debian|macos"
format=$1
case "$format" in
    arch|debian) ;;
    macos) exec bash "$(dirname -- "${BASH_SOURCE[0]}")/macos/package.sh" ;;
    *) die "usage: $0 arch|debian|macos" ;;
esac

[[ $(uname -s) == Linux ]] || die "packages must be built natively on Linux"
case "$(uname -m)" in
    x86_64) arch=x86_64; deb_arch=amd64 ;;
    aarch64) arch=aarch64; deb_arch=arm64 ;;
    *) die "unsupported architecture: $(uname -m); use x86_64 or aarch64" ;;
esac
rust_target="$arch-unknown-linux-gnu"

[[ -r /etc/os-release ]] || die "cannot identify the build distribution"
# shellcheck disable=SC1091
source /etc/os-release
case "$format" in
    arch)
        if [[ " ${ID:-} ${ID_LIKE:-} " != *' arch '* && ${ID:-} != archarm ]]; then
            die "Arch packages need a native Arch-family build environment (Arch Linux ARM on aarch64)"
        fi
        [[ $EUID != 0 ]] || die "makepkg requires an unprivileged build user"
        need makepkg
        ;;
    debian)
        [[ ${ID:-} == debian && ${VERSION_ID:-} == 13 ]] ||
            die "Debian packages need a native Debian 13 (trixie) build environment"
        need dpkg dpkg-deb dpkg-shlibdeps strip
        [[ $(dpkg --print-architecture) == "$deb_arch" ]] ||
            die "Debian userspace architecture does not match the running system ($arch)"
        ;;
esac
need cargo rustc cc jq desktop-file-validate

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
cd -- "$repo"
[[ $(rustc -vV | sed -n 's/^host: //p') == "$rust_target" ]] ||
    die "use a native Rust toolchain with host target $rust_target"
version=$(cargo metadata --format-version 1 --frozen --no-deps |
    jq -er '[.packages[] | select(.name == "computer-use-native" or .name == "computer-use-mcp") | .version]
        | select(length == 2) | unique | select(length == 1) | .[0]') ||
    die "could not determine a common workspace version for both binaries"
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
    die "unsupported package version: $version (expected MAJOR.MINOR.PATCH)"

desktop-file-validate "$repo/packaging/assets/computer-use.desktop"
out="$repo/target/packages"
mkdir -p -- "$out"
work=$(mktemp -d "$out/.build-$format-$arch.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT

if [[ $format == arch ]]; then
    cp -- "$repo/packaging/arch/PKGBUILD" "$work/"
    export COMPUTER_USE_REPO="$repo" COMPUTER_USE_VERSION="$version"
    export COMPUTER_USE_ARCH="$arch" COMPUTER_USE_RUST_TARGET="$rust_target"
    (
        cd -- "$work"
        export BUILDDIR="$work" PKGDEST="$work" LOGDEST="$work" SRCDEST="$work" PKGEXT=.pkg.tar.zst
        makepkg --nocolor --nosign
    )
    artifact="$work/computer-use-$version-1-$arch.pkg.tar.zst"
else
    # shellcheck source=packaging/common.sh
    source "$repo/packaging/common.sh"
    build_binaries "$repo" "$work/cargo" "$rust_target"
    pkgdir="$work/pkg"
    install_files "$repo" "$work/cargo/$rust_target/release" "$pkgdir"
    strip --strip-unneeded "$pkgdir/usr/bin/computer-use-native" "$pkgdir/usr/bin/computer-use-mcp"

    mkdir -p -- "$work/debian" "$pkgdir/DEBIAN"
    printf 'Source: computer-use\n\nPackage: computer-use\nArchitecture: any\n' >"$work/debian/control"
    dependencies=$(
        cd -- "$work"
        dpkg-shlibdeps -O -e pkg/usr/bin/computer-use-native -e pkg/usr/bin/computer-use-mcp
    )
    [[ $dependencies == shlibs:Depends=?* && $dependencies != *$'\n'* ]] ||
        die "could not determine Debian shared library dependencies"
    cat >"$pkgdir/DEBIAN/control" <<EOF
Package: computer-use
Version: $version-1
Architecture: $deb_arch
Section: utils
Priority: optional
Maintainer: Local build <local@localhost>
Depends: ${dependencies#shlibs:Depends=}, libglib2.0-bin, libgtk-3-bin
Description: Linux desktop backend and stdio MCP server for Computer Use
 Provides desktop screenshots to MCP clients through a local Unix socket.
EOF
    printf '/etc/xdg/autostart/computer-use.desktop\n' >"$pkgdir/DEBIAN/conffiles"
    artifact="$work/computer-use_${version}-1_${deb_arch}.deb"
    dpkg-deb --root-owner-group --build "$pkgdir" "$artifact"
fi

mv -f -- "$artifact" "$out/"
printf '%s\n' "$out/${artifact##*/}"
