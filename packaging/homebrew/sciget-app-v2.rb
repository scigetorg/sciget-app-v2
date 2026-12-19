# Homebrew Cask template for Sciget App v2 (org.sciget.desktop).
# Installs side-by-side alongside legacy Electron sciget-app during M4 public beta.
# IMPORTANT: Replace the SHA-256 placeholders below from the published `SHA256SUMS.txt`
# before publishing this cask to a Homebrew tap (never ship `:no_check` on a versioned URL).

cask "sciget-app-v2" do
  arch arm: "arm64", intel: "x64"

  version "0.1.0-alpha.1"
  sha256 arm:   "REPLACE_WITH_ARM64_DMG_SHA256_FROM_SHA256SUMS",
         intel: "REPLACE_WITH_X64_DMG_SHA256_FROM_SHA256SUMS"

  url "https://github.com/scigetorg/sciget-app-v2/releases/download/v#{version}/Sciget-#{version}-macos-#{arch}.dmg"
  name "Sciget"
  desc "Native Rust desktop launcher for Sciget and Neurodesktop"
  homepage "https://github.com/scigetorg/sciget-app-v2"

  depends_on macos: ">= :ventura"

  app "Sciget.app"

  zap trash: [
    "~/Library/Application Support/org.sciget.desktop",
    "~/Library/Preferences/org.sciget.desktop.plist",
  ]
end
