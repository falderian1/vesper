# Packaging recipes

- Arch Linux: the root `PKGBUILD` builds the current checkout (`makepkg -si` or
  `yay -Bi .`). It runs `cargo test --locked` in `check()`.
- Fedora/RHEL: `vesper.spec` builds the release tarball with Cargo and installs the
  binary, desktop entry, icon, man page, config example and compiled terminfo.
- Debian/Ubuntu: copy `debian/` to the repository root and run
  `dpkg-buildpackage -b -us -uc` (or use it as a reference for a distro package).
  `rules` builds with `cargo --locked` and runs the test suite.

All recipes also install Bash/Zsh/Fish completions from `packaging/completions/` and
the AppStream metainfo file `packaging/vesper.metainfo.xml`.
All recipes install the same files as the Arch package; keep the file lists in
sync when adding assets.
