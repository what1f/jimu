#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo_root"

usage() {
  cat <<'EOF'
Usage: ./scripts/release.sh <version|patch|minor|major> [options]

Single-source workspace release helper:
  1. Bumps [workspace.package].version in Cargo.toml
  2. Refreshes workspace crate versions in Cargo.lock
  3. Runs repository verification gates (fmt, no #[cfg(test)], clippy)
  4. Creates local commit "release: vX.Y.Z" and annotated tag "vX.Y.Z"
     (never pushes automatically)

Options:
  --dry-run     Print planned version and steps without modifying files or git
  --no-tag      Update files and commit, but skip creating git tag
  --no-checks   Skip cargo fmt / clippy verification gates
  -h, --help    Show this help
EOF
}

if [[ $# -eq 0 ]]; then
  usage
  exit 1
fi

target_arg=""
dry_run=0
no_tag=0
no_checks=0

for arg in "$@"; do
  case "$arg" in
    --dry-run) dry_run=1 ;;
    --no-tag) no_tag=1 ;;
    --no-checks) no_checks=1 ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      echo "Unknown option: $arg" >&2
      usage >&2
      exit 1
      ;;
    *)
      if [[ -n "$target_arg" ]]; then
        echo "Unexpected extra argument: $arg" >&2
        exit 1
      fi
      target_arg="$arg"
      ;;
  esac
done

if [[ -z "$target_arg" ]]; then
  echo "Missing version argument (<version|patch|minor|major>)." >&2
  exit 1
fi

current_version="$(
  python3 - <<'PY'
import pathlib, re, sys
text = pathlib.Path("Cargo.toml").read_text(encoding="utf-8")
m = re.search(r'(?ms)^\[workspace\.package\]\s*.*?^version\s*=\s*"([^"]+)"', text)
if not m:
    sys.exit("Could not find [workspace.package].version in Cargo.toml")
print(m.group(1))
PY
)"

next_version="$(
  python3 - "$current_version" "$target_arg" <<'PY'
import re, sys
cur, arg = sys.argv[1], sys.argv[2]
semver_re = re.compile(r"^(\d+)\.(\d+)\.(\d+)(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$")

if arg in ("patch", "minor", "major"):
    m = semver_re.match(cur)
    if not m:
        sys.exit(f"Current version '{cur}' is not valid SemVer")
    major, minor, patch = int(m.group(1)), int(m.group(2)), int(m.group(3))
    if arg == "major":
        print(f"{major + 1}.0.0")
    elif arg == "minor":
        print(f"{major}.{minor + 1}.0")
    else:
        print(f"{major}.{minor}.{patch + 1}")
else:
    ver = arg[1:] if arg.startswith("v") else arg
    if not semver_re.match(ver):
        sys.exit(f"Target version '{arg}' is not valid SemVer (expected e.g. 0.2.0 or 0.2.0-rc.1)")
    print(ver)
PY
)"

tag="v${next_version}"

if [[ "$next_version" == "$current_version" ]]; then
  echo "Target version (${next_version}) is identical to current version." >&2
  exit 1
fi

if git rev-parse -q --verify "refs/tags/${tag}" >/dev/null; then
  echo "Git tag ${tag} already exists." >&2
  exit 1
fi

echo "Release plan: ${current_version} -> ${next_version} (tag: ${tag})"

if [[ "$dry_run" -eq 1 ]]; then
  echo "[dry-run] Would update Cargo.toml and Cargo.lock, run checks, commit, and tag ${tag}."
  exit 0
fi

if [[ -n "$(git status --porcelain)" ]]; then
  echo "Working tree is not clean. Commit or stash existing changes before running release.sh." >&2
  exit 1
fi

python3 - "$next_version" <<'PY'
import pathlib, re, sys
new_ver = sys.argv[1]
path = pathlib.Path("Cargo.toml")
text = path.read_text(encoding="utf-8")
pattern = re.compile(r'(?ms)(^\[workspace\.package\]\s*.*?^version\s*=\s*")([^"]+)(")')
updated, count = pattern.subn(rf"\g<1>{new_ver}\g<3>", text, count=1)
if count != 1:
    sys.exit("Failed to update [workspace.package].version in Cargo.toml")
path.write_text(updated, encoding="utf-8")
PY

echo "==> Updating Cargo.lock workspace versions..."
cargo update --workspace --offline >/dev/null 2>&1 || cargo update --workspace

if [[ "$no_checks" -eq 0 ]]; then
  echo "==> Checking formatting..."
  cargo fmt --all --check

  echo "==> Checking #[cfg(test)] gate..."
  if rg -n '#\[cfg\(test\)\]' crates/*/src apps/*/src; then
    echo "Found forbidden #[cfg(test)] inside src/." >&2
    exit 1
  fi

  echo "==> Running clippy..."
  cargo clippy --workspace --all-targets --all-features -- -D warnings
fi

echo "==> Committing release ${tag}..."
git commit -m "release: ${tag}" -- Cargo.toml Cargo.lock

if [[ "$no_tag" -eq 0 ]]; then
  echo "==> Creating annotated tag ${tag}..."
  git tag -a "${tag}" -m "Jimu ${tag}"
fi

cat <<EOF

Done! Local release ${tag} is ready.
Next steps:
  1. Push commit & tag to trigger GitHub Release + Homebrew Tap update:
       git push origin main ${tag}
  2. (Optional) Build and push local binary to myapps:
       ./scripts/push-myapps.sh
EOF
