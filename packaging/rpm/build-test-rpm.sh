#!/usr/bin/env bash
# Builds Rosorah Studio Test (the OBS-style output engine to try beside the real app) as an .rpm.
# Needs Rosorah Studio installed, FFmpeg's and libva's development files, and clang:
#   sudo dnf install ffmpeg-devel libva-devel clang
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
cd "$root"
for tool in cargo rpmbuild pkg-config; do
    command -v "$tool" >/dev/null || { echo "Missing '$tool'." >&2; exit 1; }
done
pkg-config --exists libavcodec libavformat libva || { echo "FFmpeg or libva development files are missing: sudo dnf install ffmpeg-devel libva-devel" >&2; exit 1; }
cargo_version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
tilde='~'
pkgversion="${cargo_version/-/$tilde}"
# Each test package sorts after the last: the commit time.
pkgrelease="0.obs.$(git log -1 --format=%ct)"

echo "== Compiling Rosorah Studio Test $cargo_version"
cargo build --release --locked -p rosorah-studio --features test-build

work="$root/target/rpm-test-work"
rm -rf "$work"
mkdir -p "$work/stage"
cp target/release/rosorah-studio "$work/stage/"
cp packaging/rpm/rosorah-studio-test-wrapper "$work/"
cp packaging/io.rosorah.StudioTest.desktop "$work/"
rpmbuild -bb "$here/rosorah-studio-test.spec" \
    --define "_topdir $work/rpmbuild" \
    --define "stagedir $work/stage" \
    --define "pkgversion $pkgversion" \
    --define "pkgrelease $pkgrelease"
mkdir -p "$root/dist"
cp "$work"/rpmbuild/RPMS/*/*.rpm "$root/dist/"
echo
ls -1 "$root/dist/"rosorah-studio-test-*.rpm
