#!/usr/bin/env bash
set -euo pipefail

: "${NIGHTLY_TAG:?NIGHTLY_TAG must be set}"
: "${TARGET_SHA:?TARGET_SHA must be set}"

EXPECTED_SHA=$(git rev-parse "${TARGET_SHA}^{commit}")

if git rev-parse -q --verify "refs/tags/${NIGHTLY_TAG}" >/dev/null 2>&1; then
  EXISTING_SHA=$(git rev-parse "refs/tags/${NIGHTLY_TAG}^{commit}")
  if [[ "$EXISTING_SHA" != "$EXPECTED_SHA" ]]; then
    echo "::error::Immutable tag '${NIGHTLY_TAG}' already points to ${EXISTING_SHA} (expected ${EXPECTED_SHA})." >&2
    exit 1
  fi
  exit 0
fi

git -c user.name="github-actions[bot]" \
  -c user.email="41898282+github-actions[bot]@users.noreply.github.com" \
  tag -a "$NIGHTLY_TAG" "$EXPECTED_SHA" -m "ShaPrint $NIGHTLY_TAG"
