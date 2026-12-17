#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
OS="$(uname -s)"
CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export CARGO_HOME
export PATH="$CARGO_HOME/bin:$PATH"

have_ffmpeg() { command -v ffmpeg >/dev/null 2>&1 && command -v ffprobe >/dev/null 2>&1; }
have_build_tools() {
  if [[ "$OS" == "Darwin" ]]; then
    xcode-select -p >/dev/null 2>&1
  else
    command -v cc >/dev/null 2>&1 && (command -v make >/dev/null 2>&1 || command -v ninja >/dev/null 2>&1)
  fi
}

if ! have_build_tools || ! command -v curl >/dev/null 2>&1; then
  case "$OS" in
    Linux)
      if command -v apt-get >/dev/null 2>&1; then
        sudo apt-get update
        packages=()
        have_build_tools || packages+=(build-essential pkg-config)
        command -v curl >/dev/null 2>&1 || packages+=(curl)
        ((${#packages[@]} == 0)) || sudo apt-get install -y "${packages[@]}"
      elif command -v dnf >/dev/null 2>&1; then
        packages=()
        have_build_tools || packages+=(gcc gcc-c++ make pkgconf-pkg-config)
        command -v curl >/dev/null 2>&1 || packages+=(curl)
        ((${#packages[@]} == 0)) || sudo dnf install -y "${packages[@]}"
      elif command -v pacman >/dev/null 2>&1; then
        packages=()
        have_build_tools || packages+=(base-devel pkgconf)
        command -v curl >/dev/null 2>&1 || packages+=(curl)
        ((${#packages[@]} == 0)) || sudo pacman -S --needed --noconfirm "${packages[@]}"
      else
        echo "Install a C linker, make, pkg-config, and curl with your distribution's package manager, then rerun." >&2
        exit 1
      fi
      ;;
    Darwin)
      if ! have_build_tools; then
        echo "Requesting Apple's Xcode Command Line Tools. Complete the dialog, then rerun this script." >&2
        xcode-select --install || true
        exit 1
      fi
      ;;
  esac
fi

if ! have_ffmpeg; then
  case "$OS" in
    Linux)
      if command -v apt-get >/dev/null 2>&1; then
        sudo apt-get update
        sudo apt-get install -y ffmpeg
      elif command -v dnf >/dev/null 2>&1; then
        sudo dnf install -y ffmpeg-free
      elif command -v pacman >/dev/null 2>&1; then
        sudo pacman -S --needed --noconfirm ffmpeg
      else
        echo "Install FFmpeg (including ffprobe) with your distribution's package manager, then rerun." >&2
        exit 1
      fi
      ;;
    Darwin)
      if ! command -v brew >/dev/null 2>&1; then
        echo "FFmpeg is missing. Install Homebrew, then run: brew install ffmpeg" >&2
        exit 1
      fi
      brew install ffmpeg
      ;;
  esac
fi

use_stable_rustup=0
if ! command -v cargo >/dev/null 2>&1; then
  use_stable_rustup=1
  if ! command -v rustup >/dev/null 2>&1; then
    echo "Installing Rustup using the official installer. Review its prompts before continuing."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
    if [[ -f "$CARGO_HOME/env" ]]; then
      # shellcheck disable=SC1090
      source "$CARGO_HOME/env"
    fi
  fi
elif ! cargo --version >/dev/null 2>&1; then
  if command -v rustup >/dev/null 2>&1; then
    use_stable_rustup=1
  else
    echo "Cargo is present but unusable and is not managed by Rustup. Install a working stable Rust toolchain, then rerun." >&2
    exit 1
  fi
fi

if ((use_stable_rustup)); then
  if ! command -v rustup >/dev/null 2>&1; then
    echo "Rustup is unavailable. Add $CARGO_HOME/bin to PATH and rerun." >&2
    exit 1
  fi
  if ! rustup toolchain list | grep -q '^stable-'; then
    rustup toolchain install stable --profile minimal
  fi
fi
if ! have_ffmpeg; then
  echo "FFmpeg and ffprobe must both be available on PATH after installation; refresh your shell and rerun." >&2
  exit 1
fi

if ((use_stable_rustup)); then
  rustup run stable cargo install --locked --path "$SCRIPT_DIR"
else
  cargo install --locked --path "$SCRIPT_DIR"
fi
install_root="${CARGO_INSTALL_ROOT:-$CARGO_HOME}"
printf '\nInstalled vid2ascii. Try: vid2ascii --help\n'
printf 'Convert a video: vid2ascii path/to/video.mp4 --output result.html\n'
printf 'Rebuild from this checkout: vid2ascii build\n'
printf 'If the command is not found, run it directly: "%s/bin/vid2ascii" --help\n' "$install_root"
printf 'If you are outside this checkout, run `vid2ascii build` from the repository directory.\n'
