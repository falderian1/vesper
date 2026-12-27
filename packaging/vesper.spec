Name:           vesper
Version:        0.2.0
Release:        1%{?dist}
Summary:        Lightweight Wayland-native terminal emulator in Rust
License:        MIT
URL:            https://codeberg.org/falderian/vesper
Source0:        %{url}/archive/v%{version}/vesper-%{version}.tar.gz
BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  libxkbcommon-devel
BuildRequires:  ncurses-devel
Requires:       libxkbcommon
Requires:       ncurses-libs
Recommends:     xdg-utils

%description
Wayland-only terminal emulator with tabs, split panes, search, keyboard copy
mode, smart selection, URL hints, themes and low memory use. Software rendering
via wl_shm; no winit, smithay-client-toolkit or X11 dependencies.

%prep
%autosetup -n vesper-%{version}

%build
cargo build --release --locked

%check
cargo test --locked

%install
install -Dm755 target/release/vesper %{buildroot}%{_bindir}/vesper
install -Dm644 vesper.desktop %{buildroot}%{_datadir}/applications/vesper.desktop
install -Dm644 packaging/vesper.metainfo.xml %{buildroot}%{_metainfodir}/vesper.metainfo.xml
install -Dm644 icons/vesper.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/vesper.svg
install -Dm644 config.example %{buildroot}%{_datadir}/doc/vesper/config.example
install -Dm644 vesper.1 %{buildroot}%{_mandir}/man1/vesper.1
install -Dm644 LICENSE %{buildroot}%{_licensedir}/vesper/LICENSE
install -Dm644 vesper.ti %{buildroot}%{_datadir}/doc/vesper/vesper.ti
install -Dm644 packaging/completions/vesper.bash %{buildroot}%{_datadir}/bash-completion/completions/vesper
install -Dm644 packaging/completions/_vesper %{buildroot}%{_datadir}/zsh/site-functions/_vesper
install -Dm644 packaging/completions/vesper.fish %{buildroot}%{_datadir}/fish/vendor_completions.d/vesper.fish
tic -x -o %{buildroot}%{_datadir}/terminfo vesper.ti

%files
%{_bindir}/vesper
%{_datadir}/applications/vesper.desktop
%{_metainfodir}/vesper.metainfo.xml
%{_datadir}/icons/hicolor/scalable/apps/vesper.svg
%{_datadir}/doc/vesper/config.example
%{_datadir}/doc/vesper/vesper.ti
%{_datadir}/bash-completion/completions/vesper
%{_datadir}/zsh/site-functions/_vesper
%{_datadir}/fish/vendor_completions.d/vesper.fish
%{_mandir}/man1/vesper.1*
%{_licensedir}/vesper/LICENSE
%{_datadir}/terminfo/v/vesper

%changelog
* Wed Dec 23 2026 vesper maintainers <vesper@localhost> - 0.2.0-1
- Initial RPM package recipe.
