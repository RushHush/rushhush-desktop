#!/usr/bin/env bash
set -euo pipefail

# Build & package RushHush Desktop as a standard macOS `.app` bundle + `.dmg` disk image.
# Usage:
#   bash scripts/package-macos.sh [--skip-build] [--version 0.1.1] [--arch arm64]
#                                 [--out-dir dist] [--artifact-name rushhush-desktop-macos-arm64]
#                                 [--sign-identity "-"] [--no-dmg]

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TAURI_DIR="${ROOT_DIR}/src-tauri"
PLIST_TEMPLATE="${ROOT_DIR}/packaging/macos/Info.plist.template"
ICON_PNG="${TAURI_DIR}/icons/icon.png"

APP_NAME="RushHush"
SKIP_BUILD=false
CREATE_DMG=true
VERSION=""
ARCH="$(uname -m)"
OUT_DIR="${ROOT_DIR}/dist"
BIN_DIR="${TAURI_DIR}/target/release"
ARTIFACT_NAME=""
SIGN_IDENTITY="${MACOS_SIGN_IDENTITY:--}"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --skip-build)
            SKIP_BUILD=true
            shift
            ;;
        --no-dmg)
            CREATE_DMG=false
            shift
            ;;
        --version)
            VERSION="${2:-}"
            shift 2
            ;;
        --arch)
            ARCH="${2:-}"
            shift 2
            ;;
        --out-dir)
            OUT_DIR="${2:-}"
            shift 2
            ;;
        --bin-dir)
            BIN_DIR="${2:-}"
            shift 2
            ;;
        --artifact-name)
            ARTIFACT_NAME="${2:-}"
            shift 2
            ;;
        --sign-identity)
            SIGN_IDENTITY="${2:-}"
            shift 2
            ;;
        -h|--help)
            sed -n '3,10p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "Error: scripts/package-macos.sh must run on macOS." >&2
    exit 1
fi

case "${ARCH}" in
    aarch64|arm64) ARCH="arm64" ;;
    x86_64|amd64)  ARCH="x86_64" ;;
esac

if [[ -z "${VERSION}" ]]; then
    VERSION="$(awk -F'"' '/^version[[:space:]]*=/{print $2; exit}' "${TAURI_DIR}/Cargo.toml")"
fi
VERSION="${VERSION#v}"
if [[ -z "${VERSION}" ]]; then
    VERSION="0.1.0"
fi

if [[ -z "${ARTIFACT_NAME}" ]]; then
    ARTIFACT_NAME="rushhush-desktop-macos-${ARCH}"
fi

# Make OUT_DIR absolute when a relative path is passed
if [[ "${OUT_DIR}" != /* ]]; then
    OUT_DIR="${ROOT_DIR}/${OUT_DIR}"
fi

if [[ "${SKIP_BUILD}" != true ]]; then
    echo "==> Building Rust release binaries..."
    (cd "${TAURI_DIR}" && cargo build --release)
fi

MAIN_BIN="${BIN_DIR}/rushhush-desktop"
PLUGIN_BIN="${BIN_DIR}/rushhush-plugin-easytier"
PLUGIN_MANIFEST="${TAURI_DIR}/plugins/rushhush.easytier/manifest.json"

for req in "${MAIN_BIN}" "${PLUGIN_BIN}" "${PLUGIN_MANIFEST}" "${PLIST_TEMPLATE}" "${ICON_PNG}"; do
    if [[ ! -f "${req}" ]]; then
        echo "Error: required file not found: ${req}" >&2
        exit 1
    fi
done

WORK_TMP="$(mktemp -d "${TMPDIR:-/tmp}/rushhush-macos-pkg.XXXXXX")"
trap 'rm -rf "${WORK_TMP}"' EXIT

mkdir -p "${OUT_DIR}"
APP_BUNDLE="${OUT_DIR}/${APP_NAME}.app"
rm -rf "${APP_BUNDLE}"

echo "==> Generating AppIcon.icns from ${ICON_PNG}..."
ICONSET_DIR="${WORK_TMP}/AppIcon.iconset"
mkdir -p "${ICONSET_DIR}"

make_icon() {
    local size="$1"
    local name="$2"
    sips -s format png -z "${size}" "${size}" "${ICON_PNG}" --out "${ICONSET_DIR}/${name}" >/dev/null
}

make_icon 16   "icon_16x16.png"
make_icon 32   "icon_16x16@2x.png"
make_icon 32   "icon_32x32.png"
make_icon 64   "icon_32x32@2x.png"
make_icon 128  "icon_128x128.png"
make_icon 256  "icon_128x128@2x.png"
make_icon 256  "icon_256x256.png"
make_icon 512  "icon_256x256@2x.png"
make_icon 512  "icon_512x512.png"
make_icon 1024 "icon_512x512@2x.png"

ICNS_PATH="${WORK_TMP}/AppIcon.icns"
iconutil -c icns "${ICONSET_DIR}" -o "${ICNS_PATH}"

echo "==> Assembling ${APP_BUNDLE} (version ${VERSION}, arch ${ARCH})..."
mkdir -p "${APP_BUNDLE}/Contents/MacOS"
mkdir -p "${APP_BUNDLE}/Contents/Resources/plugins/rushhush.easytier"

cp "${MAIN_BIN}" "${APP_BUNDLE}/Contents/MacOS/rushhush-desktop"
chmod +x "${APP_BUNDLE}/Contents/MacOS/rushhush-desktop"

# Place helper Mach-O executable in Contents/MacOS for Apple strict codesign compatibility,
# while keeping manifest.json under Contents/Resources/plugins/rushhush.easytier/.
cp "${PLUGIN_BIN}" "${APP_BUNDLE}/Contents/MacOS/rushhush-plugin-easytier"
chmod +x "${APP_BUNDLE}/Contents/MacOS/rushhush-plugin-easytier"

cp "${PLUGIN_MANIFEST}" "${APP_BUNDLE}/Contents/Resources/plugins/rushhush.easytier/manifest.json"
cp "${ICNS_PATH}" "${APP_BUNDLE}/Contents/Resources/AppIcon.icns"

# Optional: include bundled easytier-core binary if present in src-tauri/binaries/
for sidecar_candidate in \
    "${TAURI_DIR}/binaries/easytier-core-aarch64-apple-darwin" \
    "${TAURI_DIR}/binaries/easytier-core-x86_64-apple-darwin" \
    "${TAURI_DIR}/binaries/easytier-core"; do
    if [[ -f "${sidecar_candidate}" ]]; then
        cp "${sidecar_candidate}" "${APP_BUNDLE}/Contents/MacOS/$(basename "${sidecar_candidate}")"
        chmod +x "${APP_BUNDLE}/Contents/MacOS/$(basename "${sidecar_candidate}")"
    fi
done

# Render Info.plist and validate XML structure
sed "s/__VERSION__/${VERSION}/g" "${PLIST_TEMPLATE}" > "${APP_BUNDLE}/Contents/Info.plist"
plutil -lint "${APP_BUNDLE}/Contents/Info.plist"

# Strip extended attributes that could invalidate code signatures
xattr -cr "${APP_BUNDLE}" 2>/dev/null || true

echo "==> Signing ${APP_BUNDLE} (identity: ${SIGN_IDENTITY})..."
SIGN_OPTS=(--force --sign "${SIGN_IDENTITY}")
if [[ "${SIGN_IDENTITY}" != "-" ]]; then
    SIGN_OPTS+=(--options runtime --timestamp)
fi

# Sign nested executables first (inside-out signing)
for helper in "${APP_BUNDLE}/Contents/MacOS/"*; do
    if [[ "$(basename "${helper}")" != "rushhush-desktop" && -f "${helper}" ]]; then
        codesign "${SIGN_OPTS[@]}" "${helper}"
    fi
done
codesign "${SIGN_OPTS[@]}" "${APP_BUNDLE}"

echo "==> Verifying code signature..."
codesign --verify --deep --strict --verbose=2 "${APP_BUNDLE}"

if [[ "${CREATE_DMG}" == true ]]; then
    DMG_PATH="${OUT_DIR}/${ARTIFACT_NAME}.dmg"
    DMG_STAGE="${WORK_TMP}/dmg-stage"
    mkdir -p "${DMG_STAGE}"
    cp -R "${APP_BUNDLE}" "${DMG_STAGE}/"
    ln -s /Applications "${DMG_STAGE}/Applications"

    rm -f "${DMG_PATH}"
    echo "==> Creating DMG image at ${DMG_PATH}..."
    hdiutil create \
        -volname "${APP_NAME}" \
        -srcfolder "${DMG_STAGE}" \
        -ov \
        -format UDZO \
        "${DMG_PATH}"

    echo "==> Verifying DMG..."
    hdiutil verify "${DMG_PATH}"
    echo "==> Done: ${DMG_PATH}"
else
    echo "==> Done: ${APP_BUNDLE}"
fi
