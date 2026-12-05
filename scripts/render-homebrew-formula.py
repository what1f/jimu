#!/usr/bin/env python3
"""Render Homebrew Formula/jimu.rb from a release version and SHA256SUMS.txt."""

import argparse
import pathlib
import sys


TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
)


def parse_checksums(path: pathlib.Path) -> dict[str, str]:
    sums: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) >= 2:
            digest, filename = parts[0], parts[-1].lstrip("*")
            sums[filename] = digest
    return sums


def render_formula(repo: str, version: str, sums: dict[str, str]) -> str:
    tag = f"v{version}"
    base_url = f"https://github.com/{repo}/releases/download/{tag}"

    missing = []
    files: dict[str, tuple[str, str]] = {}
    for target in TARGETS:
        filename = f"jimu-{tag}-{target}.tar.gz"
        digest = sums.get(filename)
        if not digest:
            missing.append(filename)
        else:
            files[target] = (f"{base_url}/{filename}", digest)

    if missing:
        sys.exit(f"Missing checksums for: {', '.join(missing)}")

    mac_arm_url, mac_arm_sha = files["aarch64-apple-darwin"]
    mac_x64_url, mac_x64_sha = files["x86_64-apple-darwin"]
    lin_arm_url, lin_arm_sha = files["aarch64-unknown-linux-gnu"]
    lin_x64_url, lin_x64_sha = files["x86_64-unknown-linux-gnu"]

    return f'''class Jimu < Formula
  desc "Lightweight agent runtime & TUI"
  homepage "https://github.com/{repo}"
  version "{version}"
  license "Apache-2.0"

  on_macos do
    if Hardware::CPU.arm?
      url "{mac_arm_url}"
      sha256 "{mac_arm_sha}"
    else
      url "{mac_x64_url}"
      sha256 "{mac_x64_sha}"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "{lin_arm_url}"
      sha256 "{lin_arm_sha}"
    else
      url "{lin_x64_url}"
      sha256 "{lin_x64_sha}"
    end
  end

  def install
    bin.install "jimu"
  end

  test do
    assert_match "jimu {version}", shell_output("#{{bin}}/jimu --version")
  end
end
'''


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", default="what1f/jimu", help="GitHub owner/repo hosting release assets")
    parser.add_argument("--version", required=True, help="Release SemVer without leading v")
    parser.add_argument("--checksums", required=True, type=pathlib.Path, help="Path to SHA256SUMS.txt")
    parser.add_argument("--output", required=True, type=pathlib.Path, help="Output Formula/jimu.rb path")
    args = parser.parse_args()

    sums = parse_checksums(args.checksums)
    formula = render_formula(args.repo, args.version.lstrip("v"), sums)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(formula, encoding="utf-8")


if __name__ == "__main__":
    main()
