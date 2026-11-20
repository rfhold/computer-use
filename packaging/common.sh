build_binaries() {
    local repo=$1 build_dir=$2 rust_target=$3
    (
        cd -- "$repo"
        cargo build --locked --release --target "$rust_target" --target-dir "$build_dir" \
            -p computer-use-native --bin computer-use-native \
            -p computer-use-mcp --bin computer-use-mcp
    )
}

install_files() {
    local repo=$1 binaries=$2 pkgdir=$3
    local assets="$repo/packaging/assets"

    install -Dm755 "$binaries/computer-use-native" "$pkgdir/usr/bin/computer-use-native"
    install -Dm755 "$binaries/computer-use-mcp" "$pkgdir/usr/bin/computer-use-mcp"
    install -Dm644 "$assets/computer-use.desktop" "$pkgdir/usr/share/applications/computer-use.desktop"
    install -Dm644 "$assets/computer-use.desktop" "$pkgdir/etc/xdg/autostart/computer-use.desktop"
    install -Dm644 "$assets/computer-use.svg" "$pkgdir/usr/share/icons/hicolor/scalable/apps/computer-use.svg"
}
