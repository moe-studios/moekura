#!/bin/sh
set -eu

# Microsoft's wheels contain the native CPU library. Keep the Docker and
# CI copies on the same version and verify each archive before extraction.
version=1.32.0
case "$1" in
    amd64)
        arch=x86_64
        package=packages/a3/81/55845186c20cba59f614991f4065dea148e48eeb9749893768c85ce64327
        checksum=99e1074c4b2197accd5073052a465361be17b89c093b8ffb6e6bd8f986c52df8
        ;;
    arm64)
        arch=aarch64
        package=packages/4a/8f/1e43fb994513c7c7a9c6965272ef89d963c1bd4080993a6267bf913701d1
        checksum=e36c187006e7a7c8b8d6d57f1a209dd63f52430dca6c282b177718ad6b841054
        ;;
    *)
        printf 'No ONNX Runtime build for %s\n' "$1" >&2
        exit 1
        ;;
esac

destination=$2
wheel=$(mktemp)
trap 'rm -f "$wheel"' EXIT
curl -fsSL --retry 3 -o "$wheel" \
    "https://files.pythonhosted.org/$package/onnxruntime-$version-cp312-cp312-manylinux_2_28_$arch.whl"
printf '%s  %s\n' "$checksum" "$wheel" | sha256sum -c -

library=libonnxruntime.so.$version
mkdir -p "$destination"
unzip -ojq "$wheel" "onnxruntime/capi/$library" -d "$destination"
ln -sfn "$library" "$destination/libonnxruntime.so.1"
ln -sfn libonnxruntime.so.1 "$destination/libonnxruntime.so"
