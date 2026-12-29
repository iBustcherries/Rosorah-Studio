# Rosorah Studio Test: the test build (cargo feature test-build) with the OBS-style output engine,
# installed beside Rosorah Studio. It uses the real app's browser runtime, fonts, NDI plugin and
# sign-in settings through links, so it needs Rosorah Studio installed. Built by build-test-rpm.sh.
%global debug_package %{nil}
%global __os_install_post %{nil}
%global _build_id_links none

Name:           rosorah-studio-test
Version:        %{pkgversion}
Release:        %{pkgrelease}%{?dist}
Summary:        Rosorah Studio test build with the OBS-style output engine
License:        Proprietary
ExclusiveArch:  x86_64
Requires:       rosorah-studio

%description
Rosorah Studio Test runs beside Rosorah Studio with its own settings (copied from Rosorah Studio
the first time) and never updates itself. Settings > Video & recording switches between the
classic output engine and the OBS-style one, which encodes inside the app from the graphics card.

%prep
%build

%install
install -d %{buildroot}/opt/rosorah-studio-test %{buildroot}%{_bindir} %{buildroot}%{_datadir}/applications
install -m 0755 %{stagedir}/rosorah-studio %{buildroot}/opt/rosorah-studio-test/rosorah-studio
for shared in browser browser-runtime fonts gstreamer accounts-defaults.json hooks rosorah-launch-watch; do
    ln -s /opt/rosorah-studio/$shared %{buildroot}/opt/rosorah-studio-test/$shared
done
install -m 0755 %{stagedir}/../rosorah-studio-test-wrapper %{buildroot}%{_bindir}/rosorah-studio-test
install -m 0644 %{stagedir}/../io.rosorah.StudioTest.desktop %{buildroot}%{_datadir}/applications/io.rosorah.StudioTest.desktop

%files
/opt/rosorah-studio-test
%{_bindir}/rosorah-studio-test
%{_datadir}/applications/io.rosorah.StudioTest.desktop
