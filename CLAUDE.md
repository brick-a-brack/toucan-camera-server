# Claude Rules for toucan-camera-server

## Language
- All code, comments, commit messages, variable names, and documentation must be in English.

## Project overview
REST API to control cameras (DSLR and webcams) from multiple vendors and operating systems.
The API is protected by a bearer token (`auth.rs`: `Authorization: Bearer <token>` or `?token=`). It binds to `127.0.0.1` by default (loopback only); pass `--expose` to bind `0.0.0.0` (LAN). On Android the caller chooses (the `expose` argument of `startServer`), defaulting to LAN. `BIND_ADDR` overrides the bind address on any platform.

## Code style
- Follow standard Rust conventions (`rustfmt`, `clippy`).
- No `unwrap()` in production paths — use proper error handling (`?`, `Result`, `thiserror`).
- Keep handlers thin: business logic belongs in dedicated modules, not in route handlers.
- Prefer explicit types over inference when it aids readability.

## Architecture

### Device IDs
- All device IDs exposed by the API are **opaque, URL-safe base64url strings**.
- Format: `base64url("<backend_id>:<native_id>")` — e.g. `base64url("canon:USB:0,1,0")`.
- Encoding/decoding is handled by `DeviceId` in `src/camera/types.rs` (re-exported by `src/camera/mod.rs`).
- Backends work exclusively with **native IDs** (e.g. Canon port names). They never see or produce opaque IDs directly, except in `list_devices` where they call `DeviceId::new(...).encode()` to build the `DeviceInfo.id` field.
- Opaque IDs allow direct backend routing without trying all backends: decode → read `backend` field → look up in `BackendState` HashMap.

### CameraBackend trait
- Every backend must implement the `CameraBackend` trait defined in `src/camera/mod.rs`.
- Current trait methods: `backend_id`, `list_devices`, `connect`, `disconnect`, `is_connected`, `get_parameters`, `get_live_view_frame`, `set_parameter`, `capture_photo`.
- `backend_id()` returns the backend's unique name (e.g. `"canon"`). It is used to build opaque device IDs and to key the backend registry.
- Route handlers must only interact with the `CameraBackend` trait — never with a concrete backend type.

### Backend registry & app state
- `BackendState` is `Arc<HashMap<String, Arc<dyn CameraBackend>>>`, keyed by `backend_id()`.
- The axum app state is `AppState` (in `src/routes/cameras.rs`), which wraps `BackendState`, `LiveViewSenders`, the auth token (`Arc<RwLock<String>>`), and — when `backend-remote` is enabled — the shared peer registry.
- `FromRef<AppState> for BackendState` is implemented so handlers that only need backends can extract `State<BackendState>` directly.
- Backends are registered at startup in `build_backends()` in `lib.rs` (returns `BuiltBackends`, which also carries the peer registry when `backend-remote` is on).
- If a backend fails to initialize (e.g. SDK DLL not found), it is skipped with an error log — the server starts anyway.
- Each backend is gated behind a Cargo feature flag: `backend-canon`, `backend-sony`, `backend-gphoto2`, `backend-webcam-macos`, `backend-webcam-windows`, `backend-camera2-android`, `backend-remote`.
- Backend code lives in `src/backends/<name>/mod.rs` (`#[cfg(feature = "backend-<name>")]`).
- Active backends: `backend-canon` (Windows / macOS / Linux), `backend-sony` (Windows / macOS / Linux), `backend-gphoto2` (macOS / Linux), `backend-webcam-windows` (Windows), `backend-webcam-macos` (macOS), `backend-camera2-android` (Android), `backend-remote` (all platforms).
- `backend-canon` and `backend-gphoto2` can be built together (release builds do, on macOS/Linux): EDSDK owns Canon bodies, gphoto2 hides them and covers other vendors — see the gphoto2 backend section.

### Remote backend
- `backend-remote` relays cameras exposed by other toucan-camera-server instances ("peers") over HTTP, so they appear in `/cameras` and are controllable like local devices.
- `backend_id()` is `"remote"`. Native ID format: `"<peer_url>|<remote_opaque_id>"` where `peer_url` is the normalized peer base URL (e.g. `http://192.168.1.5:8040`) and `remote_opaque_id` is the peer's own opaque device ID. Neither part contains `|`, so the first `|` is the separator. The route layer then wraps it as the usual `base64url("remote:<peer_url>|<remote_opaque_id>")`.
- **Sync trait over async HTTP**: the backend owns a dedicated multi-threaded tokio runtime. Each synchronous `CameraBackend` method spawns an owned (`'static`) future on that runtime and blocks on a `std::sync::mpsc` reply — the same "block on a channel" pattern as the SDK-thread backends, with no nested `block_on`.
- **HTTP client**: `reqwest` with `default-features = false` (no TLS). Peers are reached over plain HTTP on the LAN. Per-request timeouts apply to control calls; the live-view stream is intentionally untimed.
- **Live view**: `get_live_view_frame` starts a per-device relay task that reads the peer's MJPEG stream and keeps the latest JPEG in a shared cell; polls return that frame (or `SdkError(0x0000_A102)` "not ready" while empty). The relay self-terminates ~2 s after polling stops, closing the upstream connection.
- **Connection state** is tracked locally (a `HashSet` of native IDs) — `connect`/`disconnect` proxy to the peer and update the set; `is_connected` and the `connected` flag in `list_devices` read from it.
- **Peers** are managed via `/peers` routes and held in an in-memory `PeerRegistry` (`Arc<RwLock<Vec<Peer>>>`) shared between the backend and the routes via `AppState.peers` (no on-disk persistence). Each peer has an id, normalized URL, and optional bearer token sent on every proxied request. The token is returned by the API (the server is local, so the UI can display it).
- **Add-time validation**: `POST /peers` calls `validate_peer` (hits the peer's `/health` with the given token) before registering. A peer that is unreachable, rejects the token, or is not a toucan-camera-server is refused with 502 and never stored.
- Code: `src/backends/remote/mod.rs` (backend + MJPEG relay) and `src/backends/remote/peers.rs` (registry).

### Sony backend (Camera Remote SDK / CrSDK)
- Source: `src/backends/sony/bridge.cpp` (+ `bridge.h`, a flat C shim over the C++ SDK) and `src/backends/sony/mod.rs` (Rust actor over `std::sync::mpsc`, like Canon). `backend_id()` is `"sony"`, gated behind `backend-sony`, built for Windows / macOS / Linux.
- **Why a C++ bridge**: the CrSDK is C++ with abstract classes (`ICrCameraObjectInfo`, `IDeviceCallback`) and asynchronous callbacks on SDK-owned threads. `bridge.cpp` wraps one session as a `SonyCamera : IDeviceCallback` and exposes a flat, synchronous C API (`sn_*`): connect blocks until `OnConnected`, capture blocks until `OnCompleteDownload` (condition variables). All `sn_*` calls run on the single `sony-sdk` actor thread; the SDK's callback threads only touch a session's mutex/condvar.
- **Header gotcha**: the `Cr` integer/char typedefs (`CrChar`, `CrInt8u`, `CrInt32`, `CrInt32u`, …) live at **global** scope (`CrTypes.h` has no namespace); only `CrDeviceHandle`, `CrError`, the enums and the classes are in `SCRSDK`. On Windows the DLL is built UNICODE so `CrChar` is `wchar_t` — build.rs defines `UNICODE`/`_UNICODE` and the bridge converts UTF-8 ↔ wide.
- **Values cross the FFI raw**; labels are decoded in `mod.rs` (Canon-style tables): FNumber = f×100, ShutterSpeed = numerator<<16 | denominator (0 = Bulb), ISO = bits 0-23 value / 24-27 mode / 28-31 ext (0xFFFFFF = AUTO), ExposureBiasCompensation = signed EV×1000, plus WhiteBalance / FocusMode / ImageQuality enum tables. Exposed codes: FNumber `0x0100`, ExposureBiasCompensation `0x0101`, ShutterSpeed `0x0103`, IsoSensitivity `0x0104`, StillImageQuality `0x0107`, WhiteBalance `0x0108`, FocusMode `0x0109`. **Verify codes/encodings in `external/SONY/CrSDK/include/CRSDK/CrDeviceProperty.h`.** Params with fewer than two options are hidden; read-only props are marked `disabled`.
- **Capture** (JPEG-only): at connect the bridge sets `StillImageStoreDestination = HostPC` (**not** HostPC+MemoryCard: a body with no card refuses to fire and only says so through `OnWarning` = `CrWarning_CautionDisplay` `0x0002008C`), calls `SetSaveInfo` to a temp dir, and enables live view. The setup writes wait for the first `OnPropertyChanged` — `OnConnected` only means the transport is up, and writing during the SDK's initial property sync kills the session (`CrError_Adaptor_GetInfo` `0x8702`). `sn_capture` sends `Release` Down → 35 ms → Up, waits for `OnCompleteDownload`, reads the saved JPEG and deletes it. Live view uses `GetLiveViewImageInfo` + `GetLiveViewImage`; "not ready" maps to `SdkError(0x0000_A102)`.
- **Dedup**: `dedup_priority()` = 10 and each device emits `dedup_key(0x054c, model)` (Sony USB vendor), so a Sony body also seen by gphoto2 is dropped in favour of the SDK.
- **Camera requirement**: the body must be in **PC Remote** USB connection mode to enumerate. A body that sleeps or is left holding a session re-enumerates outside PC Remote (HID class) and disappears from `list_devices`.
- **Sessions must be closed**: if the process is killed rather than stopped (SIGKILL, crash, a debugger detaching), the body keeps believing a PC Remote session is open and answers `CrError_Connect_TimeOut` (`0x8208`) to every later `Connect` until it is power-cycled. `sn_connect` reports the `CrError` (not just NULL) so `connect_error` can map that case to a `CameraError::Backend` telling the user to power-cycle, instead of a misleading "device not found".
- **The macOS CrSDK sets the whole binary's minimum OS**: `libCr_Core.dylib` is linked at build time, so dyld loads it at launch and the server cannot start below the SDK's own floor (12.1 as vendored; `libssh2` in the PTP/IP adapter is 13.0 on the arm64 slice, so Sony over Wi-Fi needs 13.0 on Apple Silicon). The release therefore ships **two macOS artifacts**, both built by `scripts/package-macos.sh` from the same code: `toucan-camera-server-macos.zip` (every backend, `MACOSX_DEPLOYMENT_TARGET` = 12.1) and `toucan-camera-server-macos-legacy.zip` (`--features` without `backend-sony`, target 11.0) for users on macOS 11.x. The two `cargo build` pairs use separate target dirs (`target`, `target-legacy`) because each artifact is packaged from the vendor runtimes and gphoto2 manifest staged in its own per-arch release dir. `scripts/macos-check-min-version.sh` enforces each artifact's floor and reports every vendor runtime's own minimum — that is where these numbers come from, none of them being documented by the vendors.
- **SDK vendoring** (git-ignored `external/`): `external/SONY/CrSDK/{include, windows/x64, macos, linux/x64}` — headers + `Cr_Core` + `monitor_protocol*` + `CrAdapter/`. build.rs compiles the bridge (C++17), links `Cr_Core`, and copies the runtime libs + `CrAdapter/` next to the binary (`$ORIGIN` on Linux, `@loader_path` on macOS). A missing SDK only warns. See `src/backends/sony/README.md`.

### Canon SDK thread
- The EDSDK relies on Windows messages internally and does not work on tokio worker threads.
- All Canon SDK calls run on a single dedicated OS thread (`"canon-sdk"`) that pumps `EdsGetEvent()` every 16 ms.
- Communication between the backend and its SDK thread uses `std::sync::mpsc` channels (actor pattern).
- The SDK thread holds all Canon-internal state (open session refs, etc.) — raw pointers never leave the thread.
- `EdsInitializeSDK` / `EdsTerminateSDK` are called on the SDK thread, not on the main thread.
- EVF (live view) output is enabled once at `connect` time via `EdsSetPropertyData(kEdsPropID_Evf_OutputDevice, kEdsEvfOutputDevice_PC)` — not on every frame. `disconnect_impl` clears the PC bit before `EdsCloseSession`, and `connect_impl` clears it first if a previous unclosed session left it set, so the write is always a real off → on transition (writing an unchanged value does not restart the EVF stream).

### Camera parameters
- `get_parameters(native_id)` returns only the **currently settable** parameters for the connected device.
- Uses `EdsGetPropertyDesc` to get allowed values and access level per property. Properties with `access == 0` (read-only) or `num_elements == 0` are excluded.
- The allowed values depend on the camera's current exposure mode (e.g. Tv is read-only in Av mode).
- Response format: `[{ type, current, options: [{ label, value }] }]` where `value` is the raw SDK i32 code.
- Canon property IDs (from `EDSDKTypes.h`):
  - `kEdsPropID_DriveMode`           = `0x00000401`
  - `kEdsPropID_ISOSpeed`            = `0x00000402`
  - `kEdsPropID_MeteringMode`        = `0x00000403`
  - `kEdsPropID_AFMode`              = `0x00000404`
  - `kEdsPropID_Av`                  = `0x00000405`
  - `kEdsPropID_Tv`                  = `0x00000406`
  - `kEdsPropID_ExposureCompensation`= `0x00000407`
  - `kEdsPropID_WhiteBalance`        = `0x00000106`
  - `kEdsPropID_ColorTemperature`    = `0x00000107`
  - `kEdsPropID_Evf_OutputDevice`    = `0x00000500`
- **Do not guess property IDs** — always verify in `external/EDSDK/EDSDKv132010W/Windows/EDSDK/Header/EDSDKTypes.h`.

### Live view & streaming
- Live view is served as MJPEG over HTTP (`multipart/x-mixed-replace; boundary=frame`).
- `LiveViewSenders` = `Arc<Mutex<HashMap<String, LiveViewEntry>>>` — one entry (broadcast sender + `stopped` watch) per active device, keyed by opaque device ID.
- Only one capture loop runs per device regardless of how many clients are connected. The map holds a `LiveViewEntry` (sender + `stopped` watch) that exists **exactly while its loop runs**: the handler spawns a loop only when it inserts a new entry, and the loop retires (removes its entry) under the same map lock once its last client is gone. Never decide on `receiver_count() == 1` — that raced with an exiting loop (two loops polling one camera, or a new client getting the dying loop's end-of-stream).
- The loop checks *before every poll* that its entry is still the registered one, so a disconnect stops it immediately. `disconnect_camera` removes the entry, then **waits (≤ 3 s) for the loop's `stopped` signal before calling the backend's `disconnect`**: an in-flight frame poll must never overlap the session teardown. Covered by `tests/liveview.rs` (mock backend).
- `EDS_ERR_OBJECT_NOTREADY` (0x0000A102) during frame capture is skipped (continue), not fatal.
- **A stream is only closed when the camera is gone for good** — i.e. it no longer appears in its backend's `list_devices` (checked every ~2 s once polls have been missing for ~1.5 s), or the loop's sender was replaced/removed (explicit disconnect, reconnect). Latency, a stalled pipeline or repeated backend errors never end the stream, however long they last.
- Placeholders (`static/assets/nosignal.jpg`, `endofstream.jpg`): "no signal" is shown **only before the first frame ever** (after a ~2 s warm-up grace); once a frame has arrived, a gap keeps re-sending the last real frame (heartbeat-paced, so late subscribers get it) and "no signal" is never shown again. "End of stream" is the terminal frame, sent only when the stream actually ends as above (composited onto a canvas matching the last frame's resolution), followed by the closing `--frame--` boundary.
- The route checks `is_connected` via `spawn_blocking` **before** sending any HTTP headers — returns 409 if not connected.
- Broadcast buffer capacity: 4 frames (drops old frames if clients are slow).
- No frames are ever written to disk — everything is in-memory and streamed directly.

### Photo capture
- `POST /cameras/{id}/capture` returns the raw JPEG bytes directly in the HTTP response body.
- Response headers: `Content-Type: image/jpeg`, `Content-Length: <size>`.
- No base64, no JSON wrapper — raw binary only.
- Only JPEG output is supported for now (no RAW/CR3).
- **Frame averaging**: the optional `?frames=N` query parameter captures N consecutive shots and averages them pixel by pixel (random sensor noise cancels out; noise sigma drops by sqrt(N)). Default / absent / malformed / `0` → `1` (averaging disabled, the camera's JPEG is returned untouched — no re-encode), capped at `MAX_AVERAGING_FRAMES` = 20. The burst and the merge run in a single `spawn_blocking` (shots must be consecutive on the same session). Frames of differing sizes abort with 500 (`frame size inconsistency`); the merged image is re-encoded at JPEG quality 95. Logic + unit tests in `src/camera/averaging.rs` (`parse_frame_count`, `average_frames`), shared with the WebAssembly build.

### HTTP layer
- Framework: `axum` (not actix-web).
- The server binds to `127.0.0.1` by default (loopback); the `--expose` flag binds `0.0.0.0` (LAN). `BIND_ADDR` overrides on any platform (highest precedence). See `resolve_bind_addr()` / `parse_args()` in `lib.rs`.
- **`expose` is honoured on every platform, Android included** — the caller decides (`--expose`, or the `expose` argument of the `startServer` JNI call); only the *default* differs, `parse_args()` turning it on for Android. `resolve_bind_addr` keeps the `BIND_ADDR` override and delegates the mapping to `bind_addr_for`, which is unit-tested (env-free, so it cannot race the other tests).
- **Binding is split from serving**: `bind_server(ServerConfig) -> BoundServer` builds the backends, the router and the listener, then `BoundServer::serve()` / `serve_with_shutdown()` runs it. The caller therefore learns the real `addr` before the first request — the requested port may be taken, in which case the OS picks one. `run_server()` (CLI) and the Android `startServer` JNI call are both thin wrappers over this.
- `shutdown::set_backends()` re-arms the one-shot teardown latch, because Android starts and stops the server repeatedly inside one process and each stop must release the SDKs again.
- Every route is wrapped by `auth::auth_middleware` (a `.layer()` on the whole router), so all endpoints — including `/`, `/health`, `/cameras`, and `/peers` — require the bearer token.
- All routes must be registered explicitly; no catch-all wildcards unless intentional.
- JSON is the response format for all non-binary endpoints.
- State changes (connect, disconnect) use `PUT` — they are idempotent.
- The device ID is always in the URL path, never in the request body.

### Current routes
```
GET  /                               — web UI (embedded HTML, served from binary via include_str!)
GET  /health                         — healthcheck JSON
GET  /cameras                        — list all devices across all active backends (includes connected: bool)
PUT  /cameras/{id}/connect           — open a session with a device
PUT  /cameras/{id}/disconnect        — close a session with a device
GET  /cameras/{id}/parameters        — list all parameters with current value, allowed options, and disabled flag (requires connected)
PUT  /cameras/{id}/parameters        — set a parameter value (requires connected)
GET  /cameras/{id}/liveview          — MJPEG stream (requires connected, returns 409 if not)
POST /cameras/{id}/capture           — capture a JPEG photo, returns raw bytes (requires connected)
                                       ?frames=N averages N consecutive shots to cut noise (default 1, invalid 1, max 20)

# Remote backend only (feature `backend-remote`)
GET    /peers                        — list registered peers (returns id, url, token — token surfaced for the local UI)
POST   /peers                        — register a peer { url, token? }; validates the peer's /health first (502 if unreachable, wrong token, or not a toucan instance), so dead peers are never stored. Idempotent per URL, returns 201
DELETE /peers/{id}                   — remove a peer (204, or 404 if unknown)
```

### Web UI
- Single-page HTML embedded in the binary via `include_str!("../static/index.html")`.
- Source file: `static/index.html` — no external assets, everything inline.
- Features: camera list with connected badge, connect/disconnect buttons, collapsible parameters panel, live view toggle.
- Auto-refreshes camera list every 5 seconds.

### AVFoundation backend (macOS webcams)

- Source: `src/backends/avfoundation/bridge.m` (Objective-C) + `src/backends/avfoundation/mod.rs` (Rust actor).
- Build: `build.rs` compiles `bridge.m` with `cc` and links `AVFoundation`, `CoreMedia`, `CoreVideo`, `CoreImage`, `Foundation`, `IOKit` frameworks.
- **The macOS build must declare `MACOSX_DEPLOYMENT_TARGET`** (`11.0`, set on the `build-macos` job — arm64 macOS does not exist before Big Sur). Unset, the compiler assumes the *build* machine's OS, so every API looks unconditionally present: a symbol introduced by a newer macOS is referenced strongly instead of `weak_import`, and the `@available` guard written around it never runs. dyld then aborts at launch on an older machine — observed on macOS 12.7 as `Symbol not found: _AVCaptureDeviceTypeExternal` (macOS 14+), which `bridge.m` *does* guard. CI runners always track the newest macOS, so this is invisible there: `bridge.m` is therefore compiled with `-Werror=unguarded-availability`, and `scripts/macos-check-min-version.sh` asserts every Mach-O we ship records that floor (vendor runtimes are only reported, their minimum being the vendor's).

#### Parameter reading
- Parameters are enumerated via **CoreMediaIO (CMIO)**: `wc_get_parameters` walks CMIO feature-control objects owned by the device.
- Ranges are read with `kCMIOFeatureControlPropertyNativeRange` / `kCMIOFeatureControlPropertyNativeValue` — these are read-only on most UVC cameras' CMIO drivers (that is fine, we only read).
- `exposure_time_absolute` values from CMIO `NativeValue` are already in 100µs units (same as UVC) for UVC cameras. No scaling is applied.
- Auto/manual toggles (exposure, white balance) are read via `kCMIOFeatureControlPropertyAutomaticManual`.

#### Parameter writing — IOKit direct UVC
- **Do NOT write via CMIO** (`kCMIOFeatureControlPropertyNativeValue`). On typical UVC webcams macOS marks this property as non-settable (`CMIOObjectIsPropertySettable` → false). Any write returns `kCMIOHardwareIllegalOperationError` (0x6E6F7065 = `'nope'`).
- **Do NOT call `[AVCaptureDevice lockForConfiguration]` + set `exposureMode`/`whiteBalanceMode`** inside `wc_set_parameter`. This permanently locks the AVFoundation mode and breaks subsequent CMIO reads.
- Writes go through **IOKit direct UVC `SET_CUR` requests** (`IOUSBDevRequest`, `bmRequestType=0x21`, `bRequest=0x01`).
- At `wc_open_session`: parse the uniqueID to extract the USB locationID, find the `IOUSBDevice` in the IOKit registry, parse the config descriptor to locate the VideoControl interface number + Processing Unit ID + Camera Terminal ID, then call `USBDeviceOpen`.
- **`USBInterfaceOpen` normally fails with `kIOReturnExclusiveAccess` (`0xE00002C5`)** — the system's UVC driver owns the interface while the capture session streams — and the code carries on, because class requests usually still pass through the interface object. **Usually, not always**: a Sony body in USB-streaming mode (vendor `0x054c`) accepts that and then never completes a `SET_CUR`, answering `kIOUSBTransactionTimeout` (`0xE0004051`). So every transfer goes through `ControlRequestTO` with a 250 ms bound (`UVC_CONTROL_TIMEOUT_MS`): plain `ControlRequest` blocks ~5 s, on the single `webcam-macos` actor thread, which stalls live view and parameter reads for the whole backend.
- **A failed write must not be reported as an unknown parameter.** `wc_set_parameter` returns a `WC_SET_*` code (`bridge.h`) plus the transfer's `IOReturn` in `out_status`; `set_outcome` in `mod.rs` maps only `WC_SET_UNKNOWN_KIND` to `CameraError::NotSupported` — which the route renders as "unknown parameter type" — and everything else to a `CameraError::Backend` message naming the control and decoding the status (`describe_io_return`), so "the camera refused this control" (`kIOUSBPipeStalled`), "the camera never answered" (timeout) and "no UVC access at all" stay distinguishable. Reads go through CMIO and keep working without UVC access, which is why a parameter can be listed and still be unwritable.
- At `wc_close_session` / dealloc: call `USBDeviceClose` + `Release`.

#### AVFoundation uniqueID format (USB cameras)
- Format: `"0x"` + up to 16 hex chars (leading zeros omitted) encoding `locationID(32) | vendorID(16) | productID(16)`.
- Example: `"0x130000046d082d"` → locationID=`0x00130000`, vendorID=`0x046d` (Logitech), productID=`0x082d`.
- Parse with `NSScanner scanHexLongLong`, then `locationID = (uint32_t)(combined >> 32)`.
- Minimum valid length is 10 chars (`"0x"` + 8 hex). Built-in cameras have a different format and will skip UVC silently.

#### UVC control table
| kind | unit | selector | size |
|---|---|---|---|
| backlight_compensation | PU | 0x01 | 2 |
| brightness | PU | 0x02 | 2 |
| contrast | PU | 0x03 | 2 |
| gain | PU | 0x04 | 2 |
| hue | PU | 0x06 | 2 |
| saturation | PU | 0x07 | 2 |
| sharpness | PU | 0x08 | 2 |
| white_balance_temperature | PU | 0x0A | 2 |
| white_balance_mode | PU | 0x0B | 1 |
| exposure_mode | CT | 0x02 | 1 (0→1=manual, 1→8=aperture priority) |
| exposure_time_absolute | CT | 0x04 | 4 (100µs units) |
| zoom_absolute | CT | 0x0B | 2 |

### Windows webcam backend (Media Foundation + DirectShow)
- Source: `src/backends/webcam_windows/mod.rs`, one STA actor thread (`webcam-windows-sdk`) that pumps Windows messages. Media Foundation (`IMFSourceReader`) for regular webcams; DirectShow (native IDs prefixed `ds|`, custom sink filter) for devices MF does not expose.
- **Sessions must release the camera when they end**, or the next connect opens a device the process still holds and live view never starts. MF: `close_device` drops the reader, `Shutdown`s the source, then `ShutdownObject`s the activate (which caches the source). DirectShow: `ds_teardown` stops the graph and `RemoveFilter`s both filters — our sink holds the graph from `JoinFilterGraph` and the graph holds our sink, so merely dropping the graph leaks the whole graph, capture filter included. Error paths of `connect` tear down too.
- **The photo-stream probe (`probe_photo_stream`) uses its own activate**, shut down before the live-view source is opened: an MF device activate returns the same cached source to every `ActivateObject` caller, so a capture engine built on the reader's activate initialized on — and on release tore down — the live-view source.
- **A failed source reader is reopened in place** (`reopen_device`, at most once per `REOPEN_INTERVAL`, keeping the chosen format): after a `ReadSample` error or `MF_SOURCE_READERF_ERROR` MF never delivers another sample, while the source still looks alive. A device that cannot be reopened is dropped so it reports disconnected.

### Camera2 backend (Android)
- Source: `src/backends/camera2_android/bridge.c` (NDK Camera2 + Media NDK) + `src/backends/camera2_android/mod.rs` (Rust actor over `std::sync::mpsc`, like the other native backends).
- `backend_id()` is `"camera2-android"`. Compiled only for `target_os = "android"`, gated behind `backend-camera2-android`.
- Build: `build.rs` compiles `bridge.c` with the NDK clang toolchain (needs `ANDROID_NDK_HOME`/`NDK_HOME`, API level 24+) and links `camera2ndk`, `mediandk`, `android`, `log`.
- **NDK metadata rects are `(left, top, width, height)`, not the Java `Rect`'s `(left, top, right, bottom)`** — `NdkCameraMetadataTags.h` states it per tag ("The data representation is int[4], which maps to (left, top, width, height)"), for `ACAMERA_SENSOR_INFO_ACTIVE_ARRAY_SIZE` and `ACAMERA_SCALER_CROP_REGION` alike. Zoom is a `SCALER_CROP_REGION` write (chosen over `ACAMERA_CONTROL_ZOOM_RATIO`, which needs API 30), and sending right/bottom there made the driver read them as a width/height: the crop became `W(1+1/z)/2` wide starting at `(W-W/z)/2`, i.e. always flush against the sensor's right/bottom edge, so zooming drifted into that corner instead of staying centred and the effective factor was `2z/(z+1)` — 1.33× when asking 2×, never past 2× however far the slider went. Verify any rect against the header before trusting the Java convention.
- The crate is built as a `cdylib` loaded by the Kotlin `CameraServerService` via JNI. The entry points live in `lib.rs` (`android_jni` module) and use the `jni` crate (Android-only dependency) — never hand-written `JNIEnv` vtable offsets.
- On Android the bind address is chosen per start via `startServer(..., expose)`: `true` → `0.0.0.0` (other devices on the network can reach the API), `false` → `127.0.0.1` (only apps on the phone itself). `BIND_ADDR` still overrides. The **app always passes `expose = true`** — a phone server exists to be driven from another device, so the choice is not worth a control on screen; it stays in the API for embedders that want loopback only. The pairing token is supplied from Kotlin via `setToken()` and can change while running.

#### Orientation (`src/camera/rotation.rs`)
- Android cameras move with the device, so the backend straightens what it hands out. The angle is the NDK's own reference formula (`NdkCameraMetadataTags.h`, `getJpegOrientation`): `(sensor_orientation + device_orientation) % 360`, with `device_orientation` negated for a front lens and rounded to a quarter turn. `ACAMERA_SENSOR_ORIENTATION` / `ACAMERA_LENS_FACING` are read once at `ac_open_session`; the device orientation is a process-global `AtomicI32` fed by `setDeviceRotation`.
- Exposed as `ParameterType::RotateAuto` (`rotate_auto`), a boolean **on by default**. It is pure Rust state in `SessionHandle` — no Camera2 property backs it — so `get_parameters` appends it and `set_parameter` intercepts it before reaching the bridge.
- **Live view is free**: the rotation is folded into the C bridge's YUV→RGB conversion (`rotated_index`), which writes every pixel anyway — only the destination address changes. `ac_capture_frame` reports the dimensions *after* rotation.
- **Stills** go through `ACAMERA_JPEG_ORIENTATION` on the capture request. The spec lets the HAL either turn the pixels or merely write an EXIF tag, with no way to ask in advance, so `residual_rotation` inspects the result: the JPEG's `SOF` marker for the real dimensions (`AImage_getWidth`/`getHeight` are documented **not** to reflect a HAL rotation) plus the EXIF `Orientation` tag. Whatever is left is done by `rotate_jpeg`.
- `rotate_jpeg` **never crops**. It first tries `rotate_jpeg_lossless` (jpegtran's `jtransform_*`, DCT-domain: coefficients permuted, no IDCT/DCT, no quality loss) with `perfect = 1, trim = 0` — so libjpeg refuses rather than shaving up to 15 px off an edge. When it refuses it falls back to decode → rotate → re-encode at quality 95, which keeps every pixel. Whether a rotation is exact depends on the angle: 4000×3000 at 4:2:0 has a 16 px MCU and 3000 is not a multiple of 16, so 270° stays lossless while 90° and 180° re-encode. Measured on a real 4000×3000 still: ~100 ms lossless, ~165 ms re-encoded.
- **libjpeg is driven from C (`src/camera/jpeg_rotate.c`), never through `mozjpeg-sys`'s FFI from Rust.** Two independent reasons, both found the hard way. First, **`mozjpeg-sys` 2.2.3's `jpeg_transform_info` does not match the `transupp.h` it vendors**: the Rust definition is missing `drop_ptr`, `drop_coef_arrays`, `drop_width` and `drop_height`, so it is 96 bytes where C expects 120. `jtransform_request_workspace` then writes `num_components` / `workspace_coef_arrays` / `output_*` / `iMCU_*` at C's offsets, i.e. 24 bytes past the end of the Rust local, smashing the stack slots next to it — which showed up as `JERR_BAD_VIRTUAL_ACCESS` once the corrupted coefficient pointer reached `jpeg_write_coefficients`. Silent on x86 (the overwritten slots happened not to matter), fatal on Android. Never `mem::zeroed()` a libjpeg struct from those bindings; use the real header. Second, libjpeg reports a fatal error by calling `error_exit`, which must not return — the only legal way out is `longjmp`, which Rust cannot do. Panicking from `error_exit` instead (even with mozjpeg-sys's `unwinding` feature and `catch_unwind`) looks like it works and does not: the unwind crosses libjpeg's frames with its memory pools half-built, the following `jpeg_destroy_*` corrupts the heap, and the process dies in whatever allocates next. Observed on Android as a `JERR_BAD_VIRTUAL_ACCESS` during a transform followed by a SIGSEGV inside an unrelated JPEG decode one call later. The shim wraps the whole pipeline in one `setjmp` and returns `TC_ROTATE_OK` / `NOT_EXACT` / `FAILED`.
- **Set `JINT_COMPRESS_PROFILE` to `JCP_FASTEST` before `jpeg_copy_critical_parameters` / `jpeg_set_defaults`** — the former calls the latter internally, and mozjpeg's defaults turn a rotation into a full recompression: progressive output plus Huffman optimisation, 1.5 s instead of 100 ms on a 12 Mpx still, and a baseline camera JPEG silently becoming progressive.
- The re-encode path decodes with the `image` crate (`zune-jpeg`, ~55 ms on 12 Mpx) but **encodes with libjpeg-turbo** via `tc_encode_rotated_rgb`: the encoder is where the time goes (263 ms of a 350 ms round trip with the pure-Rust encoder, against 164 ms total through libjpeg-turbo, before NEON). The rotation is folded into the scanline gather, so no second full-size buffer is ever materialised.
- `mozjpeg-sys` is pulled in by the `jpeg-rotate` feature (implied by `backend-camera2-android`) with `default-features = false` + `jpegtran` + `with_simd`: no cmake, and no nasm — `with_simd` enables the NEON kernels on ARM and degrades to scalar by itself where the assembler it needs is missing (x86 wants nasm), so it never breaks a build. `nasm_simd` stays off for that reason, `unwinding` because the FFI it protects is no longer used.
- **Link order matters twice.** A static archive only resolves symbols for objects placed before it, and Cargo puts a dependency's native library ahead of the current crate's — so `build_jpeg_rotate()` has to name mozjpeg *again* after the shim, and `mozjpegsimd<abi>` again after that (mozjpeg's own objects call the SIMD kernels). The abi comes from `DEP_JPEG_LIB_VERSION` and the directory from `DEP_JPEG_INCLUDE`, both published because `mozjpeg-sys` declares `links = "jpeg"`. Symptom when it is wrong: `undefined symbol: jpeg_*` or `jsimd_*_neon` at link time.
- The logic is unit-tested on every platform (`cargo test --features jpeg-rotate`, and again without it for the pure-Rust fallback): a 4×90° round trip asserting bit-identical pixels, a no-crop invariant across MCU-aligned and unaligned sizes, the re-encoded output checked against `image::imageops::rotate90` so the hand-written scanline gather cannot be transposed or mirrored, and a regression test that makes libjpeg fail and then requires the next rotation to succeed.

#### JNI surface (`android_jni`)
| Native method | Signature | Contract |
|---|---|---|
| `startServer` | `(port: Int, token: String, expose: Boolean) -> Int` | Returns the port **actually bound**, or `ERR_RUNTIME` (-1) / `ERR_BIND` (-2) / `ERR_PANIC` (-3). Blocks until the socket is bound, so Kotlin calls it off the main thread. Idempotent: returns the live port if already running. `port <= 0` → default 8040; empty `token` → the one left by `setToken`, else a random one (never an open server); `expose` → `0.0.0.0` vs `127.0.0.1`. **On a running server**: identical `port`/`expose` → untouched, live port returned (a service redelivery is harmless); different `token` → applied in place; different `port`/`expose` → **stopped and rebound**, since the bind address is fixed when the socket opens (connections dropped, camera sessions released). The comparison is against the *requested* port, not the bound one — otherwise a fallback port would rebind on every call. |
| `stopServer` | `()` | Cancels the accept loop, runs `shutdown::run()` (releases the camera sessions) and waits up to 5 s for the server thread. Makes stop → start cycles work in one process. |
| `isServerRunning` | `() -> Boolean` | The real state, not a flag Kotlin maintains. |
| `serverStatusJson` | `() -> String` | JSON: `running`, `port`, `bind_address`, `expose`, `token`, `version`, `instance_id`, `uptime_seconds`, `backends`, `last_error`. Cheap (all in memory) so the UI can poll it; device enumeration stays on `GET /cameras`. |
| `setDeviceRotation` | `(degrees: Int)` | How the device is currently held, so frames and stills come out upright. Takes `OrientationEventListener`'s raw 0-359 value (**not** `Surface.ROTATION_*`, opposite sign) or its `ORIENTATION_UNKNOWN` (-1), which disables rotation — also the state until the first call. The NDK cannot read the device orientation at all, so this is the only way the native side learns it. One atomic store; `CameraServerService` feeds it from an `OrientationEventListener` with 15° of hysteresis (not `Display.rotation`: a phone server is usually portrait-locked, so that value never moves). |
| `setToken` | `(token: String)` | Updates the pending token and the live one; effective at once on a running server. An **empty token is refused** (the current one is kept): `auth_middleware` compares the presented value to this one, so an empty one would let `?token=` through. Never logged — it is a credential. |

- **Rules**: a JNI function must not let a panic unwind across the FFI boundary (that aborts the whole app), so every entry point wraps its body in `catch_unwind`. Globals are locked through `android_jni::lock`, which recovers from poisoning — there is no process restart to fall back on.
- `@JvmStatic external fun` in the Kotlin `companion object` puts the native methods as `static` on the **outer** class, so the symbols are `Java_com_brickfilms_toucancameraserver_CameraServerService_<name>` with a `JClass` second argument. Verify with `javap -p` + `llvm-nm -D` on the built `.so` after touching either side.
- **`com.brickfilms.toucancameraserver.CameraServerService` is frozen ABI.** JNI short names encode the package and class, and there is no `JNI_OnLoad`/`RegisterNatives` fallback, so renaming or moving that class breaks the `.so` symbols *and* every third-party app embedding `toucan-camera-lib-android.zip` (they must declare the natives under that exact FQN — see `docs/android-embedding.md`). Rename it only together with a deliberate migration.
- The server is **never** started by calling `run_server()` on Android: `startServer` drives `bind_server` directly, so the bound port is reported back instead of being assumed.

#### Android app (`android/`)
- The CI publishes the `.so` on its own as `toucan-camera-lib-android.zip`, next to the app's `.aab`/`.apk`, for other apps to embed the server engine without this app; `docs/android-embedding.md` is their integration contract (symbols, status JSON, manifest). There is deliberately **no** library module / AAR: consumers reimplement the Android layer from `CameraServerService.kt`.
- Gradle project (Compose, Material 3) whose `app/src/main/jniLibs/<abi>/libtoucan_camera.so` is the `cdylib` built by `cargo build --release --target aarch64-linux-android --features backend-camera2-android,backend-remote` (git-ignored — rebuild and copy it after any Rust change).
- `CameraServerService.kt` owns the native server and is the single source of truth: it publishes a `StateFlow<ServerState>` fed by `serverStatusJson()`. The UI renders that state — it must never assume the server is up, nor which port it got.
- **The service API must stay callable from Java** (the server is embedded by other apps, not only by this one): keep `@JvmStatic` on every entry point (`start`, `stop`, `refresh`, `state`, `errorMessage`), `@JvmOverloads` wherever there are default arguments (Kotlin defaults are invisible to Java), results on the `ServerCallback` SAM interface rather than a `suspend fun` or a bare Kotlin function type, and `NotificationText` on the class rather than the companion (so Java writes `CameraServerService.NotificationText`, not `...Companion.NotificationText`). Callbacks fire once, on the main thread. A Java caller cannot collect the `StateFlow`, so `refresh()` has to stay cheap and return the state. After touching this surface, check it with `javap -p` on the compiled class — and ideally by compiling a throwaway Java caller.
- `ServerState.kt` mirrors the status JSON (keep both in sync); `ServerUiState.from()` maps it to the Compose state, adding the `Starting` / `Error` phases the native side does not track.
- `MainActivity` supplies the reachable LAN address (from the Wi-Fi interface — the server binds `0.0.0.0`, which is not displayable) and the port comes from the native status.
- **Permissions are requested one by one, never gated on each other.** `CAMERA` is required, `POST_NOTIFICATIONS` (Android 13+) is not — but gating the request on the camera being missing meant notifications were never asked for again once the camera was granted, and the foreground notification then silently never appears (`startForeground` still succeeds). Check with `adb shell dumpsys package <pkg> | grep -A5 "runtime permissions:"`.
- **Notification wording is customizable**, never hardcoded: the defaults live in `res/values/strings.xml` (`notification_title`, `notification_text_starting`, `notification_text_running` with `%1$d` = the bound port, plus the channel name/description) and a host app overrides any of them per run with `CameraServerService.start(ctx, token, port, NotificationText(title = ..., running = ...))`. A null field falls back to its resource. Calling `start()` again on a running server only refreshes the notification (the native start is idempotent), which is how the wording is changed live.

### gphoto2 backend (libgphoto2)
- Source: `src/backends/gphoto2/mod.rs`. Pure Rust over the `gphoto2` crate (libgphoto2 PTP/USB cameras). `backend_id()` is `"gphoto2"`. Compiled only for `target_os = "linux"` / `"macos"`, gated behind `backend-gphoto2`.
- **System dependency**: `libgphoto2` must be discoverable via `pkg-config` (`brew install libgphoto2 pkg-config` / `apt install libgphoto2-dev pkg-config`). The release pipeline instead compiles it from a pinned ref (`scripts/build-libgphoto2.sh`), and on macOS its own deps too — libltdl, libusb, libexif via `scripts/build-macos-deps.sh`, once per arch of the universal binary. Those deps used to come from Homebrew, including an Intel Homebrew at `/usr/local` under Rosetta for the x86_64 slice; Homebrew 7.0.0 (2026-09) moved macOS x86_64 to Tier 3 (no Intel bottles, installer refuses on x86_64), which killed that path for good. Homebrew is still used on macOS for the **build tools** (autoconf/automake/libtool/pkg-config/gettext), always from the arm64 prefix — `build-libgphoto2.sh` hardcodes `/opt/homebrew` because an x86_64 process can exec those arm64 tools and the aclocal macros are arch-independent. `GP_LIBLTDL` has no `.pc` file and would otherwise autodetect `brew --prefix` (the wrong arch for the Intel slice), so the workflow passes `LTDLINCL` / `LIBLTDL` explicitly. Linked dynamically and **not bundled** — end users need libgphoto2 installed at runtime (like libusb on Linux). No actor thread: the `gphoto2` crate's `Camera`/`Context` are `Send + Sync` and serialize per-camera calls internally; open handles live in an `Arc<Mutex<HashMap>>`.
- **Coexistence with the Canon EDSDK backend**: when `backend-canon` is also compiled in, it owns Canon bodies (native EVF live view + zoom/pan/tilt, full property set). The gphoto2 backend hides Canon models via `owned_by_other_backend(model)` = `cfg!(feature = "backend-canon") && model.to_lowercase().starts_with("canon")`, filtering `list_devices` and guarding `connect`, so the same camera never appears under both backends nor has the two drivers contend for USB. Without `backend-canon`, gphoto2 handles Canon too.
- **Locale**: libgphoto2 localizes choice labels via gettext (e.g. French "Automatique"/"pose longue", decimal "0,5"). `GPhoto2Backend::new()` sets `LC_ALL=C` before the first gphoto2 call so labels and numeric formatting are stable English/ASCII (and option `value`s round-trip consistently to `set_choice`). Value classification is still locale-independent as defence (see below).
- **Vendor config-key names**: cameras name the same logical parameter differently (Nikon's aperture is `f-number`, Canon's is `aperture`). `CONFIG_KEYS` is the single source of truth mapping every known key → `ParameterType`; reads use `param_type_for(key)`, writes probe **every** key of the type (`config_keys_for`) against each widget kind (`widget_for::<W>`). Never write a single hardcoded key — that silently breaks writes on the vendors using the other spelling.
- **On/off properties** come as a `Toggle` widget on some drivers and as a two-choice `On`/`Off` radio on others; both are exposed as our `Boolean` kind (`on_off_choice`), and `set_parameter` translates the client's `"true"`/`"false"` back to the camera's own choice.
- **Errors keep libgphoto2's message** (`CameraError::Backend`, e.g. "Could not claim the USB device", "Camera is busy") instead of collapsing to `SdkError(0)`.
- **Parameter curation** (in `walk_widget` + `get_parameters`), mirroring the Canon backend's intent:
  - ISO is split into an `IsoAuto` boolean + an `Iso` selector; `Iso` is `disabled` when auto is on. Two families: Canon folds an "Auto" entry into the ISO list (detected as the only non-numeric choice — `auto_iso_choice`), Nikon keeps the list concrete and exposes a separate `autoiso` widget. When the toggle is a separate widget, `reconcile_iso_auto` disables the ISO selector after the whole tree is walked.
  - Duplicate parameter types are dropped, keeping the first (Nikon exposes both `focusmode` and `focusmode2`).
  - Driving `manualfocusdrive` requires the body to be in live view, so `set_parameter` takes a preview frame first (`capture_preview`) before a `Focus` write. A body can advertise the widget and still be unable to execute it — libgphoto2 builds it from the PTP ops the camera *claims* to support, and the Nikon Z5 II answers "not in live view" (a bare `GP_ERROR`) to every drive command even while streaming. Nothing in the config tree distinguishes it up front, so `get_parameters` asks the camera: `focus_drive_works` drives the motor by one step (the smallest possible move, invisible in the preview) the first time the parameter would be exposed, caches the verdict per device in `focus_drive`, and hides `Focus` when the body refuses. Only range-widget bodies (Nikon) are probed — a Canon radio has no neutral step to send, so those are taken at their word and `drive_focus` records a refusal if one ever comes. Only an outright refusal counts (`ErrorKind::Other` / `NotSupported`); "focus at limit" or a busy error mean the motor works.
  - Shutter speed drops the bulb entry — detected as the only choice with no digit (`is_real_shutter_speed`).
  - Image quality drops RAW / RAW+JPEG / cRAW formats (`is_jpeg_format`), since capture is JPEG-only.
  - `select`/`range_select` parameters with fewer than two options are hidden (no real choice — e.g. exposure compensation in Manual mode).
  - Read-only widgets are skipped. Config-key name → `ParameterType` mapping is in `param_type_for`; the reverse (for `set_parameter`) is `config_key_for`.
- **Handles are `Arc<gphoto2::Camera>` and `disconnect` closes synchronously** (`close_camera`): the session only ends (`gp_camera_exit`) when the last clone drops, and an in-flight preview or keep-alive holds one — so `disconnect` waits for sole ownership before dropping it. Otherwise a fast reconnect opened a second handle while the old one was alive, and its late `gp_camera_exit` closed the new session / left the viewfinder. `connect` and `disconnect` are serialized by `lifecycle`.
- **Keep-alive**: Canon bodies refuse to have `autopoweroff` disabled (PTP `0x2019` Device Busy), so a background `gphoto2-keepalive` thread (`spawn_keepalive`) pings every connected camera every 30 s via `camera.config()` — any PTP activity resets the body's idle timer (the EOS Utility trick), preventing it from sleeping and vanishing mid-session.
- **Live view / capture**: `get_live_view_frame` uses `capture_preview()` (no shutter actuation); `capture_photo` uses `capture_image()` + in-memory download (JPEG only — make sure the body is in a JPEG image-quality mode).
- **Curation lives in `curation.rs`, not `mod.rs`**: everything that turns a widget into `CameraParameter`s (`leaf_params`, `curate`, `CONFIG_KEYS`, the auto/bulb/RAW heuristics) works on a backend-neutral `Leaf` (`Choice` / `Range` / `Toggle`) and depends only on `crate::camera`. `mod.rs` converts `gphoto2::Widget` → `Leaf`; the WebAssembly build converts its own JSON config tree → `Leaf` and `#[path]`-includes the same file. Keep it free of the `gphoto2` crate, `std::env`, threads and I/O, or the wasm build breaks.
- Unit tests for the pure logic (key mapping, the auto/bulb/RAW heuristics incl. localized labels) live in `curation.rs`; the USB/dedup ones stay in `mod.rs`. Run with `cargo test --features backend-gphoto2` (and `cargo test --manifest-path wasm/Cargo.toml`, which runs the curation tests too).

### WebAssembly build (`wasm/`)
- The camera API in a browser page: a standalone crate (`wasm/Cargo.toml`, its own `[workspace]`, **not** a feature of the server crate — tokio/axum/the SDKs never reach wasm32) exposing `ToucanServer` via wasm-bindgen. Backends: `webcam-browser` (`getUserMedia`) and `gphoto2` (libgphoto2 compiled with Emscripten, over WebUSB). See `wasm/README.md`.
- **Shared sources, not copies**: `wasm/src/lib.rs` `#[path]`-includes `src/camera/types.rs` (data model), `src/camera/averaging.rs` (`?frames=N`) and `src/backends/gphoto2/curation.rs`. Those files must stay dependency-light (base64/serde/thiserror/image only) and platform-neutral; a server-only need goes elsewhere. Their `#[cfg(test)]` modules run in both crates.
- `WebBackend` (`wasm/src/backend.rs`) is `CameraBackend` made async (boxed `!Send` futures, `RefCell` state — a page is single-threaded). `wasm/src/api.rs` mirrors `routes/cameras.rs`: same paths, bodies, status codes and error strings, unit-tested against a fake backend. Keep the two in sync when a route changes. Live view is the one route served differently: the router answers `LiveView { id }` and `js/toucan.js` assembles the MJPEG stream from `liveViewFrame()` polls.
- **Two wasm modules, one page**: Emscripten and wasm-bindgen output cannot be linked together, so libgphoto2 (`wasm/gphoto2/out/toucan_gphoto2.{mjs,wasm}`) and the Rust crate meet in JS (`js/gphoto2-bridge.js`), passing plain data only. `toucan_gphoto2.cpp` returns `{ error, code }` instead of throwing (the module builds without `-fexceptions`; `code` is libgphoto2's result code, used for the focus-drive refusal check).
- **Asyncify allows one suspended call per module**: every call into the libgphoto2 module goes through the bridge's queue — **even synchronous getters** (`libgphoto2Version`, `enableDebugLog`): entering the module while another call is suspended corrupts it and the pending promise never resolves (an intermittent startup hang, seen with the page's `diagnostics()` racing `version()`), and every embind function that may touch USB is bound with `emscripten::async()`. `Session::close()` must be awaited before `delete()` — the C++ destructor must not do I/O.
- **libgphoto2 build** (`wasm/gphoto2/Makefile`, run in the `emscripten/emsdk:3.1.73` image by `build.sh`): **upstream libgphoto2, unpatched, at the `LIBGPHOTO2_REF` of `.github/workflows/build.yml`** — the Makefile reads it from there, so the browser and the native releases always build the same libgphoto2; never vendor a patch or point at a fork. Plus libusb 1.0.27 (its WebUSB backend), libltdl, ptp2 camlib only.
  - **Plugin discovery without dlopen**: libptp2.a / libusb1.a are linked as plain archives, and `toucan_gphoto2.cpp` (`kPreloaded`, `ensure_plugins`) registers a hand-written libltdl preload table + writes `.la` stubs (`old_library='libptp2.a'`) into MEMFS dirs that `CAMLIBS`/`IOLIBS` point at. Not libtool's `-dlpreopen`: on Emscripten (an OS libtool doesn't know, `need_lib_prefix=unknown`) it names every symbol `lib<sym>` and libltdl never finds `camera_id`. The table **must start with `{"@PROGRAM@", NULL}`**: a handle is the whole list and `vm_sym` skips its first two entries. Adding a camlib = add its archive to the link and its three entry points to the table (they would clash by name — at that point prefix them in the table with `<module>_LTX_`, which libltdl tries first, and keep the plain names unique).
  - `diagnostics()` must report > 0 models (2468 for the pinned ref) — a regression check for the above; `?debug` on the test page enables libgphoto2's log.
  - **`-pthread` on every library** (`COMMON_FLAGS`): libusb's WebUSB backend waits with `Atomics.waitAsync` on the heap even single-threaded (1.0.27 → 1.0.29), so shared memory is mandatory and objects cannot mix; pages need COOP/COEP.
  - Gotchas met: the final link must use **libgphoto2's own generated `libtool`** (the system one compiles helper C with host `gcc`); configure's libltdl check must not be given a `.la` path (it link-tests with raw `emcc`); tarballs are downloaded to a file before `tar xf` (tar cannot detect compression on stdin).
- The webcam bridge applies writes as `advanced` constraints (Chrome rejects `exact` for image-capture constraints like `exposureTime`) and then **reads `getSettings()` back**: an advanced constraint the camera cannot honour is silently skipped, so a value that did not stick is reported as an error. Fractional constraints (zoom 0.1, focus distance in metres) are scaled by a power of ten to fit the integer `Range` model (`scale_for`).
- Test locally: `wasm/build.sh && node wasm/serve.mjs` → `http://localhost:8080/` (test page). Headless check: Chromium with `--use-fake-device-for-media-stream --use-fake-ui-for-media-stream` exercises the whole webcam path; the fake device only supports manual exposure/focus.

## Canon SDK
- SDK files live in `external/EDSDK/` (git-ignored).
- Windows 64-bit library: `external/EDSDK/EDSDKv132010W/Windows/EDSDK_64/Library/EDSDK.lib`
- Windows 64-bit DLL: `external/EDSDK/EDSDKv132010W/Windows/EDSDK_64/Dll/EDSDK.dll`
- **Official API documentation (PDF)**: `external/EDSDK/EDSDKv132010W/Document/EDSDK_API_EN.pdf`
- **Header files** (property IDs, enums, structs): `external/EDSDK/EDSDKv132010W/Windows/EDSDK/Header/`
- `build.rs` links the SDK library and copies the DLLs to the build output directory automatically.
- Always verify property IDs, error codes, and struct layouts against the header files or PDF before implementing.

## File structure
```
src/
  main.rs             — binary entry point (macOS CFRunLoop pump; #[tokio::main] elsewhere)
  lib.rs              — bind_server/BoundServer, run_server, build_backends,
                        build_router, Android JNI entry points (android_jni)
  auth.rs             — bearer-token auth middleware (Authorization header or ?token=)
  camera/
    mod.rs            — CameraBackend trait (re-exports types.rs)
    types.rs          — DeviceId, DeviceInfo, CameraError, CameraParameter,
                        ParameterOption (shared with wasm/)
    averaging.rs      — ?frames=N frame averaging (shared with wasm/)
    rotation.rs       — device-orientation angle maths, JPEG SOF/EXIF inspection,
                        lossless (DCT) rotation + never-cropping re-encode fallback
    jpeg_rotate.c     — libjpeg pipeline behind a setjmp (jpeg_rotate.h): lossless
                        transform + rotating RGB encoder; see the Orientation section
  backends/
    mod.rs            — feature-gated module declarations
    canon/
      mod.rs          — FFI bindings + impl CameraBackend for CanonBackend
                        (actor pattern, SDK thread, code→label decode tables)
    sony/
      mod.rs          — Sony CrSDK backend (actor pattern): FFI to the C++ bridge,
                        property code↔ParameterType mapping, label decode tables
      bridge.cpp      — flat C shim over the async C++ CrSDK (IDeviceCallback,
                        blocking connect/capture), bridge.h + README.md
    gphoto2/
      mod.rs          — libgphoto2 backend (PTP/USB cameras): widget → Leaf,
                        LC_ALL=C labels, keep-alive thread, Canon deferral to EDSDK
      curation.rs     — param curation on backend-neutral leaves (shared with wasm/)
    webcam_windows/
      mod.rs          — MediaFoundation + DirectShow backend (Windows webcams)
    webcam_macos/
      mod.rs          — AVFoundation/CMIO/IOKit backend (macOS webcams), C bridge in bridge.m
    camera2_android/
      mod.rs          — Camera2 + Media NDK backend (Android), C bridge in bridge.c
    remote/
      mod.rs          — HTTP-proxying backend + MJPEG live-view relay (RemoteBackend)
      peers.rs        — in-memory PeerRegistry shared with the /peers routes
  routes/
    mod.rs
    cameras.rs        — AppState, BackendState, LiveViewSenders, route handlers
    peers.rs          — /peers management handlers (feature backend-remote)
static/
  index.html          — web UI source (embedded in binary at compile time)
android/              — Android app (Gradle, Compose) wrapping the cdylib
  app/src/main/java/com/brickfilms/toucancameraserver/
    CameraServerService.kt — foreground service + JNI surface + ServerState flow
    ServerState.kt         — Kotlin mirror of serverStatusJson()
    MainActivity.kt        — Compose host, LAN address, token persistence
    ui/server/             — ServerUiState + screen and components
wasm/                 — WebAssembly build (browser): Rust crate + JS bridges +
                        libgphoto2/Emscripten build + test page (wasm/README.md)
build.rs              — SDK linking + DLL copy based on active features and target OS
```

## Dependencies
- Prefer well-maintained crates from the axum / tokio ecosystem.
- Do not add a dependency that can be replaced by a few lines of standard library code.
- Pin minor versions in `Cargo.toml` (e.g. `"1"` not `"*"`).

## Testing
- Unit tests live in the same file as the code under test (`#[cfg(test)]` module).
- Integration tests live under `tests/`.
- Every new route must have at least one integration test covering the happy path.
- Backend-specific tests must be gated behind the same feature flag as the backend.
- CI: the `test` job in `.github/workflows/build.yml` runs `cargo test --locked` on Linux twice — with no features, and with every SDK-free feature (`backend-remote,backend-gphoto2,backend-webcam-linux,jpeg-rotate`, libgphoto2 from apt). The vendor-SDK backends (Canon, Sony, Nikon) are only compiled by the build jobs. Every build job `needs: test`, so the builds only start once the tests pass.

## Git
- Commit messages use the imperative mood: "Add Canon live view route", not "Added" or "Adding".
- Never commit secrets, credentials, SDK license files, or local `.env` files.
