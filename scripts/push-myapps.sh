#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo_root"

usage() {
  cat <<'EOF'
Usage: ./scripts/push-myapps.sh [options]

Builds release jimu CLI binary (no notarization) and pushes it to myapps
using the workspace version from Cargo.toml.

Options:
  --notes TEXT     Override release notes (defaults to latest commit subject + SHA)
  --no-build       Reuse existing release binary instead of rebuilding
  --target TRIPLE  Optional Rust target triple (e.g. aarch64-apple-darwin)
  -h, --help       Show this help
EOF
}

notes=""
no_build=0
rust_target=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --notes)
      notes="${2:?Missing value for --notes}"
      shift 2
      ;;
    --no-build)
      no_build=1
      shift
      ;;
    --target)
      rust_target="${2:?Missing value for --target}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

version="$(
  python3 - <<'PY'
import pathlib, re, sys
text = pathlib.Path("Cargo.toml").read_text(encoding="utf-8")
m = re.search(r'(?ms)^\[workspace\.package\]\s*.*?^version\s*=\s*"([^"]+)"', text)
if not m:
    sys.exit("Could not find [workspace.package].version in Cargo.toml")
print(m.group(1))
PY
)"

short_sha="$(git rev-parse --short=7 HEAD)"
if [[ -z "$notes" ]]; then
  subject="$(git log -1 --pretty=%s)"
  notes="${subject} (${short_sha})"
fi

if [[ -n "$rust_target" ]]; then
  bin_path="target/${rust_target}/release/jimu"
  build_cmd=(cargo build --release -p jimu --target "$rust_target")
else
  bin_path="target/release/jimu"
  build_cmd=(cargo build --release -p jimu)
fi

if [[ "$no_build" -eq 0 ]]; then
  echo "==> Building jimu ${version} (${short_sha})..."
  JIMU_GIT_SHA="$short_sha" "${build_cmd[@]}"
fi

if [[ ! -x "$bin_path" ]]; then
  echo "Binary not found or not executable: ${bin_path}" >&2
  exit 1
fi

echo "==> Verifying binary version..."
"$bin_path" --version

echo "==> Pushing jimu ${version} to myapps..."
myapps push jimu "$bin_path" \
  --cli \
  --version "$version" \
  --notes "$notes" \
  --name "Jimu" \
  --desc "Lightweight agent runtime & TUI"
