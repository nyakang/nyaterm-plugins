# Native helper performance validation

The changes reduce redundant pixel copies and bound queued work. They preserve
ordered framebuffer updates and keep cancellation and input responsive when the
application stops consuming pixels. This document records software pipeline
measurements; it does not claim remote-session FPS or network performance.

## Behavior and limits

* **SPICE:** selective presentation is advertised by a default-false capability
  within protocol version 1. Old applications retain full-surface delivery, and
  new applications send selection commands only to capable helpers. The helper
  copies only the selected monitor crop, using original surface coordinates.
  Initial snapshots and large subsequent damage have independent row cursors;
  incoming damage cannot restart their progress. Each pixel chunk is at most
  4 MiB. A snapshot becomes ready only after its final chunk enters the same
  ordered output queue. Hiding, topology changes and migration retire pending
  selections. Identical monitor reports do not restart a snapshot.
* **SPICE buffering:** the output queue allows 2 pixel packets, 128 packets and
  16 MiB total, counting an in-flight write until it finishes. Decoder damage is
  bounded to 32 rectangles per surface. Damage outside the selected crop is
  filtered before coalescing; inactive surfaces retain bounded dirty state.
  Decoder surfaces and application framebuffers remain allocated for other
  monitors. Selection avoids their repeated conversion and IPC transmission;
  it does not stop server decoding or guarantee lower total process RSS.
* **VNC:** decoded pixel leases remain charged through helper output and the
  final stdout flush. The ordinary decoded-pixel budget is 64 MiB; a larger
  validated rectangle runs alone and retains its existing per-rectangle limit.
  Pixel and ordered control messages retain their ordering;
  a coalesced heartbeat slot and bounded control reserve keep stdin responsive
  under backpressure. Continuous updates replace incremental polling only after
  server confirmation, and polling resumes when that mode ends. View-only,
  shared-session and clipboard policy are unchanged.
* **Browser:** surface updates coalesce without crossing navigation or other
  ordered commands. Hiding precedes bounds changes; showing follows them. The
  application schedules surface changes from layout/visibility events.
  WebView2 suspension is reported only after querying actual state. At most one
  suspend request is outstanding, with three attempts per hidden episode and
  bounded retry delays. After a two-second timeout the helper inspects state
  once and retains the pending token until completion, avoiding overlapping
  requests. Navigation and late failure cannot restart a timed-out hidden
  episode; a new hide/show cycle gets a new budget. A late completion after
  showing causes another Resume. A runtime
  that never completes its request can leave a hidden page active; it is never
  reported as successfully suspended without observation. Browser IPC remains
  version 2.

## Reproducible SPICE pipe measurement

Run from `native/`:

```sh
cargo run --locked --offline --release -p nyaterm-spice-helper --example pipe_bench
```

The example measures XRGB conversion, serialization, an actual OS pipe,
second-process framebuffer application and a consumer acknowledgement. It
excludes native decoding, network traffic, audio, desktop presentation and GPU
upload. There are five warm-up iterations followed by 60 measured iterations.
The selective case uses the production selection cursor and commits each chunk
after sending it; both dual-display cases allocate two consumer framebuffers.

Observed on 2026-12-03, Linux x86_64, Rust 1.99.1, optimized build, 1 MiB pipe:

| Scenario | Serialized bytes/update | Conversion mean | Pipeline mean | p50 | p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Dual 3840×2160, transmit both | 66,355,872 | 21.666 ms | 179.768 ms | 151.490 ms | 360.022 ms |
| Dual 3840×2160, transmit selected | 33,177,936 | 9.456 ms | 64.080 ms | 56.688 ms | 110.954 ms |

Serialized pixel traffic falls exactly 50% for this case. Concurrent builds
caused substantial timing variation, so the timing ratio is illustrative and
must not be interpreted as a guaranteed speedup or UI frame rate. Rerun on an
idle target machine for release comparisons. On Linux the example requests a
pipe capacity of at most 1 MiB and retains the existing capacity if the kernel
denies growth. Set `NYATERM_BENCH_DEFAULT_PIPE=1` to compare the OS default.

## Validation and remaining platform coverage

The integration checks use committed Git dependencies without local patches:

```sh
cargo test --locked --offline -p nyaterm-native-protocol -p nyaterm-browser-helper -p nyaterm-spice-helper -p nyaterm-vnc-helper --features test-support
cargo clippy --locked --offline -p nyaterm-native-protocol -p nyaterm-browser-helper -p nyaterm-spice-helper -p nyaterm-vnc-helper --features test-support --all-targets
```

Regression coverage includes SPICE crop selection, continuous damage during
initial scanout, final-stripe backpressure, rapid A-B-A selection, topology and
migration retirement; Browser retry bounds and late completions; and VNC
blocked output, keyboard input, full refresh, cancellation, continuous-update
fallback and pixel-credit lifetime through stdout flush. Protocol tests cover
framing and compatibility of the optional SPICE capability.

The pinned Linux test runs passed 66 protocol tests, 13 Browser helper tests,
33 SPICE unit tests plus 4 lifecycle tests, and 27 VNC unit tests plus 12
lifecycle tests.

Combined all-target Clippy passed with eight existing warnings in the protocol
crate's Browser error tests (`unnecessary_to_owned` and `needless_borrow`). The
helper-only all-target check passed with `-- -D warnings`.

Browser helper Windows GNU cross-checks passed for the suspension adapter.
Actual WebView2 hide/show, DPI, navigation and device behavior still need a
Windows runtime check. The application's Windows Native RDP dependency requires
a Windows/MSVC/ATL build host, preventing a Linux desktop cross-build. SPICE's
six tests requiring a prepared native runtime remain ignored in the ordinary
suite; a live SPICE guest and real network conditions were not measured here.

## RDP decoded output budget

The RDP helper pins `nyakang/IronRDP` branch `nyaterm` at
`f02e780eb0323da588016ea326ea56382521098a`. Decoded desktop output reserves
capacity before packing pixels and uses whole-row stripes of at most 4 MiB.
The aggregate output reservation is 64 MiB and follows each allocation through
conversion, queueing and the final stdout flush. Conversion uses one additional
scratch allocation of at most 4 MiB; stdout has a 256 KiB buffer. The helper
allows one queued pixel packet plus a separate reliable-control reserve of
64 messages / 4 MiB and one coalesced heartbeat slot.

This bounds the output path, not process RSS. The decoder's retained framebuffer,
graphics caches, transport buffers and OS buffers are separate. In particular,
the application accepts desktops up to 8192×8192, but the generic decoder can
negotiate a larger framebuffer before the helper validates its dimensions.

While output capacity is unavailable, the client retains pending region geometry
and pauses incoming graphics/video mutation. Keyboard and mouse input, timers
and close handling continue. Graceful shutdown discards unfinished submission
geometry so it can read the server's shutdown acknowledgement. The helper's
pixel forwarding is cancellable; heartbeat/control reception does not wait for
the pixel queue. On shutdown it aborts and joins the output task, and Disconnect
releases the stdin reader without waiting for parent EOF. An OS pipe that stops
accepting writes can still require the existing supervisor's process reaping.

`NYATERM_RDP_METRICS=1` enables aggregate output current/peak reserved bytes and
blocked-wait counts at session exit, alongside existing IPC byte/timing metrics.
It does not log framebuffer, host, credential or input contents. RDP IPC,
persisted data and the previous unbudgeted IronRDP APIs remain compatible.

The fork passed 67 client library tests and 13 output-channel tests. Coverage
includes key release and both immediate/graceful close while a consumer retains
the entire pixel budget, 8192×8192 stripe geometry, downstream lease lifetime,
cancellation and existing submission/resize/reactivation behavior. Helper tests
cover pixel saturation, responsive Pongs, ordered completion, cancellation,
write errors and lease retention until buffered stdout flush. Real Windows/macOS
sessions, display FPS and GPU performance were not measured in this environment.

Final RDP integration validation on Linux used the actual native workspace and
committed Git dependency, with no local path patches:

```sh
cargo test --locked --offline -p nyaterm-rdp-helper
cargo clippy --locked --offline -p nyaterm-rdp-helper --all-targets
```

All 108 helper unit tests and 12 lifecycle tests passed. The pinned all-target
Clippy run completed without warnings. The commands used
`CARGO_TARGET_DIR=/data/kang/nyaterm-gpui/target/performance-native-audit` only to
share build artifacts; Cargo manifests and lockfile were not modified by them.
