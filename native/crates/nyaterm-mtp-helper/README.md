# Android MTP helper

Independent `mtp` native component, IPC 1. The application reuses Android Files
sessions for USB MTP without an ADB server, USB debugging or scrcpy. WPD handles
Windows devices on one COM thread. libmtp/libusb handle Linux/macOS devices in
this process; neither library is linked into the application.

Supported operations are discover/open, list storage/children, stat, mkdir and
streaming upload/download. No overwrite/delete/rename/move API is exposed.
Uploads check for an existing destination before creation. Cancellation aborts
stream callbacks; libmtp attempts cleanup only of its newly created handle and
WPD reverts the uncommitted stream. A driver failure can leave a partial object.

Frames are capped at 1 MiB, chunks at 64 KiB, listings at 100,000 entries and IDs
at 4 KiB. The input reader is bounded to two frames and observes cancellation
while the backend downloads. Backend failure closes the IPC session, avoiding
reuse of a stream with pending payload. Rust panics produce a fatal packet with
no device data; the host also reaps crashed/hung helpers. libmtp diagnostics are
isolated from protocol stdout and the application discards stderr.

From the independent repository root:

```sh
python3 native/scripts/release/components.py build --component mtp --target x86_64-unknown-linux-gnu
python3 native/scripts/release/components.py test --component mtp --target x86_64-unknown-linux-gnu
```

Windows builds use the OS WPD runtime. Unix builds require a C compiler, make and
pkg-config. Packaging needs patchelf on Linux and install_name_tool/otool on
macOS. `prepare_mtp.py` verifies and builds libusb 1.0.30 and libmtp 1.1.23 as
shared libraries, with LGPL notices, exact source archives and reproduction
script included in the package. Build on the target architecture. Use the
provided focal container for glibc 2.31 and Ubuntu 22.04 for glibc 2.35; packaging
rejects dependencies exceeding the declared baseline. `NYATERM_MTP_DEPS_DIR`
isolates dependency caches across libc environments.

Linux users need distribution-provided libmtp udev rules. Device discovery does
not install rules, elevate privileges or kill competing MTP owners. A phone must
be unlocked and in USB File transfer mode. Devices without a serial number on
libmtp are omitted rather than persisting unstable USB bus addresses.

Publication uses the protected native component workflow and the separate
`native/v1/mtp/index.json`; legacy component catalogs remain unchanged.
Unit/lifecycle tests do not require a phone. Real USB-device acceptance remains
required on Windows, macOS and Linux before release, including unplug/replug,
locked phones, multiple volumes, large files and competing file-manager access.
