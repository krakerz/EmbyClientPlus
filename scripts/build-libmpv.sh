#!/usr/bin/env bash
# Builds a vapoursynth-enabled libmpv (plus a standalone mpv binary) into a
# private prefix inside the repo. Distro mpv builds (CachyOS included) ship
# without vapoursynth, which SVP needs. Nothing is installed outside the repo.
set -euo pipefail

MPV_VERSION="${MPV_VERSION:-v0.42.0}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
THIRD_PARTY="$REPO_ROOT/third_party"
SRC_DIR="$THIRD_PARTY/mpv-src"
BUILD_DIR="$THIRD_PARTY/mpv-build"
PREFIX="${MPV_PREFIX:-$THIRD_PARTY/mpv-prefix}"
SHIM_PC_DIR="$THIRD_PARTY/pkgconfig"

for tool in git meson ninja pkg-config; do
    command -v "$tool" >/dev/null || { echo "missing required tool: $tool" >&2; exit 1; }
done
mkdir -p "$THIRD_PARTY" "$SHIM_PC_DIR"

# Pip-era VapourSynth (R74+) ships its headers inside the Python package, a
# vapoursynth.pc with no Libs and a prefix that resolves to the wrong place,
# and no vapoursynth-script.pc at all — while mpv's meson (v0.41+) requires
# both .pc files. So locate the real headers/libraries and write our own pair
# of .pc files, shadowing the system ones for this build only.
vs_header="$(find /usr/include /usr/lib -name VSScript4.h -print -quit 2>/dev/null)"
[ -n "$vs_header" ] || { echo "VSScript4.h not found — is vapoursynth installed?" >&2; exit 1; }
vs_includedir="$(dirname "$vs_header")"
vs_libdir=""
for dir in /usr/lib /usr/lib64 /usr/local/lib; do
    if [ -e "$dir/libvapoursynth-script.so" ] && [ -e "$dir/libvapoursynth.so" ]; then
        vs_libdir="$dir"
        break
    fi
done
[ -n "$vs_libdir" ] || { echo "libvapoursynth{,-script}.so not found" >&2; exit 1; }
vs_version="$(pkg-config --modversion vapoursynth 2>/dev/null || echo 80)"

cat > "$SHIM_PC_DIR/vapoursynth.pc" <<EOF
libdir=$vs_libdir
includedir=$vs_includedir

Name: vapoursynth
Description: VapourSynth core (shim for mpv's build)
Version: $vs_version
Libs: -L\${libdir} -lvapoursynth
Cflags: -I\${includedir}
EOF
cat > "$SHIM_PC_DIR/vapoursynth-script.pc" <<EOF
libdir=$vs_libdir

Name: vapoursynth-script
Description: VapourSynth scripting library (shim for mpv's build)
Version: $vs_version
Requires: vapoursynth
Libs: -L\${libdir} -lvapoursynth-script
EOF
export PKG_CONFIG_PATH="$SHIM_PC_DIR${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"

if [ ! -d "$SRC_DIR/.git" ]; then
    git clone --depth 1 --branch "$MPV_VERSION" https://github.com/mpv-player/mpv.git "$SRC_DIR"
elif [ "$(git -C "$SRC_DIR" describe --tags --exact-match 2>/dev/null)" != "$MPV_VERSION" ]; then
    # An older checkout (a version bump): move the shallow clone to the new tag.
    git -C "$SRC_DIR" fetch --depth 1 origin tag "$MPV_VERSION"
    git -C "$SRC_DIR" checkout --detach "$MPV_VERSION"
fi

# Only what the app uses: features that drag in extra libraries (and, for
# mujs, an absolute library path) would make the bundled libmpv unportable.
meson_options=(
    --prefix="$PREFIX"
    --buildtype=release
    -Dlibmpv=true
    -Dcplayer=true
    -Dvapoursynth=enabled
    -Dvulkan=enabled
    -Dwayland=enabled
    -Degl=enabled
    -Degl-wayland=enabled
    -Dgl=enabled
    -Dplain-gl=enabled
    -Djavascript=disabled
    -Dlua=disabled
    -Dcdda=disabled
    -Ddvda=disabled
    -Ddvdnav=disabled
    -Dlibbluray=disabled
    -Dlibarchive=disabled
    -Dcaca=disabled
    -Dsixel=disabled
    -Djack=disabled
    -Dsndio=disabled
    -Drubberband=disabled
)
if [ -f "$BUILD_DIR/build.ninja" ]; then
    meson setup --reconfigure "$BUILD_DIR" "$SRC_DIR" "${meson_options[@]}"
else
    meson setup "$BUILD_DIR" "$SRC_DIR" "${meson_options[@]}"
fi

ninja -C "$BUILD_DIR"
ninja -C "$BUILD_DIR" install

# Captured first: piping into `grep -q` SIGPIPEs mpv, which pipefail treats as failure.
vf_list="$("$PREFIX/bin/mpv" --vf=help 2>/dev/null)"
if ! grep -q vapoursynth <<<"$vf_list"; then
    echo "build finished but the vapoursynth filter is missing" >&2
    exit 1
fi
echo "libmpv with vapoursynth installed to $PREFIX"

# At run time libmpv's libvsscript.so is our stand-in (packaging/vsshim,
# compiled by build.rs): it loads SVP's VapourSynth R73, which SVP's
# svpflow plugins need (API 3, dropped in R74+), or with the app's "System"
# preference the system's.
