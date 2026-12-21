# Maintainer: local build
# Local package: builds the checkout this file lives in.
#
#   makepkg -si
#   # or:
#   yay -Bi .

pkgname=wisp
pkgver=0.1.0
pkgrel=1
pkgdesc="Lightweight Wayland-native terminal emulator in Rust"
arch=('x86_64' 'aarch64')
url="https://codeberg.org/falderian/wisp"
license=('custom')
depends=('libxkbcommon' 'wayland' 'glibc' 'gcc-libs' 'ncurses')
makedepends=('rust' 'ncurses')
options=('!lto' '!debug')

source=()
sha256sums=()

_root="$startdir"

if [[ -z ${BUILDDIR:-} || $BUILDDIR == "$startdir" ]]; then
  BUILDDIR="$startdir/target/makepkg"
fi

build() {
  cd "$_root"
  RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-Wl,--icf=all" cargo build --release --locked
}

package() {
  cd "$_root"
  install -Dm755 "target/release/wisp" "$pkgdir/usr/bin/wisp"
  install -Dm644 "wisp.desktop" "$pkgdir/usr/share/applications/wisp.desktop"
  install -Dm644 "config.example" "$pkgdir/usr/share/doc/wisp/config.example"
  install -Dm644 "wisp.1" "$pkgdir/usr/share/man/man1/wisp.1"
  tic -x -o "$pkgdir/usr/share/terminfo" "wisp.ti"
}
