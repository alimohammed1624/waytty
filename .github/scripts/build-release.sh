#!/bin/sh
# Build and package a waytty release binary for the host's Linux target.
#
#   .github/scripts/build-release.sh VERSION [OUTDIR]
#
# libpipewire is only needed for `--desktop gnome`, so the release binary
# does not link it: an Implib.so stub (static archive of trampolines) stands
# in for -lpipewire-0.3 and dlopens libpipewire-0.3.so.0 on first use. main.rs
# loads it explicitly before the GNOME path so a missing library is a clean
# error rather than an abort. pixman is linked statically; libxkbcommon stays
# a runtime dependency (it also needs the xkeyboard-config data files).
#
# Needs: cargo, cc, ar, readelf, python3, curl, pkg-config and the -dev
# packages listed in .github/workflows/release.yml.
set -eu

version=${1:?usage: build-release.sh VERSION [OUTDIR]}
outdir=${2:-dist}

# Pinned Implib.so (https://github.com/yugr/Implib.so), MIT licensed.
implib_rev=a3e167cf978a5b8a38ec0f710d8c4331e8dcdd9a
implib_sha256=c4fdcae8a6a7db45eb636e5b862be3da914e666d66a803944aedbeeefe0c70aa

target=$(rustc -vV | sed -n 's/^host: //p')
case $target in
    x86_64-*) arch=x86_64 ;;
    aarch64-*) arch=aarch64 ;;
    *) echo "unsupported target $target" >&2; exit 1 ;;
esac

root=$(pwd)
target_dir=${CARGO_TARGET_DIR:-$root/target}
work=$target_dir/release-libs
rm -rf "$work"
mkdir -p "$work" "$outdir"

# 1. PipeWire headers. The pipewire crate needs >= 0.3.65 headers, newer than
# the build distro's (Ubuntu 22.04, picked for its old glibc), so take them
# and the .so (only read for its symbol list) from pinned Debian 12 packages.
# Nothing from these is linked into the binary.
pw_ver=0.3.65-3+deb12u1
case $arch in
    x86_64) deb_arch=amd64; triplet=x86_64-linux-gnu
        pw_sums="0e7efe124beb112cde106b14c5c7b95ef890444b9604503e142f9f1bf8d4112d libpipewire-0.3-0
5dd9a75ea9d09791b38672b338a57a1b216727c94dcbb78b15a12ab411e99ff5 libpipewire-0.3-dev
22350821fe3abe1748240b5f45b5797cbcff6a6a9e4ff0dc4d3ac4d866c34894 libspa-0.2-dev" ;;
    aarch64) deb_arch=arm64; triplet=aarch64-linux-gnu
        pw_sums="f1e20d052a9f5faa04e80907202762d47cbb280cff23715fe7ca40429549a533 libpipewire-0.3-0
f8addee828a3f5955c2bd3a09c4aaa2fcc86ec6f89d00308c1a035f0b1a8da18 libpipewire-0.3-dev
2e1c68e265c308c41c89818ac08931de6d8be759eafcfb87a559bd8643ff9a23 libspa-0.2-dev" ;;
esac
pw=$work/pw
mkdir -p "$pw"
echo "$pw_sums" | while read -r sum pkg; do
    deb=${pkg}_${pw_ver}_$deb_arch.deb
    path=pool/main/p/pipewire/$deb
    curl -fsSL -o "$work/$deb" "https://deb.debian.org/debian/$path" ||
        curl -fsSL -o "$work/$deb" "https://snapshot.debian.org/archive/debian/20260101T000000Z/$path"
    echo "$sum  $work/$deb" | sha256sum -c -
    dpkg-deb -x "$work/$deb" "$pw"
done
for pc in "$pw/usr/lib/$triplet/pkgconfig"/*.pc; do
    sed -i "s|^prefix=.*|prefix=$pw/usr|" "$pc"
done
export PKG_CONFIG_PATH="$pw/usr/lib/$triplet/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
pkg-config --modversion libpipewire-0.3 libspa-0.2

# 2. libpipewire stub.
curl -fsSL -o "$work/implib.tar.gz" \
    "https://github.com/yugr/Implib.so/archive/$implib_rev.tar.gz"
echo "$implib_sha256  $work/implib.tar.gz" | sha256sum -c -
tar -xzf "$work/implib.tar.gz" -C "$work"
python3 "$work/Implib.so-$implib_rev/implib-gen.py" -q --target "$arch" \
    --outdir "$work/stub" "$pw/usr/lib/$triplet/libpipewire-0.3.so.0"
for f in "$work"/stub/*.S "$work"/stub/*.c; do
    cc -c -O2 -fPIC -o "$f.o" "$f"
done
ar rcs "$work/libwaytty_pipewire_stub.a" "$work"/stub/*.o
# Both pipewire-sys and libspa-sys ask system-deps for libpipewire.
export SYSTEM_DEPS_LIBPIPEWIRE_LIB=waytty_pipewire_stub
export SYSTEM_DEPS_LIBPIPEWIRE_SEARCH_NATIVE="$work"

# 3. Static pixman: with only libpixman-1.a in a search dir that precedes
# the system ones, -lpixman-1 resolves to the archive.
pixman_libdir=$(pkg-config --variable=libdir pixman-1)
ln -s "$pixman_libdir/libpixman-1.a" "$work/libpixman-1.a"
export RUSTFLAGS="${RUSTFLAGS:-} -L native=$work"

cargo build --release --locked

bin=$target_dir/release/waytty
needed=$(readelf -d "$bin" | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p')
echo "DT_NEEDED:"; echo "$needed" | sed 's/^/  /'
if echo "$needed" | grep -Eq 'pipewire|pixman'; then
    echo "error: release binary must not link libpipewire or libpixman" >&2
    exit 1
fi
glibc=$(objdump -T "$bin" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1)
echo "highest glibc symbol version: $glibc"

# 4. Package.
name=waytty-$version-$target
stage=$work/$name
mkdir -p "$stage"
cp "$bin" "$stage/waytty"
strip --strip-debug "$stage/waytty"
cp README.md LICENSE-MIT LICENSE-APACHE "$stage/"
cp "$work/Implib.so-$implib_rev/LICENSE.txt" "$stage/LICENSE-Implib.so.txt"
tar -czf "$outdir/$name.tar.gz" -C "$work" "$name"
(cd "$outdir" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
echo "built $outdir/$name.tar.gz"
