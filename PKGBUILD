# Maintainer: local build
# Local package: builds the checkout this file lives in.
#
#   makepkg -sif
#   # or:
#   yay -Bi .

pkgname=vesper
_root="${startdir:-$PWD}"
pkgver=0.2.0
pkgrel=2
pkgdesc="Lightweight Wayland-native terminal emulator in Rust"
arch=('x86_64' 'aarch64')
url="https://codeberg.org/falderian/vesper"
license=('MIT')
depends=('libxkbcommon' 'glibc' 'gcc-libs' 'ncurses')
makedepends=('rust' 'ncurses')
options=('!lto' '!debug')

source=()
sha256sums=()

if [[ -z ${BUILDDIR:-} || $BUILDDIR == "$startdir" ]]; then
  BUILDDIR="$startdir/target/makepkg"
fi

build() {
  cd "$_root"
  local cargo_ver
  cargo_ver=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
  if [[ -z $cargo_ver || $cargo_ver != "$pkgver" ]]; then
    printf '==> ERROR: PKGBUILD pkgver=%s, Cargo.toml version=%s\n' \
      "$pkgver" "${cargo_ver:-<none>}" >&2
    exit 1
  fi
  # .cargo/config.toml already sets the ICF frame-pointer flags; don't duplicate them.
  export CARGO_TARGET_DIR="$startdir/target"
  cargo build --release --locked
}

check() {
  cd "$_root"
  cargo test --locked
}

package() {
  cd "$_root"
  install -Dm755 "target/release/vesper" "$pkgdir/usr/bin/vesper"
  install -Dm644 "vesper.desktop" "$pkgdir/usr/share/applications/vesper.desktop"
  install -Dm644 "packaging/vesper.metainfo.xml" "$pkgdir/usr/share/metainfo/vesper.metainfo.xml"
  install -Dm644 "icons/vesper.svg" "$pkgdir/usr/share/icons/hicolor/scalable/apps/vesper.svg"
  install -Dm644 "config.example" "$pkgdir/usr/share/doc/vesper/config.example"
  install -Dm644 "vesper.1" "$pkgdir/usr/share/man/man1/vesper.1"
  sed -i "s/\"vesper [^\"]*\"/\"vesper $pkgver\"/" "$pkgdir/usr/share/man/man1/vesper.1"
  install -Dm644 "LICENSE" "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
  install -Dm644 "vesper.ti" "$pkgdir/usr/share/doc/vesper/vesper.ti"
  install -Dm644 "packaging/completions/vesper.bash" "$pkgdir/usr/share/bash-completion/completions/vesper"
  install -Dm644 "packaging/completions/_vesper" "$pkgdir/usr/share/zsh/site-functions/_vesper"
  install -Dm644 "packaging/completions/vesper.fish" "$pkgdir/usr/share/fish/vendor_completions.d/vesper.fish"
  tic -x -o "$pkgdir/usr/share/terminfo" "vesper.ti"
}
