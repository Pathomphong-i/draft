class Dft < Formula
  desc "Draft — The Multiverse Version Control System for AI Agent Swarms"
  homepage "https://pathomphong-i.github.io/draft"
  version "0.2.3"
  license "GPL-2.0-only"

  # NOTE: No release tarballs or SHA256SUMS are vendored in this repository.
  # Before publishing this formula to a Homebrew tap, populate every target's
  # `sha256` directive below from the official release `SHA256SUMS` artifact.
  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/Pathomphong-i/draft/releases/download/v0.2.3/dft-aarch64-apple-darwin.tar.gz"
      # TODO: fill sha256 from release SHA256SUMS before publishing
      # sha256 "<SHA256_FOR_dft-aarch64-apple-darwin.tar.gz>"
    else
      url "https://github.com/Pathomphong-i/draft/releases/download/v0.2.3/dft-x86_64-apple-darwin.tar.gz"
      # TODO: fill sha256 from release SHA256SUMS before publishing
      # sha256 "<SHA256_FOR_dft-x86_64-apple-darwin.tar.gz>"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/Pathomphong-i/draft/releases/download/v0.2.3/dft-aarch64-unknown-linux-gnu.tar.gz"
      # TODO: fill sha256 from release SHA256SUMS before publishing
      # sha256 "<SHA256_FOR_dft-aarch64-unknown-linux-gnu.tar.gz>"
    else
      url "https://github.com/Pathomphong-i/draft/releases/download/v0.2.3/dft-x86_64-unknown-linux-gnu.tar.gz"
      # TODO: fill sha256 from release SHA256SUMS before publishing
      # sha256 "<SHA256_FOR_dft-x86_64-unknown-linux-gnu.tar.gz>"
    end
  end

  def install
    bin.install "dft"
    bin.install_symlink "dft" => "draft"
    bin.install_symlink "dft" => "drf"
  end

  test do
    assert_match(/draft 0\.2\.3/i, shell_output("#{bin}/dft --version"))
    assert_match(/draft 0\.2\.3/i, shell_output("#{bin}/draft --version"))
  end
end
