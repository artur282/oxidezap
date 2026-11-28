# WebKitGTK WebRTC and WhatsApp calls

This document records the verified diagnosis and the build plan for voice and
video calls in OxideZap. It is intentionally factual: every claim below was
checked against a running WebKitGTK build or the upstream source.

## The three browser gates

WhatsApp Web's calling bundle (`v2xhvWEC...js`) checks, in order:

1. `typeof SharedArrayBuffer === "undefined"` → `missing_shared_array_buffer`
2. `typeof Atomics === "undefined"` → `missing_atomics`
3. `typeof RTCPeerConnection === "undefined"` → `missing_rtc_peer_connection`
4. `UA.isBrokenVoipWasm` → `broken_voip_wasm`

All three APIs must exist on a cross-origin isolated page. `web.whatsapp.com`
sends `Cross-Origin-Opener-Policy: same-origin` and
`Cross-Origin-Embedder-Policy: require-corp`, so `crossOriginIsolated` is true.

## Verified capability matrix

| Build | `RTCPeerConnection` | `SharedArrayBuffer` | Calls render audio |
| --- | --- | --- | --- |
| Ubuntu 24.04 WebKitGTK 4.1 2.52.6 | undefined | undefined | no |
| Flatpak GNOME Platform 51 (2.54.3) | undefined | undefined | no |
| PPA `ppa:escalion/ppa-webkit2gtk-experimental` 2.48.1 | function | function with `JSC_useSharedArrayBuffer=true` | **no** |

`SharedArrayBuffer` is hidden by the JSC runtime option
`useSharedArrayBuffer` (default `false` in `OptionsList.h`). OxideZap sets
`JSC_useSharedArrayBuffer=true` at the start of `main`; this is safe because
the global is still only exposed on cross-origin isolated pages.

The GStreamer WebRTC backend of the PPA build needs the `nicesrc`/`nicesink`
elements. They are shipped by `gstreamer1.0-nice`, not by `libnice10`.
Without them, `createOffer()` fails with `OperationError` and the log says
`libnice elements are not available`. The launcher bundles that plugin.

## Why the PPA build still has no incoming audio

A local WebRTC loopback (two peer connections, an `AudioContext` oscillator,
Opus, host ICE candidates) reaches `connected` / `iceConnectionState=completed`
and `getReceivers()[0].track.readyState === "live"`, but:

- neither `ontrack` nor an added `track` listener fires;
- attaching a receiver track to an `<audio>` element leaves `paused=true`,
  `readyState=0` and produces no PulseAudio sink input.

This matches known upstream defects:

- [WebKit 325697](https://bugs.webkit.org/show_bug.cgi?id=325697):
  MediaStream AudioNode to audio element plays silence on GStreamer. The audio
  sink detected the buffers as gaps because `MediaStreamAudioSource` did not
  apply a non-zero base time or a buffer duration. Fixed by
  [commit ad718fa](https://commits.webkit.org/322483@main) on 2026-10-02,
  long after 2.48.1 was published. WebKitGTK 2.54.3 (2026-11-18) is the first
  release available here that contains that fix.
- [WebKit 256453](https://bugs.webkit.org/show_bug.cgi?id=256453):
  incoming WebRTC audio sometimes stays silent (latency query forwarding).
- [WebKit 252751](https://bugs.webkit.org/show_bug.cgi?id=252751):
  disabled incoming audio track breaks the WebAudio provider.
- [WebKit 322955](https://bugs.webkit.org/show_bug.cgi?id=322955):
  adding a track to a live RTCPeerConnection can deadlock in GStreamer.

Ubuntu WebKitGTK enables WebRTC at compile time but the 2.52.6 build in this
environment does not expose the API at all. Therefore the practical path is a
newer WebKitGTK built with WebRTC enabled.

## Build plan (no system packages replaced)

Source: `webkitgtk-2.54.3.tar.xz` from `https://webkitgtk.org/releases/`.
Build environment: `org.gnome.Sdk//51` installed **user-level** with Flatpak,
which provides cmake, ninja, GTK 3, libsoup 3 and GStreamer 1.28.6 dev files.

CMake flags used by `build_wk.sh`:

```
-DPORT=GTK -DBUILD_SHARED_LIBS=ON -DCMAKE_BUILD_TYPE=Release
-DENABLE_WEB_RTC=ON -DENABLE_EXPERIMENTAL_FEATURES=ON
-DUSE_LIBRICE=OFF -DUSE_VULKAN=OFF
-DENABLE_SPEECH_SYNTHESIS=OFF -DENABLE_WEBXR=OFF
-DENABLE_WEBXR_HIT_TEST=OFF -DENABLE_WEBXR_LAYERS=OFF
-DENABLE_MINIBROWSER=OFF -DENABLE_TOOLS=OFF -DENABLE_WEBDRIVER=OFF
-DENABLE_GTKDOC=OFF -DENABLE_INTROSPECTION=OFF
```

Additional flags were needed because the Flatpak SDK omits optional
development packages: `-DUSE_LIBBACKTRACE=OFF`, `-DUNIFDEF_EXECUTABLE=...`
(the small `unifdef` binary is extracted from its Ubuntu `.deb` into the
scratch tree), `-DENABLE_SPEECH_SYNTHESIS=OFF`, `-DUSE_VULKAN=OFF` and the three
`ENABLE_WEBXR*` switches.

`USE_LIBRICE=OFF` selects the older libnice ICE backend. With librice, some
builds discover no server-reflexive candidates; a field report also recommends
`WEBKIT_GST_DISABLE_WEBRTC_NETWORK_SANDBOX=1` when using libnice on 2.54.

The build must produce `libwebkit2gtk-4.1.so.0`,
`libjavascriptcoregtk-4.1.so.0` and the `WebKit*Process` helpers. After a
successful build, `scripts/oxidezap-webrtc.sh` must map these libraries and
helpers into the bubblewrap sandbox instead of the PPA 2.48.1 bundle.

## Verification checklist

1. Capability probe on the real `https://web.whatsapp.com/` page:
   `rtc`, `sab`, `atomics`, `crossOriginIsolated`.
2. Functional WebRTC probe: `createOffer()` returns an SDP, local description
   is applied, ICE candidates are gathered.
3. Audio loopback: peer connections reach `connected`, a `track` event fires,
   `HTMLMediaElement.play()` resolves and `pactl list short sink-inputs`
   shows a stream from `WebKitWebProcess`.
4. Real app: launcher log shows `webrtc=Some(true) sab=Some(true)` and no
   calling warning.
5. Final confirmation requires a real WhatsApp call by the user; nobody can
   replace that step with an automated probe.

## Skills and library documentation consulted

- `find-skills` workflow: no WebKitGTK-specific skill was found. Partial
  matches are generic WebRTC skills (for example
  `claude-dev-suite/claude-dev-suite@webrtc`, ~229 installs) and iOS Safari
  skills; none cover GStreamer-backed WebKitGTK calling.
- Context7 `/websites/webkitgtk_reference_webkitgtk_stable`:
  `webkit_settings_set_enable_webrtc` (since 2.38) and its default `FALSE`.
- Context7 `/gstreamer/gstreamer`: the WebRTC examples require
  `libnice-gstreamer1` / `gstreamer1.0-nice` in addition to `libnice`.
