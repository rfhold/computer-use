#!/bin/sh
set -eu

cd "$(dirname "$0")"
swift build --product protoc-gen-swift
swift build --product protoc-gen-grpc-swift-2
bin_dir=$(swift build --show-bin-path)
PATH="$bin_dir:$PATH" buf generate ../.. --template buf.gen.yaml
