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
license=('MIT')
depends=('libxkbcommon' 'glibc' 'gcc-libs' 'ncurses')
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
  # .cargo/config.toml already sets the ICF frame-pointer flags; don't duplicate them.
  cargo build --release --locked
}

check() {
  cd "$_root"
  cargo test --locked
}

package() {
  cd "$_root"
  install -Dm755 "target/release/wisp" "$pkgdir/usr/bin/wisp"
  install -Dm644 "wisp.desktop" "$pkgdir/usr/share/applications/wisp.desktop"
  install -Dm644 "icons/wisp.svg" "$pkgdir/usr/share/icons/hicolor/scalable/apps/wisp.svg"
  install -Dm644 "config.example" "$pkgdir/usr/share/doc/wisp/config.example"
  install -Dm644 "wisp.1" "$pkgdir/usr/share/man/man1/wisp.1"
  install -Dm644 "LICENSE" "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
  install -Dm644 "wisp.ti" "$pkgdir/usr/share/doc/wisp/wisp.ti"
  tic -x -o "$pkgdir/usr/share/terminfo" "wisp.ti"
}
