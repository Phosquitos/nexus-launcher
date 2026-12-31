#!/usr/bin/env bash
# Fetch the digest-pinned builder base through the reviewed registry config.
set -euo pipefail

if (( $# != 3 )); then
    echo "Usage: bash $0 REGISTRIES_CONF FALLBACK_REGISTRIES_CONF CONTAINERFILE" >&2
    exit 2
fi
registries=$1
fallback_registries=$2
containerfile=$3
if [[ ! -f $registries || -L $registries || ! -f $fallback_registries ||
      -L $fallback_registries || ! -f $containerfile || -L $containerfile ]]; then
    echo 'Expected regular registries.conf and Containerfile inputs.' >&2
    exit 2
fi
base=$(awk '$1 == "FROM" { print $2; exit }' "$containerfile")
if [[ ! $base =~ @sha256:[0-9a-f]{64}$ ]]; then
    echo 'The builder base image must be pinned by a SHA-256 digest.' >&2
    exit 2
fi
command -v podman >/dev/null || { echo 'Install Podman first.' >&2; exit 2; }

local_image=0
podman image exists "$base" || local_image=$?
if (( local_image == 1 )); then
    if ! CONTAINERS_REGISTRIES_CONF=$registries \
        podman pull --platform linux/amd64 --quiet "$base"; then
        echo 'Primary builder base pull failed; retrying from Docker Hub.' >&2
        CONTAINERS_REGISTRIES_CONF=$fallback_registries \
            podman pull --platform linux/amd64 --quiet "$base"
    fi
elif (( local_image != 0 )); then
    echo "Unable to check the local builder image (exit $local_image)." >&2
    exit "$local_image"
fi

expected=${base#*@}
actual=$(podman image inspect --format '{{.Digest}}' "$base")
platform=$(podman image inspect --format '{{.Os}}/{{.Architecture}}' "$base")
if [[ $actual != "$expected" ]]; then
    echo "Builder base digest mismatch: expected $expected, got $actual." >&2
    exit 1
fi
if [[ $platform != linux/amd64 ]]; then
    echo "Builder base platform mismatch: expected linux/amd64, got $platform." >&2
    exit 1
fi
