# Maintainer: local build
# Prebuilt package: installs the GitHub release archive built by GitHub Actions.
# Source build recipe lives in PKGBUILD.source:
#
#   makepkg -si -p PKGBUILD.source

pkgname=vesper
pkgver=0.2.0
pkgrel=2
pkgdesc='Lightweight Wayland-native terminal emulator in Rust (prebuilt)'
arch=('x86_64')
url='https://github.com/falderian1/vesper'
license=('MIT')
depends=('libxkbcommon' 'glibc' 'gcc-libs' 'ncurses')
options=('!strip' '!debug')

_asset="vesper-$pkgver-x86_64.tar.gz"
_url="https://github.com/falderian1/vesper/releases/download/v$pkgver"
source=("$_url/$_asset" "$_url/$_asset.sha256")
sha256sums=('SKIP' 'SKIP')

prepare() {
  cd "$srcdir"
  sha256sum -c "$_asset.sha256"
}

package() {
  cp -a "$srcdir/${_asset%.tar.gz}/." "$pkgdir/"
}
