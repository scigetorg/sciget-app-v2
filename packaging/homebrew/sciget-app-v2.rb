# Homebrew Cask template for Sciget App v2 (org.sciget.desktop).
# Installs side-by-side alongside legacy Electron sciget-app during M4 public beta.
# SHA-256 digests are filled in from release SHA256SUMS.txt on tagged releases.

cask "sciget-app-v2" do
  arch arm: "arm64", intel: "x64"

  version "0.1.0-alpha.1"
  sha256 arm:   :no_check,
         intel: :no_check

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
