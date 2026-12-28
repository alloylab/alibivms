#!/bin/bash
# Builds dist/alibivms-<version>-macos-<arch>.dmg for this Mac's architecture, bundling GTK4,
# libadwaita, GStreamer and ffmpeg. Run from the repository root. The app needs at least the
# macOS version it was built on (the package managers' binaries do).
#
# Apple silicon takes the libraries from Homebrew. Intel takes them from MacPorts (installed
# in /opt/local, with sudo rights to add ports), because Homebrew stopped providing Intel
# binaries in September 2026 and compiling its whole dependency tree takes over six hours.
#
# Signs ad hoc unless MACOS_SIGN_IDENTITY names a Developer ID Application certificate in the
# keychain; notarizing is a separate step (see the release workflow).
set -euo pipefail

if [ "$(uname -m)" = x86_64 ]; then
    prefix=/opt/local
    export PATH="$prefix/bin:$prefix/sbin:$PATH" PKG_CONFIG="$prefix/bin/pkg-config"
    # MacPorts defaults GTK and GStreamer to X11. The native backend, and with it the
    # applemedia plugin, needs +quartz -x11 on every port that has the choice; those ports
    # then compile from source, as only default variants have binaries.
    variants="$prefix/etc/macports/variants.conf"
    grep -qxF -- '+quartz -x11' "$variants" || echo '+quartz -x11' | sudo tee -a "$variants" > /dev/null
    sudo port -N install pkgconfig gtk4 libadwaita adwaita-icon-theme librsvg dylibbundler \
        gstreamer1 gstreamer1-gst-plugins-base gstreamer1-gst-plugins-good \
        gstreamer1-gst-plugins-bad gstreamer1-gst-libav
    # gst-libav links ffmpeg8, whose programs carry a suffix; ship those rather than a second ffmpeg.
    ffmpeg="$prefix/libexec/ffmpeg8/bin/ffmpeg8"
    ffprobe="$prefix/libexec/ffmpeg8/bin/ffprobe8"
    libdirs=(-s "$prefix/lib" -s "$prefix/libexec/ffmpeg8/lib")
else
    brew install --quiet gtk4 libadwaita gstreamer ffmpeg adwaita-icon-theme librsvg dylibbundler
    prefix="$(brew --prefix)"
    ffmpeg="$prefix/bin/ffmpeg"
    ffprobe="$prefix/bin/ffprobe"
    libdirs=(-s "$prefix/lib")
fi

VERSION="${VERSION:-$(cargo metadata --no-deps --format-version 1 | sed -n 's/.*"name":"alibivms","version":"\([^"]*\)".*/\1/p')}"
ARCH="$(uname -m)"; [ "$ARCH" = x86_64 ] && ARCH=x64
IDENTITY="${MACOS_SIGN_IDENTITY:--}"
work=target/macos
app="$work/Alibi VMS.app"
res="$app/Contents/Resources"
rm -rf "$work"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Frameworks" "$res/lib/gstreamer-1.0" "$res/share/glib-2.0/schemas" "$res/share/icons" "$res/etc" dist

cargo build --release --locked -p alibivms
cp target/release/alibivms "$app/Contents/MacOS/"
cp "$ffmpeg" "$app/Contents/MacOS/ffmpeg"
cp "$ffprobe" "$app/Contents/MacOS/ffprobe"
chmod u+w "$app/Contents/MacOS/"*

sed -e 's/#.*//' -e '/^[[:space:]]*$/d' packaging/gst-plugins.txt | while read -r line; do
    case "$line" in
        macos:*) name="${line#macos:}" ;;
        *:*) continue ;;
        *) name="$line" ;;
    esac
    src="$prefix/lib/gstreamer-1.0/libgst$name.dylib"
    if [ -f "$src" ]; then cp "$src" "$res/lib/gstreamer-1.0/"; else echo "warning: no GStreamer plugin $name"; fi
done

cp "$prefix/share/glib-2.0/schemas/gschemas.compiled" "$res/share/glib-2.0/schemas/"
# -L: Homebrew's share/ is symlinks into the Cellar, which would dangle inside the app.
cp -RL "$prefix/share/icons/Adwaita" "$prefix/share/icons/hicolor" "$res/share/icons/"
cp -RL "$prefix/etc/fonts" "$res/etc/"

# Pixbuf loaders, with a cache whose paths bundle.rs fills in at start-up.
pixbuf=lib/gdk-pixbuf-2.0/2.10.0
if [ -d "$prefix/$pixbuf/loaders" ]; then
    mkdir -p "$res/$pixbuf"
    cp -RL "$prefix/$pixbuf/loaders" "$res/$pixbuf/"
    loaders="$(cd "$res/$pixbuf/loaders" && pwd)"
    gdk-pixbuf-query-loaders "$loaders"/* | sed "s#$loaders#@LOADERS@#g" > "$res/$pixbuf/loaders.cache"
fi
chmod -R u+w "$res"

# Copy every Homebrew or MacPorts dylib the binaries, plugins and loaders use into Frameworks and point
# them there. Everything is loaded into the main process, so @executable_path is MacOS/.
#
# Install names use @rpath rather than @executable_path/../Frameworks/. MacPorts' librsvg is
# linked without -headerpad_max_install_names, and install_name_tool cannot grow a load
# command: /opt/local/lib/libxml2.16.dylib is 29 bytes, the Frameworks form is 47. @rpath/
# names are shorter than the MacPorts paths, so the rewrite fits. The executables below
# carry the Frameworks rpath that dyld needs to resolve those names.
targets=()
while IFS= read -r f; do targets+=(-x "$f"); done < <(find "$app/Contents/MacOS" "$res/lib" -type f \( -perm -u+x -o -name '*.dylib' -o -name '*.so' \))
dylibbundler -cd -of -b "${targets[@]}" -d "$app/Contents/Frameworks" -p @rpath/ "${libdirs[@]}"

frameworks_rpath='@executable_path/../Frameworks'
# dylibbundler rewrites LC_RPATH entries to the install prefix. @rpath/ is not a directory;
# drop it and let the executable rpath resolve the @rpath install names.
while IFS= read -r f; do
    file "$f" | grep -q 'Mach-O' || continue
    if otool -l "$f" 2>/dev/null | grep -q 'path @rpath/ ('; then
        install_name_tool -delete_rpath '@rpath/' "$f"
    fi
done < <(find "$app/Contents" -type f \( -name '*.dylib' -o -name '*.so' -o -perm -u+x \))
for exe in "$app/Contents/MacOS/alibivms" "$app/Contents/MacOS/ffmpeg" "$app/Contents/MacOS/ffprobe"; do
    if ! otool -l "$exe" | grep -q "path ${frameworks_rpath} ("; then
        install_name_tool -add_rpath "$frameworks_rpath" "$exe"
    fi
done

min_macos="$(sw_vers -productVersion | cut -d. -f1).0"
sed -e "s/@VERSION@/$VERSION/g" -e "s/@MIN_MACOS@/$min_macos/g" packaging/macos/Info.plist > "$app/Contents/Info.plist"

iconset="$work/alibivms.iconset"
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
    rsvg-convert -w $size -h $size crates/alibivms/data/io.github.alloylab.alibivms.svg -o "$iconset/icon_${size}x${size}.png"
    rsvg-convert -w $((size * 2)) -h $((size * 2)) crates/alibivms/data/io.github.alloylab.alibivms.svg -o "$iconset/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$iconset" -o "$res/alibivms.icns"

# codesign rejects the bundle ("No such file or directory") if any symlink in it dangles.
broken="$(find "$app" -type l ! -exec test -e {} \; -print)"
[ -z "$broken" ] || { echo "error: dangling symlinks in the app:" >&2; echo "$broken" >&2; exit 1; }

# Changing install names voids signatures; sign every Mach-O inside out, then the bundle.
sign=(codesign --force --sign "$IDENTITY")
[ "$IDENTITY" != - ] && sign+=(--options runtime --timestamp)
find "$app/Contents" -type f \( -name '*.dylib' -o -name '*.so' \) -exec "${sign[@]}" {} \;
"${sign[@]}" "$app/Contents/MacOS/ffmpeg" "$app/Contents/MacOS/ffprobe"
"${sign[@]}" "$app"
codesign --verify --deep --strict "$app"

dmgroot="$work/dmg"
mkdir -p "$dmgroot"
cp -R "$app" "$dmgroot/"
ln -s /Applications "$dmgroot/Applications"
cp LICENSE "$dmgroot/LICENSE.txt"
out="dist/alibivms-$VERSION-macos-$ARCH.dmg"
hdiutil create -volname "Alibi VMS" -srcfolder "$dmgroot" -ov -format UDZO "$out"
[ "$IDENTITY" != - ] && codesign --force --sign "$IDENTITY" --timestamp "$out"
echo "Built $out"
