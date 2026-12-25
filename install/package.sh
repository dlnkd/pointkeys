#!/bin/bash
# Build a release tarball (x86_64) into dist/: the binary, word list, install
# files, README and LICENSE, plus a .sha256. Build paths are remapped so the
# binary doesn't carry the builder's paths in its panic locations.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
cd "$here"

version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
name="pointkeys-$version-x86_64-linux"

# Build in an old distribution, so the binary runs on systems with an older
# glibc than this one: a binary built on the host needs the host's glibc.
# The image also pins the Rust version to the declared minimum (rust-version).
image="docker.io/library/rust:1.89-slim-bookworm" # Debian 12, glibc 2.36
# What the README and the site promise.
max_glibc=2.34
command -v podman >/dev/null || { echo "package: needs podman" >&2; exit 1; }
podman run --rm --pull=missing \
    -v "$here:/pointkeys:Z" -v pointkeys-cargo-registry:/usr/local/cargo/registry \
    -w /pointkeys -e CARGO_TARGET_DIR=/pointkeys/target/dist \
    -e RUSTFLAGS="--remap-path-prefix=/usr/local/cargo=/cargo" \
    "$image" sh -ec '
        apt-get update -qq && apt-get install -qq -y --no-install-recommends libxkbcommon-dev pkg-config >/dev/null
        cargo build --release --locked'
bin="$here/target/dist/release/pointkeys"

# The newest glibc symbol version the binary asks for must not pass max_glibc.
needs="$(objdump -T "$bin" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)"
if [[ "$(printf '%s\n%s\n' "$needs" "$max_glibc" | sort -V | tail -1)" != "$max_glibc" ]]; then
    echo "package: the binary needs glibc $needs, newer than $max_glibc" >&2
    exit 1
fi
echo "package: the binary needs glibc $needs or newer"
if strings "$bin" | grep -qF "$HOME"; then
    echo "package: the binary still contains $HOME" >&2
    exit 1
fi

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$name/data" "$stage/$name/install" dist
cp "$bin" README.md LICENSE "$stage/$name/"
cp data/words.txt data/next.txt "$stage/$name/data/"
cp install/install.sh install/70-pointkeys-uinput.rules "$stage/$name/install/"
# Owner 0 and no user or group names, whoever builds the archive.
tar czf "dist/$name.tar.gz.part" --owner=0 --group=0 --numeric-owner -C "$stage" "$name"

# Check the archive itself, not the build: unpack it on old systems and run
# the binary there (glibc 2.36, 2.35, and 2.34 on AlmaLinux 9: the minimum).
apt_get="apt-get update -qq && apt-get install -qq -y --no-install-recommends libxkbcommon0"
for target in "docker.io/library/debian:12|$apt_get" "docker.io/library/ubuntu:22.04|$apt_get" \
    "docker.io/library/almalinux:9|dnf install -q -y libxkbcommon tar gzip"; do
    image="${target%%|*}"
    if podman run --rm --pull=missing -v "$here/dist:/dist:ro,Z" "$image" sh -ec "
        ${target#*|} >/dev/null 2>&1
        tar xzf /dist/$name.tar.gz.part -C /tmp
        /tmp/$name/pointkeys --help >/dev/null"; then
        echo "package: the archive runs on $image"
    else
        echo "package: the archive does not run on $image" >&2
        rm -f "dist/$name.tar.gz.part"
        exit 1
    fi
done

mv "dist/$name.tar.gz.part" "dist/$name.tar.gz"
(cd dist && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
echo "dist/$name.tar.gz"
