#!/usr/bin/env bash
# Build the demo wasm, run wasm-bindgen, patch the glue, stamp content-hash
# versions into the demo assets, and rebuild the docs. Deployment is opt-in.
#
#   tools/deploy.sh            # build + stamp + docs, no deploy
#   tools/deploy.sh --deploy   # build + stamp + docs, then deploy
#   tools/deploy.sh --no-build # stamp current assets, rebuild docs (docs-only)
#
# Version stamps are the first 10 hex digits of the asset's SHA-256, so a
# changed asset always gets a new URL and an unchanged one keeps its URL
# (repeat runs stay idempotent and produce no diff).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
demo_dir="$root/website/docs-demo"
wasm_built="$root/target/wasm32-unknown-unknown/release/demo_wasm.wasm"
bindgen_dir="$root/target/wasm-bindgen"

build=1
deploy=0
for arg in "$@"; do
  case "$arg" in
    --no-build) build=0 ;;
    --deploy) deploy=1 ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

if [ "$build" = 1 ]; then
  cargo build -p demo-wasm --target wasm32-unknown-unknown --release
  mkdir -p "$bindgen_dir"
  wasm-bindgen "$wasm_built" --target web --no-typescript \
    --out-dir "$bindgen_dir" --out-name demo_glue
  python3 "$root/tools/patch_demo_glue.py" "$bindgen_dir/demo_glue.js"
  cp "$bindgen_dir/demo_glue.js" "$demo_dir/demo_glue.js"
  cp "$bindgen_dir/demo_glue_bg.wasm" "$demo_dir/demo.wasm"
fi

hash_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"
  else shasum -a 256 "$1"; fi | cut -c1-10
}

# Rewrite `prefix?v=<old>` to the new hash, in place, only if it differs.
stamp() {
  local file=$1 prefix=$2 hash=$3
  python3 - "$file" "$prefix" "$hash" <<'PY'
import re, sys
path, prefix, new = sys.argv[1], sys.argv[2], sys.argv[3]
text = open(path).read()
pat = re.compile(re.escape(prefix) + r"\?v=[^\"']*")
current = pat.search(text)
if current is None:
    sys.exit(f"deploy: {path}: no {prefix}?v= stamp found")
if current.group(0) == f"{prefix}?v={new}":
    sys.exit(0)
open(path, "w").write(pat.sub(f"{prefix}?v={new}", text, count=1))
print(f"deploy: stamped {prefix}?v={new}")
PY
}

stamp "$demo_dir/demo.js" "demo.wasm" "$(hash_of "$demo_dir/demo.wasm")"
stamp "$demo_dir/demo.js" "demo_glue.js" "$(hash_of "$demo_dir/demo_glue.js")"
stamp "$demo_dir/index.html" "demo.js" "$(hash_of "$demo_dir/demo.js")"

# The docs pages carry the generated content; CI fails if they are stale, so
# regenerate before shipping rather than deploying an older copy.
python3 "$root/website/docs-src/build.py"

# Record the three transfer sizes without writing compressed copies into the
# published tree.
python3 - "$demo_dir" <<'PY'
import brotli, gzip, pathlib, sys
demo = pathlib.Path(sys.argv[1])
print("asset sizes (raw / gzip / brotli):")
for name in ("demo.wasm", "demo_glue.js"):
    data = (demo / name).read_bytes()
    print(f"  {name:16} {len(data):8d} {len(gzip.compress(data, 9)):8d} {len(brotli.compress(data)):8d}")
PY

if [ "$deploy" = 0 ]; then
  echo
  echo "Artifacts are ready in website/; pass --deploy to publish."
  exit 0
fi

cd "$root"
if command -v wrangler >/dev/null 2>&1; then
  wrangler pages deploy website --project-name myrust --branch main
else
  npx --yes wrangler pages deploy website --project-name myrust --branch main
fi

# The suite runs against the deployment by default. It needs the Mac, so it
# is a manual step rather than part of this script.
echo
echo "Deployed. Check the deployment with:"
echo "  website/docs-demo/tests/run.sh"
