#!/usr/bin/env bash
# Dependency advisory audits, shared by CI's advisories job (test.yml) and the
# release train, which puts anything red at the top of its release PR. An
# advisories-only red still publishes a staging rc, so an advisory published
# overnight does not cost the night's verify; no stable ships until this passes
# (release-macos.yml waits for a green Test). Every accepted advisory is an
# ignore below with its reason; drop each with the pin that carries it.
# Usage: scripts/advisories.sh [rust|npm|python]... (no argument runs all three).
# Every audit runs even when an earlier one fails, so one run lists all of them.
set -u
cd "$(dirname "$0")/.."

rust() {
  # The first two ignores are quick-xml DoS advisories reachable only through
  # tauri's own tree (plist 1.8 pins ^0.38, tauri-winrt-notification 0.7
  # pins ^0.37; both reject 0.41, so there is no upgrade from here).
  # Neither parse path takes attacker-controlled XML -- plist reads our
  # own bundle Info.plist, and the notification crate serializes toast XML
  # we generate. Drop these the moment a tauri bump moves the pins;
  # `cargo audit` prints them as unnecessary ignores when that happens.
  # RUSTSEC-2026-0724 (zbus: a message with an unknown header field ends the
  # program's D-Bus connection; denial of service, Linux only) names only
  # >=6.9.0 as fixed, but 5.19.1 and up in 5.x carry the same fix, and we
  # compile 5.19.2.
  # Its users are notify-rust (notifications) and tauri-plugin-single-instance,
  # whose 2.4.1 and latest 2.5.5 both need ^5.9, so 6.x does not resolve. The
  # lock's other copy, 4.4.0, is never compiled: it belongs to secret-service,
  # a keyring backend we do not enable. Drop once the advisory lists 5.19.1
  # and a keyring bump takes 4.4.0 out of the lock.
  # RUSTSEC-2026-0740 (zbus) and RUSTSEC-2026-0741 (zvariant): one message can
  # end the D-Bus connection, use up memory or cause a panic; denial of service
  # only. The copies we compile, zbus 5.19.2 and zvariant 5.15.2, are the fixed
  # ones. What still trips the audit is that same never-compiled zbus 4.4.0 and
  # its zvariant 4.2.0: secret-service 4.0.0 caps both, and 4.x has no fixed
  # release. `cargo tree -i zbus@4.4.0` prints nothing on any target we ship.
  # Drop with the keyring bump that takes them out of the lock.
  cargo audit --file src-tauri/Cargo.lock \
    --ignore RUSTSEC-2026-0194 \
    --ignore RUSTSEC-2026-0195 \
    --ignore RUSTSEC-2026-0724 \
    --ignore RUSTSEC-2026-0740 \
    --ignore RUSTSEC-2026-0741
}

npm() {
  # --omit=dev: a devDependency advisory is not in the shipped bundle and
  # would block releases on something users never run.
  command npm audit --audit-level=high --omit=dev
}

python() {
  # Audits the pins each platform installs, not the lock files as-is:
  # pip-audit evaluates environment markers against the runner, so a
  # direct audit silently skips the Intel-Mac-only pins. --export
  # resolves markers per target first (offline). The ignores:
  # - PYSEC-2025-194 (torch.jit.script memory corruption): exploiting it
  #   means running attacker-written TorchScript locally, and nothing in
  #   headroom calls torch.jit. The fix is torch 2.13, a native bump with
  #   its own macOS-arch review; drop the ignore with that bump.
  # - PYSEC-2026-3447 (setuptools MANIFEST.in excludes vs NFD names):
  #   only reachable when building an sdist, which the runtime never does
  #   (--only-binary=:all:). Drop when setuptools moves to >=83.
  # - PYSEC-2026-3552/3553/3554: cryptography 48.0.1 on Intel Macs only,
  #   GHSA-g6cj-pr64-35w5 / GHSA-jwv3-5hgf-82ww / GHSA-m2h6-j472-rp4c,
  #   verified unreachable 2026-08-17 (see headroom-requirements.lock).
  #   Drop with that pin.
  # - GHSA-xmj3-9gf7-h52w (setuptools 81.0.0, macOS and Windows locks:
  #   Wheel.install_as_egg writes an __init__.py stub at a path a wheel's
  #   namespace_packages.txt picks, Windows only): fix 84.1.0, but torch
  #   2.12.1 requires setuptools<82, so no lock resolves. Reached only by a
  #   legacy setup_requires egg fetch; nothing outside setuptools and pip
  #   calls install_as_egg, setuptools.wheel or fetch_build_egg, and the
  #   runtime installs --only-binary. Drop with the torch 2.13 bump (which
  #   lifts the cap to >=77.0.3), with PYSEC-2026-3447.
  # - GHSA-g5ff-637f-6q2m (litellm <1.95.0, every lock: an authenticated
  #   LiteLLM PROXY SERVER user reads local files by sending
  #   vertex_ai_credentials to /utils/transform_request). headroom uses
  #   litellm only as a library (cost_per_token, get_model_info,
  #   token_counter, acompletion); its one litellm.proxy reference is a
  #   usage example in integrations/asgi.py's docstring, so that server
  #   never runs. 1.95.0 has no macOS wheels, and 1.95.1 swaps the pure
  #   Python wheel for a 17 MB Rust native (its macOS arm64 wheel names it
  #   for cp310) plus price-map churn that feeds savings. Accepted by Garm
  #   2026-10-28. Drop with the locks' move to >=1.95; revisit when litellm
  #   ships a clean py3 wheel or headroom imports litellm.proxy.
  # - PYSEC-2026-4403/4405/4406 (orjson 3.11.9, every lock: loads() key
  #   hash collisions, loads() of a released memoryview, dumps() of nested
  #   arrays overflowing the buffer). No fixed orjson exists (every release
  #   through 3.13.0 is affected, disclosed 2026-12-10). headroom never calls
  #   orjson (cli/proxy.py only find_spec()s it); every loads/dumps call in
  #   the runtime is in litellm/proxy/* request handlers and proxy_server's
  #   stream serializer, a server headroom never starts; the loaded backend
  #   imports none of those modules, and fastapi.responses only refers to it
  #   for ORJSONResponse, which headroom does not use. Drop with the bump to
  #   the first fixed orjson.
  # - GHSA-237m-2qxv-ww7c (CVE-2026-89032, litellm 1.90.7, macOS and
  #   Windows locks: the semantic cache keys on a tenant scope the PROXY
  #   SERVER's virtual-key metadata never fills, so one tenant reads
  #   another's cached response). The code is Cache.get_cache_key in
  #   litellm/caching/caching.py, live only once litellm.cache is set;
  #   headroom never sets it, never imports litellm.caching, never passes
  #   caching=, and its one litellm.proxy reference is the asgi.py
  #   docstring (see GHSA-g5ff-637f-6q2m). The fix, 1.101.0, adds boto3 and
  #   botocore to the closure and is the cp310-abi3 native wheel with the
  #   price-map churn above. The Linux lock's 1.88.6 predates the bug.
  #   Drop with the locks' move to >=1.101.0.
  # - GHSA-p9cj-vqc4-6qf6 (CVE-2026-145808, transformers 5.12.1, every
  #   lock: `transformers serve` ignores its force_model pin in /load_model
  #   and /v1/audio/transcriptions). Those handlers live in
  #   transformers/cli/serving and run only under the `transformers serve`
  #   command, which nothing starts; no module outside transformers/cli
  #   imports them, and headroom uses only AutoModel/AutoTokenizer/
  #   AutoProcessor/AutoModelForSequenceClassification, with
  #   trust_remote_code=False. The fix, 5.25.0, adds `kernels` and needs
  #   huggingface-hub>=2.4 and tokenizers>=0.23.1, which move Kompress's
  #   model loading and tokenization. Drop with the transformers>=5.25 bump.
  # - GHSA-rr9w-vmjp-9cg9 (CVE-2026-137940, pillow 13.0.0, macOS and
  #   Windows locks: ImageMath's integer divide/modulo of INT32_MIN by -1
  #   raises SIGFPE, a crash, not a memory write). No fixed pillow is
  #   released (13.0.0 is the last affected; the fix is Pillow PR #10641).
  #   Nothing calls ImageMath: headroom's image/, tokenizers/base.py and
  #   tray/icon.py use Image and ImageDraw only, and no module in the venv
  #   imports PIL.ImageMath. Drop with the bump to the first fixed pillow.
  local py pa targets target status=0
  # The submodule: the repo's own packaging/ dir imports as an empty namespace package.
  if python3 -c 'import packaging.requirements' 2>/dev/null; then py=(python3); else py=(uvx --with packaging python); fi
  if command -v pip-audit >/dev/null; then pa=(pip-audit); else pa=(uvx pip-audit@2.10.1); fi
  targets=$(mktemp -d)
  "${py[@]}" scripts/hash-python-locks.py --export "$targets" || { rm -rf "$targets"; return 1; }
  for target in "$targets"/*.txt; do
    echo "== $(basename "$target" .txt)"
    "${pa[@]}" -r "$target" --disable-pip --progress-spinner off \
      --ignore-vuln PYSEC-2025-194 \
      --ignore-vuln PYSEC-2026-3447 \
      --ignore-vuln PYSEC-2026-3552 \
      --ignore-vuln PYSEC-2026-3553 \
      --ignore-vuln PYSEC-2026-3554 \
      --ignore-vuln GHSA-xmj3-9gf7-h52w \
      --ignore-vuln GHSA-g5ff-637f-6q2m \
      --ignore-vuln PYSEC-2026-4403 \
      --ignore-vuln PYSEC-2026-4405 \
      --ignore-vuln PYSEC-2026-4406 \
      --ignore-vuln GHSA-237m-2qxv-ww7c \
      --ignore-vuln GHSA-p9cj-vqc4-6qf6 \
      --ignore-vuln GHSA-rr9w-vmjp-9cg9 || status=1
  done
  rm -rf "$targets"
  return "$status"
}

status=0
[ $# -gt 0 ] || set -- rust npm python
for audit in "$@"; do
  case $audit in
    rust|npm|python) echo "=== $audit advisories"; "$audit" || status=1 ;;
    *) echo "usage: scripts/advisories.sh [rust|npm|python]..." >&2; exit 2 ;;
  esac
done
exit "$status"
