class Tomo < Formula
  desc "Open Medical Imaging Lakehouse powered by Rust and Lance v2.2 (DICOMweb + DIMSE)"
  homepage "https://github.com/opentomo/tomo"
  version "0.23.0"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "c0501ddc2c009d8eea8d04f34af77406e07ff463f1c0b31c37388952c92d0123"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "59fd4bfdc7a0b007d49832b74ce3062075e4619169296ee988d156496f81d39f"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "4a70fbac2a41624f43097738469ecb79fb96a35a5004a4eba25f0a1741cf1e91"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "7627f1f6d1186e39963538a54a871a02fd2efa65853975e96026a27618bae0a2"
    end
  end

  def install
    bin.install "tomo"
  end

  test do
    assert_match "tomo (dicom-lance)", shell_output("#{bin}/tomo --version")
  end
end
