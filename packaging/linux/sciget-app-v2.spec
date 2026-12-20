%global debug_package %{nil}
%global _build_id_links none

Name:           sciget-app-v2
Version:        %{?_version:%{_version}}%{!?_version:0.1.0}
Release:        1%{?dist}
Summary:        Native Rust desktop launcher for Sciget and Neurodesktop
License:        BSD-3-Clause
URL:            https://github.com/scigetorg/sciget-app-v2
Requires:       webkit2gtk4.1
Requires:       gtk3

%description
Sciget App v2 is a native GPU-rendered Rust desktop application (built with Rune)
supporting NeurodeskAppX Built-in VMs (with integrated Glass desktop streaming),
Docker, Podman, and remote Jupyter servers.

%install
mkdir -p %{buildroot}%{_bindir}
mkdir -p %{buildroot}%{_datadir}/applications
install -m 0755 %{_app_bin} %{buildroot}%{_bindir}/sciget-app-v2
install -m 0644 %{_desktop_file} %{buildroot}%{_datadir}/applications/org.sciget.desktop.desktop
%if 0%{?_icon_file:1}
mkdir -p %{buildroot}%{_datadir}/icons/hicolor/512x512/apps
install -m 0644 %{_icon_file} %{buildroot}%{_datadir}/icons/hicolor/512x512/apps/org.sciget.desktop.png
%endif
%if 0%{?_ndappx_bin:1}
mkdir -p %{buildroot}%{_libexecdir}/sciget
install -m 0755 %{_ndappx_bin} %{buildroot}%{_libexecdir}/sciget/NeurodeskAppX
%endif

%files
%{_bindir}/sciget-app-v2
%{_datadir}/applications/org.sciget.desktop.desktop
%if 0%{?_icon_file:1}
%{_datadir}/icons/hicolor/512x512/apps/org.sciget.desktop.png
%endif
%if 0%{?_ndappx_bin:1}
%{_libexecdir}/sciget/NeurodeskAppX
%endif
