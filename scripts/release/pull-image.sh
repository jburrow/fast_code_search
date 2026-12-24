#!/usr/bin/env bash
# Pull a Docker Official Image for the release smoke test, from whichever
# public registry answers, and tag it with its plain name.
#
#   scripts/release/pull-image.sh IMAGE     # for example ubuntu:20.04
#
# Amazon's public registry and Google's Docker Hub mirror serve the same
# images, by digest. Both limit anonymous pulls per address, and GitHub's
# runners share addresses: "Data limit exceeded" from Amazon alone stopped
# the v0.27.0 release. Each round tries both before waiting.
set -euo pipefail

IMAGE=$1
REGISTRIES=(public.ecr.aws/docker/library mirror.gcr.io/library)

for wait in 0 10 20 30; do
    sleep "$wait"
    for registry in "${REGISTRIES[@]}"; do
        if docker pull -q "$registry/$IMAGE"; then
            docker tag "$registry/$IMAGE" "$IMAGE"
            exit 0
        fi
        echo "$registry did not serve $IMAGE" >&2
    done
done
echo "::error title=Release smoke ($IMAGE)::no registry served the image; fcs was not tested on it"
exit 1
