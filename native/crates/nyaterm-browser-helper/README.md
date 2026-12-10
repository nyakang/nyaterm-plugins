# Browser component

This independently installed component hosts WebView2 on Windows and WebKitGTK on Linux X11 in a child process.
The application uses `nyaterm-native-protocol::browser` IPC version 2. Windows x64
and ARM64, plus Linux GNU x86_64/ARM64 (`glibc-2.35`) packages use the separate signed `native/v1/browser/index.json` catalog;
the legacy component catalog must never contain a Browser entry.

Saved HTTP Basic/Digest credentials are bound to the initial normalized origin,
including scheme and effective port. Navigations cannot extend that authorization.
On Windows, temporary certificate exceptions require a certificate presented by this helper
session and match its origin and SHA-256 DER fingerprint. The legacy allow-invalid
setting only applies to the initial origin. Because WebView2 caches exceptions by
hostname without a port, each TLS hostname is restricted to its first port within
a helper (including resource/worker requests). Use a separate connection for a
different TLS port. HTTP redirects remain unrestricted by this TLS-only policy. Downloads, new windows, page permissions
and launches of external URI handlers are denied explicitly. No page URLs or search
text may be forwarded into application logs.

The app owns per-tab ephemeral profiles, startup/watchdog deadlines, process-tree
jobs, global admission, component leases and shutdown. Hiding retains the profile;
closing deletes it after reaping. The helper owns its COM/STA thread and framing.
Panics on that thread produce a fatal IPC event.

Validation:

- Linux: native-protocol and helper unit tests; release tooling tests.
- Linux cross-check: Windows GNU helper, including lifecycle, real WebView smoke
  and authentication isolation tests, compiled and checked with Clippy.
- `.github/workflows/browser-check.yml` runs the real WebView tests on Windows x64
  and checks/builds ARM64. GNU cross-compilation does not validate native rendering,
  focus, DPI, IME or Windows process-tree behavior.

Publication remains a manual action through the protected signing workflow.

## Linux runtime and validation

Browser 1.1.0 keeps IPC version 2. Linux requires X11, GTK 3 and WebKitGTK 4.1
(version 2.40 or newer); these shared system libraries are not bundled. On Ubuntu
22.04 with current updates, install `libgtk-3-0` and `libwebkit2gtk-4.1-0`.
Wayland embedding, musl and the glibc-2.31 package lane are not supported.
`--check-runtime` checks the actual GTK/X11 runtime without opening a page; exit 3
means it is unavailable. The application runs this probe off its UI thread.

Linux uses system certificate trust. WebKitGTK's certificate exception API applies
to every port on a hostname, including subresources and WebSockets, so the helper
refuses temporary exceptions and the legacy allow-invalid setting. Install the
appliance's private CA in the system trust store instead. TLS failures never cause
an automatic direct or external-browser retry. Navigation to a second TLS port
on a hostname is blocked; separate helpers do not share contexts or credentials.

The command queue is bounded, GTK dispatch is event driven, and stdin EOF closes
the context. Initialization leaves the child hidden until SetVisible. The app
retains the per-tab profile across helper restarts and removes it after final close.

The browser workflow builds both Linux architectures in Ubuntu 22.04 containers,
checks the glibc baseline during packaging, and runs real WebKitGTK tests under
D-Bus/Xvfb: page load/title/find, visibility and focus, X11 parenting and bounds,
authentication isolation and retry limits, handshake/shutdown and stdin EOF.
Run locally with `dbus-run-session -- xvfb-run -a cargo test --locked -p
nyaterm-browser-helper -p nyaterm-native-protocol -- --test-threads=1` from `native`.
Root-only CI containers disable the WebKit sandbox for tests; production does not.
