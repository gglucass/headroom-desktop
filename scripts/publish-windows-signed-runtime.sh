#!/usr/bin/env bash
# Publishes the signed Windows runtime where the app downloads it
# (tool_manager::signed_windows_runtime_url): one release per archive SHA-256.
# FROZEN: shipped builds pin that SHA and read the release live, so an
# existing asset is never replaced; a different archive gets a different tag.
#
# `reuse` mode, run on a cache miss before signing: fetch the archive an
# earlier build published for this cache key, so this build verifies it
# instead of signing ~690 files again (Artifact Signing bills per signature).
# actions/cache misses whenever main builds what staging signed (main cannot
# read staging's caches) or the repo's 10 GB cap evicted it.
# build-windows-signed-runtime.ps1 then checks every signature and
# smoke-tests it, as for a cache hit. Any failure here just means signing.
set -euo pipefail
export GH_REPO="${GITHUB_REPOSITORY:?}"
archive="src-tauri/resources/windows-signed-runtime.tar.gz"
name="windows-signed-runtime.tar.gz"
key="$(python scripts/build-windows-signed-runtime.py cache-key)"

if [[ "${1:-}" == reuse ]]; then
  tag="$(gh api "repos/$GH_REPO/releases?per_page=100" --paginate -q \
    ".[] | select(.tag_name | startswith(\"signed-windows-runtime-\"))
         | select((.body // \"\") | contains(\"cache-key: $key\")) | .tag_name" |
    sed -n 1p)" || tag=""
  if [[ -z "$tag" ]]; then
    echo "No published signed runtime for cache key $key; signing it."
    exit 0
  fi
  if gh release download "$tag" -p "$name" -O "$archive" --clobber &&
    [[ "$(sha256sum "$archive" | cut -d' ' -f1)" == "${tag#signed-windows-runtime-}" ]]; then
    echo "Reusing $tag instead of signing the runtime again." | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
  else
    rm -f "$archive"
    echo "::warning::Could not reuse $tag; signing the runtime instead."
  fi
  exit 0
fi

sha="${HEADROOM_SIGNED_RUNTIME_SHA256:?set by build-windows-signed-runtime.ps1}"
tag="signed-windows-runtime-$sha"

published_digest() {
  gh release view "$tag" --json assets \
    -q ".assets[] | select(.name == \"$name\") | .digest" 2>/dev/null || true
}

digest="$(published_digest)"
if [[ -z "$digest" ]]; then
  # --latest=false: a full release otherwise becomes releases/latest, which
  # has no latest.json, and every install's update check 404s.
  # The cache-key line is what `reuse` looks for.
  gh release view "$tag" >/dev/null 2>&1 ||
    gh release create "$tag" --latest=false \
      --title "Signed Windows runtime ${sha:0:12}" \
      --notes "Python runtime with every PE file Authenticode-signed. Downloaded by Headroom on Windows by URL and SHA-256.

cache-key: $key" ||
    gh release view "$tag" >/dev/null # another build created it first
  # A failed or raced upload is caught by the digest check below.
  gh release upload "$tag" "$archive" || true
  digest="$(published_digest)"
fi
if [[ "$digest" != "sha256:$sha" ]]; then
  echo "::error::$tag holds '${digest:-no asset}', expected sha256:$sha" >&2
  exit 1
fi
echo "Signed Windows runtime published: $tag" | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
