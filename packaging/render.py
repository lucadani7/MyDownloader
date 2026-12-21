#!/usr/bin/env python3
"""Writes the package-manager files for one release from its SHA256SUMS file.

    python3 packaging/render.py v0.1.0 dist/SHA256SUMS dist

Creates in the output folder:
  mydownloader.rb      Homebrew formula (command-line program)
  mydownloader-gui.rb  Homebrew cask (macOS app, not notarized)
  mydownloader.json    Scoop manifest (Windows: command line and app)

The release workflow runs this and attaches the files to the release; copy them into
your Homebrew tap (Formula/ and Casks/) and Scoop bucket.
"""
import json
import sys
from pathlib import Path

REPO = "lucadani7/MyDownloader"
DESC = "HTTP downloader with crawl depth and resume after interruption"
HOME = f"https://github.com/{REPO}"


def read_sums(path):
    table = {}
    for line in Path(path).read_text().splitlines():
        if line.strip():
            digest, name = line.split(None, 1)
            table[name.strip().lstrip("*")] = digest
    return table


def main():
    tag, sums_file, out = sys.argv[1], sys.argv[2], Path(sys.argv[3])
    version = tag.removeprefix("v")
    table = read_sums(sums_file)
    base = f"{HOME}/releases/download/{tag}"

    def archive(name):  # (url, sha256) of one release file
        if name not in table:
            sys.exit(f"{name} is not in {sums_file}")
        return f"{base}/{name}", table[name]

    def cli(target, ext="tar.gz"):
        return archive(f"mydownloader-{tag}-{target}.{ext}")

    def app(arch):
        return archive(f"MyDownloader-{tag}-macos-{arch}.app.zip")

    mac_arm, mac_x86, linux = cli("macos-arm64"), cli("macos-x86_64"), cli("linux-x86_64")
    formula = f'''class Mydownloader < Formula
  desc "{DESC}"
  homepage "{HOME}"
  version "{version}"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "{mac_arm[0]}"
      sha256 "{mac_arm[1]}"
    end
    on_intel do
      url "{mac_x86[0]}"
      sha256 "{mac_x86[1]}"
    end
  end

  on_linux do
    on_intel do
      url "{linux[0]}"
      sha256 "{linux[1]}"
    end
  end

  def install
    bin.install "mydownloader"
  end

  test do
    assert_match "mydownloader", shell_output("#{{bin}}/mydownloader --help")
  end
end
'''
    (out / "mydownloader.rb").write_text(formula)

    a_arm, a_x86 = app("arm64"), app("x86_64")
    cask = f'''cask "mydownloader-gui" do
  arch arm: "arm64", intel: "x86_64"

  version "{version}"
  sha256 arm:   "{a_arm[1]}",
         intel: "{a_x86[1]}"

  url "{HOME}/releases/download/v#{{version}}/MyDownloader-v#{{version}}-macos-#{{arch}}.app.zip"
  name "MyDownloader"
  desc "{DESC}"
  homepage "{HOME}"

  app "MyDownloader.app"

  caveats <<~EOS
    This app is not signed with an Apple Developer ID, so macOS blocks it the first time.
    Open System Settings > Privacy & Security and press "Open Anyway", or run:
      xattr -dr com.apple.quarantine /Applications/MyDownloader.app
  EOS
end
'''
    (out / "mydownloader-gui.rb").write_text(cask)

    win = cli("windows-x86_64", "zip")
    scoop = {
        "version": version,
        "description": DESC,
        "homepage": HOME,
        "license": "Apache-2.0",
        "architecture": {
            "64bit": {
                "url": win[0],
                "hash": win[1],
                "extract_dir": f"mydownloader-{tag}-windows-x86_64",
            }
        },
        "bin": ["mydownloader.exe"],
        "shortcuts": [["mydownloader-gui.exe", "MyDownloader"]],
    }
    (out / "mydownloader.json").write_text(json.dumps(scoop, indent=4) + "\n")
    print("wrote mydownloader.rb, mydownloader-gui.rb, mydownloader.json")


main()
