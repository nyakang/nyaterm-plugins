# Browser component

This independently installed Windows component hosts WebView2 in a child process.
The application uses `nyaterm-native-protocol::browser` IPC version 2. Windows x64
and ARM64 packages use the separate signed `native/v1/browser/index.json` catalog;
the legacy component catalog must never contain a Browser entry.

Saved HTTP Basic/Digest credentials are bound to the initial normalized origin,
including scheme and effective port. Navigations cannot extend that authorization.
Temporary certificate exceptions require a certificate presented by this helper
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
