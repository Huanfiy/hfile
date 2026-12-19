#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
root=$PWD

# gtk-rs ships its FFI bindings. On Ubuntu without the -dev packages, use
# the installed runtime versions and SONAMEs for the three missing link probes.
if ! pkg-config --exists 'gtk4 >= 4.14'; then
    tmp=$(mktemp -d)
    trap 'rm -rf -- "$tmp"' EXIT
    runtime() {
        local pc=$1 pkg=$2 lib=$3 version so
        version=$(dpkg-query -W -f='${Version}' "$pkg")
        so=$(dpkg-query -L "$pkg" | grep -F "/lib$lib.so." | grep -E '\.so\.[0-9]+$')
        [[ -f "$so" ]] || { echo "Missing $pkg; install libgtk-4-dev" >&2; exit 1; }
        ln -s "$so" "$tmp/lib$lib.so"
        printf 'Name: %s\nDescription: %s\nVersion: %s\nLibs: -L%s -l%s\n' \
            "$pc" "$pkg" "${version%%[-+]*}" "$tmp" "$lib" >"$tmp/$pc.pc"
    }
    runtime gtk4 libgtk-4-1 gtk-4
    runtime graphene-gobject-1.0 libgraphene-1.0-0 graphene-1.0
    runtime gdk-pixbuf-2.0 libgdk-pixbuf-2.0-0 gdk_pixbuf-2.0
    export PKG_CONFIG_PATH="$tmp${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
fi
cargo build --release --locked
bin=$HOME/.local/bin/hfile
desktop=$HOME/.local/share/applications/hfile.desktop
install -Dm755 "${CARGO_TARGET_DIR:-target}/release/hfile" "$bin"
mkdir -p -- "${desktop%/*}"
printf '%s\n' '[Desktop Entry]' 'Type=Application' 'Name=hfile' \
    'Comment=Browse files and preview images and videos' 'Comment[zh_CN]=浏览文件并预览图片和视频' \
    'SingleMainWindow=false' "Exec=\"$bin\" %f" "Icon=$root/assets/hfile.svg" 'Terminal=false' \
    'Categories=System;FileTools;FileManager;' 'StartupWMClass=hfile' 'Actions=new-window;' \
    '' '[Desktop Action new-window]' 'Name=New Window' 'Name[zh_CN]=新建窗口' \
    "Exec=\"$bin\" --new-window" >"$desktop"
printf 'Installed %s and %s\n' "$bin" "$desktop"
