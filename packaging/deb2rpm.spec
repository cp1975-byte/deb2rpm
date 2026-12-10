Name:           deb2rpm
Version:        0.1.0
Release:        1%{?dist}
Summary:        Turn a Debian/Ubuntu package (.deb) into an RPM for Fedora
License:        LicenseRef-Not-chosen-yet
URL:            https://github.com/cp1975-byte/deb2rpm
Source0:        %{name}-%{version}.tar.gz

ExclusiveArch:  x86_64 aarch64
BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  gcc
BuildRequires:  desktop-file-utils

# The window is drawn with OpenGL and opened through Wayland or X11;
# these are loaded at run time, so rpm can't detect them on its own.
Requires:       mesa-libGL
Requires:       mesa-libEGL
Requires:       libwayland-client
Requires:       libwayland-egl
Requires:       libxkbcommon
Requires:       libX11
Requires:       libXcursor
Requires:       libXrandr
Requires:       libXi
# File dialog (Open/Choose folder) goes through the desktop portal.
Recommends:     xdg-desktop-portal

%description
A small program that turns a Debian/Ubuntu package (.deb) into one for
Fedora Linux (.rpm), without rpmbuild or alien. It has a window, and a
--convert mode for the command line.

%prep
%autosetup

%build
cargo build --release --locked

%install
install -Dm755 ${CARGO_TARGET_DIR:-target}/release/%{name} %{buildroot}%{_bindir}/%{name}
install -Dm644 packaging/%{name}.desktop %{buildroot}%{_datadir}/applications/%{name}.desktop
install -Dm644 packaging/%{name}.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/%{name}.svg

%check
desktop-file-validate %{buildroot}%{_datadir}/applications/%{name}.desktop

%files
%doc README.md
%{_bindir}/%{name}
%{_datadir}/applications/%{name}.desktop
%{_datadir}/icons/hicolor/scalable/apps/%{name}.svg

%changelog
* Thu Dec 10 2026 cp1975-byte - 0.1.0-1
- First package: program, menu entry and icon.
