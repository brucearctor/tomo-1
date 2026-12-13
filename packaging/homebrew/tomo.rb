class Tomo < Formula
  desc "Open Medical Imaging Lakehouse powered by Rust and Lance v2.2 (DICOMweb + DIMSE)"
  homepage "https://github.com/opentomo/tomo"
  version "0.17.0"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "cf09b836d9cb048673216bbae23d2863fcd54768b1f332e019b79b0ac7a38f01"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "8cb48ba9cdd64b408ccd9ba3990bdbaf2f10d5804f69889aef5e8ec45cadf5b9"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "0103ab93eaa9ffee51a6a1fca99e3fc98c7b64aa09d63a49fcc45cc5647ac5bf"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "bbfa1a31e1c86e779fa21283ef699befd502a2e9a6ff1c17e90e3e2e14ee0a4a"
    end
  end

  def install
    bin.install "tomo"
  end

  test do
    assert_match "tomo (dicom-lance)", shell_output("#{bin}/tomo --version")
  end
end
