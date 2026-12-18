class Tomo < Formula
  desc "Open Medical Imaging Lakehouse powered by Rust and Lance v2.2 (DICOMweb + DIMSE)"
  homepage "https://github.com/opentomo/tomo"
  version "0.19.0"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "c9a54654be4139b0628095b8d17215cc719a070f3e6c606f04f1306f38ec343f"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "4b46fcb33b8f068546803929eefa7b3c9c3a06a48ba7c2e924c04e7f5a3fbdbf"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "d9a938521ac80863a03b9de9ddc30edebe2b038e564a0c0293452ca9fc309e99"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "7c3dc01efa4e282a2974f338403a7d1da95c0f713aa91518270f702cc46fa904"
    end
  end

  def install
    bin.install "tomo"
  end

  test do
    assert_match "tomo (dicom-lance)", shell_output("#{bin}/tomo --version")
  end
end
