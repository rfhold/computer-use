default:
    @just --list

build:
    cargo build --workspace --locked

check:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo test --workspace --locked

proto-tools:
    cargo install --locked --root target/buf-tools protoc-gen-prost@0.5.0 protoc-gen-tonic@0.5.0

proto:
    buf lint
    buf generate

package distro:
    ./packaging/package.sh {{ quote(distro) }}

publish platform mode="":
    #!/usr/bin/env bash
    case {{ quote(platform) }}:{{ quote(mode) }} in
        macos:) exec bash packaging/macos/package.sh --upload ;;
        linux:) exec bash packaging/publish-linux.sh ;;
        linux:--dry-run) exec bash packaging/publish-linux.sh --dry-run ;;
        *) echo 'usage: just publish macos | just publish linux [--dry-run]' >&2; exit 1 ;;
    esac
