#!/bin/sh
# ==============================================================================
# Draft VCS Universal Installer
# Usage: curl -fsSL https://draftmultiverse.org/install.sh | sh
# ==============================================================================
set -e

# Configuration
REPO="Pathomphong-i/draft"
VERSION="${DFT_VERSION:-latest}"
INSTALL_DIR="${DFT_INSTALL_DIR:-$HOME/.local/bin}"
VERIFY_CHECKSUM="${DFT_VERIFY_CHECKSUM:-0}"

# Formatting
BOLD='\033[1m'
CYAN='\033[0;36m'
VIOLET='\033[0;35m'
GREEN='\033[0;32m'
RED='\033[0;31m'
NC='\033[0m' # No Color

if [ ! -t 1 ]; then
    BOLD=""
    CYAN=""
    VIOLET=""
    GREEN=""
    RED=""
    NC=""
fi

validate_release_tag() {
    _tag="$1"
    case "$_tag" in
        ""|*" "*|*"	"*|*/*|*..*)
            return 1
            ;;
    esac
    if [ "$(printf '%s\n' "$_tag" | wc -l | tr -d '[:space:]')" != "1" ]; then
        return 1
    fi
    printf '%s\n' "$_tag" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$'
}

echo "${VIOLET}"
echo "    ____             ________ "
echo "   / __ \_________ _/ __/ /_ "
echo "  / / / / ___/ __ \`/ /_/ __/ "
echo " / /_/ / /  / /_/ / __/ /_   "
echo "/_____/_/   \__,_/_/  \__/   "
echo "                             "
echo "${CYAN}The Multiverse Version Control System for AI Agent Swarms${NC}"
echo "---------------------------------------------------------"

# 1. Detect Operating System and Architecture
OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
    Darwin)
        OS_TYPE="apple-darwin"
        ;;
    Linux)
        OS_TYPE="unknown-linux-gnu"
        ;;
    *)
        echo "${RED}Error: Unsupported operating system: $OS${NC}" >&2
        exit 1
        ;;
esac

case "$ARCH" in
    x86_64|amd64)
        ARCH_TYPE="x86_64"
        ;;
    arm64|aarch64)
        ARCH_TYPE="aarch64"
        ;;
    *)
        echo "${RED}Error: Unsupported processor architecture: $ARCH${NC}" >&2
        exit 1
        ;;
esac

TARGET="${ARCH_TYPE}-${OS_TYPE}"
echo "Platform detected: ${BOLD}${TARGET}${NC}"

# 2. Resolve and validate release tag & download URLs
if [ "$VERSION" = "latest" ]; then
    RELEASE_TAG="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" 2>/dev/null | grep '"tag_name":' | head -n 1 | sed -E 's/.*"([^"]+)".*/\1/' || echo "")"
    if [ -z "$RELEASE_TAG" ]; then
        RELEASE_TAG="v0.2.3"
    fi
else
    RELEASE_TAG="$VERSION"
fi

if ! validate_release_tag "$RELEASE_TAG"; then
    echo "${RED}Error: Invalid release tag '${RELEASE_TAG}'. Expected format vX.Y.Z (e.g. v0.2.3).${NC}" >&2
    exit 1
fi

TARBALL="dft-${TARGET}.tar.gz"
PRIMARY_BASE="https://github.com/${REPO}/releases/download/${RELEASE_TAG}"
FALLBACK_BASE="https://draftmultiverse.org/releases/${RELEASE_TAG}"
DOWNLOAD_URL="${PRIMARY_BASE}/${TARBALL}"
FALLBACK_URL="${FALLBACK_BASE}/${TARBALL}"

echo "Target release:    ${BOLD}${RELEASE_TAG}${NC}"
echo "Install path:      ${BOLD}${INSTALL_DIR}/dft${NC}"

# 3. Create destination directory
mkdir -p "$INSTALL_DIR"

# 4. Download, verify checksum, validate archive paths, and extract
TMP_DIR="$(mktemp -d 2>/dev/null || mktemp -d -t 'draft-install')"
TMP_BIN=""
cleanup() {
    rm -rf "$TMP_DIR"
    if [ -n "$TMP_BIN" ]; then
        rm -f "$TMP_BIN"
    fi
}
trap 'cleanup' EXIT
trap 'cleanup; exit 129' HUP
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM

echo "Downloading binary package..."
CHECKSUM_BASE=""
if curl -fsSL "$DOWNLOAD_URL" -o "$TMP_DIR/$TARBALL" 2>/dev/null; then
    CHECKSUM_BASE="$PRIMARY_BASE"
elif curl -fsSL "$FALLBACK_URL" -o "$TMP_DIR/$TARBALL" 2>/dev/null; then
    CHECKSUM_BASE="$FALLBACK_BASE"
else
    echo "${RED}Failed to download ${TARBALL} from release mirrors.${NC}" >&2
    echo "You can build directly from source via Cargo:" >&2
    echo "  cargo install --git https://github.com/${REPO}.git daft-cli" >&2
    exit 1
fi

# Verify SHA-256 checksum against SHA256SUMS (or per-tarball .sha256)
CHECKSUM_FILE="$TMP_DIR/SHA256SUMS"
CHECKSUM_DOWNLOADED=0
if curl -fsSL "${CHECKSUM_BASE}/SHA256SUMS" -o "$CHECKSUM_FILE" 2>/dev/null; then
    CHECKSUM_DOWNLOADED=1
elif curl -fsSL "${CHECKSUM_BASE}/${TARBALL}.sha256" -o "$CHECKSUM_FILE" 2>/dev/null; then
    CHECKSUM_DOWNLOADED=1
fi

if [ "$CHECKSUM_DOWNLOADED" = "1" ]; then
    EXPECTED_SHA="$(awk -v target="$TARBALL" '
        {
            file = $2
            sub(/^\*/, "", file)
            sub(/^\.\//, "", file)
            if (file == target) {
                print tolower($1)
                exit
            }
        }
    ' "$CHECKSUM_FILE")"

    if [ -z "$EXPECTED_SHA" ] || ! printf '%s\n' "$EXPECTED_SHA" | grep -Eq '^[0-9a-f]{64}$'; then
        echo "${RED}Error: Checksum file was downloaded, but no valid SHA-256 entry was found for ${TARBALL}.${NC}" >&2
        exit 1
    fi

    if command -v sha256sum >/dev/null 2>&1; then
        ACTUAL_SHA="$(sha256sum "$TMP_DIR/$TARBALL" | awk '{print tolower($1)}')"
    elif command -v shasum >/dev/null 2>&1; then
        ACTUAL_SHA="$(shasum -a 256 "$TMP_DIR/$TARBALL" | awk '{print tolower($1)}')"
    else
        echo "${RED}Error: Neither 'sha256sum' nor 'shasum' is available to verify package checksum.${NC}" >&2
        exit 1
    fi

    if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
        echo "${RED}Error: SHA-256 checksum mismatch for ${TARBALL}!${NC}" >&2
        echo "  Expected: ${EXPECTED_SHA}" >&2
        echo "  Actual:   ${ACTUAL_SHA}" >&2
        exit 1
    fi
    echo "${GREEN}✔ Checksum verified (${ACTUAL_SHA})${NC}"
else
    if [ "$VERIFY_CHECKSUM" = "1" ]; then
        echo "${RED}Error: SHA256SUMS is unavailable from release mirror and DFT_VERIFY_CHECKSUM=1 is set.${NC}" >&2
        exit 1
    fi
    echo "${RED}Warning:${NC} SHA256SUMS was not found on the release mirror; proceeding WITHOUT cryptographic checksum verification." >&2
    echo "         Set DFT_VERIFY_CHECKSUM=1 to fail closed when checksums are unavailable." >&2
fi

# Validate tarball contains no path traversal ('..') or absolute ('/') paths before extracting
echo "Validating package archive..."
TAR_ENTRIES="$(tar -tzf "$TMP_DIR/$TARBALL")"
if [ -z "$TAR_ENTRIES" ]; then
    echo "${RED}Error: Downloaded archive is empty or unreadable.${NC}" >&2
    exit 1
fi
if ! printf '%s\n' "$TAR_ENTRIES" | while IFS= read -r entry; do
    case "$entry" in
        /*|..|../*|*/..|*/../*)
            echo "${RED}Error: Unsafe path detected in archive: ${entry}${NC}" >&2
            exit 1
            ;;
    esac
done; then
    exit 1
fi

echo "Extracting binary..."
tar -xzf "$TMP_DIR/$TARBALL" -C "$TMP_DIR"

if [ -f "$TMP_DIR/dft" ] && [ ! -L "$TMP_DIR/dft" ]; then
    BIN_SRC="$TMP_DIR/dft"
elif [ -f "$TMP_DIR/target/release/dft" ] && [ ! -L "$TMP_DIR/target/release/dft" ]; then
    BIN_SRC="$TMP_DIR/target/release/dft"
else
    BIN_SRC="$(find "$TMP_DIR" -type f -name 'dft' | head -n 1)"
fi

if [ -z "$BIN_SRC" ] || [ ! -f "$BIN_SRC" ] || [ -L "$BIN_SRC" ]; then
    echo "${RED}Error: 'dft' binary not found in downloaded package.${NC}" >&2
    exit 1
fi

# Atomic install avoids ETXTBSY on Linux if an older 'dft' binary is currently executing
TMP_BIN="$INSTALL_DIR/.dft.tmp.$$"
cp "$BIN_SRC" "$TMP_BIN"
chmod 755 "$TMP_BIN"
mv -f "$TMP_BIN" "$INSTALL_DIR/dft"
TMP_BIN=""

# 5. Create symlinks for 'draft' and 'drf'
ln -sf "$INSTALL_DIR/dft" "$INSTALL_DIR/draft"
ln -sf "$INSTALL_DIR/dft" "$INSTALL_DIR/drf"

echo "${GREEN}✔ Draft successfully installed to ${INSTALL_DIR}/dft!${NC}"

# 6. Verify PATH
case ":$PATH:" in
    *":$INSTALL_DIR:"*)
        ;;
    *)
        echo ""
        echo "${BOLD}Notice:${NC} '${INSTALL_DIR}' is not in your current PATH."
        echo "Add it to your shell configuration to run 'dft' or 'draft' from anywhere:"
        echo ""
        if [ -n "${ZSH_VERSION:-}" ] || [ -f "$HOME/.zshrc" ]; then
            echo "  echo 'export PATH=\"${INSTALL_DIR}:\$PATH\"' >> ~/.zshrc && source ~/.zshrc"
        elif [ -n "${BASH_VERSION:-}" ] || [ -f "$HOME/.bashrc" ]; then
            echo "  echo 'export PATH=\"${INSTALL_DIR}:\$PATH\"' >> ~/.bashrc && source ~/.bashrc"
        elif [ -f "$HOME/.config/fish/config.fish" ]; then
            echo "  fish_add_path $INSTALL_DIR"
        else
            echo "  export PATH=\"$INSTALL_DIR:\$PATH\""
        fi
        echo ""
        ;;
esac

echo "Run ${BOLD}dft --help${NC} or launch the web multiverse with ${BOLD}dft ui${NC}."
