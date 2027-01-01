use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex, RwLock};

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use serde_json::json;
use tokio::sync::{broadcast, watch, Mutex};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

use serde::Deserialize;

use crate::camera::rotation::{flip_jpeg, Flip};
use crate::camera::{CameraBackend, CameraError, DeviceId, DeviceInfo, ParameterType};

// ---------------------------------------------------------------------------
// State types
// ---------------------------------------------------------------------------

pub type BackendState = Arc<HashMap<String, Arc<dyn CameraBackend>>>;

/// The running capture loop of one live-view device.
pub struct LiveViewEntry {
    /// Broadcast sender the loop feeds. Wrapped in `Arc` so the loop can tell, by
    /// `ptr_eq`, whether the registered entry is still its own.
    tx: Arc<broadcast::Sender<Arc<Bytes>>>,
    /// Becomes `true` once the loop has returned, i.e. once it will never poll the
    /// camera again. A disconnect waits for it before closing the session, so a
    /// last in-flight frame poll cannot overlap the teardown.
    stopped: watch::Receiver<bool>,
}

/// One running capture loop per live-view device, keyed by the opaque (encoded)
/// device ID. An entry exists exactly while its loop runs: it is inserted with the
/// loop and removed (under this lock) when the loop retires, or by a disconnect.
type LiveViewSenders = Arc<Mutex<HashMap<String, LiveViewEntry>>>;

/// Opaque device IDs with a capture currently in flight.
///
/// A capture monopolizes its camera's serialized backend channel for the whole
/// exposure + download (up to 30 s on Canon). While it runs, `list_devices`,
/// `is_connected` and `get_live_view_frame` for that device queue behind it and
/// appear to stall. This set lets the `/cameras` listing and the live-view loop
/// distinguish "capturing, so tolerate the stall" from a real disconnect.
type CapturingSet = Arc<StdMutex<HashSet<String>>>;

/// Last successful `list_devices` result per backend id. Used to keep a camera
/// visible in `/cameras` when its backend times out *because* a capture is
/// holding the channel, instead of dropping it (which the UI reads as
/// "disconnected").
type DeviceListCache = Arc<StdMutex<HashMap<String, Vec<DeviceInfo>>>>;

#[derive(Clone)]
pub struct AppState {
    pub backends: BackendState,
    pub live_views: LiveViewSenders,
    /// Opaque device IDs with an in-flight capture (see [`CapturingSet`]).
    pub capturing: CapturingSet,
    /// Per-backend last-known-good device list (see [`DeviceListCache`]).
    pub device_cache: DeviceListCache,
    pub token: Arc<RwLock<String>>,
    /// Unique ID generated once at startup, exposed in `/health` so peers can
    /// detect self-registration attempts.
    pub instance_id: Arc<String>,
    /// Shared peer registry, also held by the remote backend.
    #[cfg(feature = "backend-remote")]
    pub peers: Arc<crate::backends::remote::PeerRegistry>,
}

impl axum::extract::FromRef<AppState> for BackendState {
    fn from_ref(state: &AppState) -> Self {
        state.backends.clone()
    }
}

/// Marks an opaque device ID as capturing for its lifetime, removing it on drop
/// (including on error or panic) so a failed capture can never wedge the device
/// in the "capturing" state forever.
struct CaptureGuard {
    set: CapturingSet,
    id: String,
}

impl CaptureGuard {
    fn new(set: CapturingSet, id: String) -> Self {
        if let Ok(mut s) = set.lock() {
            s.insert(id.clone());
        }
        Self { set, id }
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        if let Ok(mut s) = self.set.lock() {
            s.remove(&self.id);
        }
    }
}

/// True if the given opaque device ID currently has a capture in flight.
fn is_capturing(capturing: &CapturingSet, opaque_id: &str) -> bool {
    capturing
        .lock()
        .map(|s| s.contains(opaque_id))
        .unwrap_or(false)
}

/// True if any opaque ID currently capturing belongs to `backend_id`.
fn backend_has_capture(capturing: &CapturingSet, backend_id: &str) -> bool {
    capturing
        .lock()
        .map(|s| {
            s.iter().any(|oid| {
                DeviceId::decode(oid)
                    .map(|d| d.backend == backend_id)
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

impl AppState {
    pub fn new(
        backends: BackendState,
        token: Arc<RwLock<String>>,
        instance_id: Arc<String>,
        #[cfg(feature = "backend-remote")] peers: Arc<crate::backends::remote::PeerRegistry>,
    ) -> Self {
        Self {
            backends,
            live_views: Arc::new(Mutex::new(HashMap::new())),
            capturing: Arc::new(StdMutex::new(HashSet::new())),
            device_cache: Arc::new(StdMutex::new(HashMap::new())),
            token,
            instance_id,
            #[cfg(feature = "backend-remote")]
            peers,
        }
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub async fn list_cameras(State(state): State<AppState>) -> Json<Vec<DeviceInfo>> {
    // Query every backend concurrently, each on a blocking thread with a timeout.
    // `list_devices` is a blocking SDK call; running them in parallel means a slow
    // backend can't serialize behind the others, and the timeout means one that is
    // still initializing (e.g. a Nikon SDK warming up) can't stall the listing —
    // it simply appears on a later poll once ready.
    let timeout = std::time::Duration::from_secs(3);

    let tasks: Vec<_> = state
        .backends
        .values()
        .cloned()
        .map(|backend| {
            let cache = state.device_cache.clone();
            let capturing = state.capturing.clone();
            tokio::spawn(async move {
                let backend_id = backend.backend_id().to_string();
                let priority = backend.dedup_priority();
                let listed = tokio::time::timeout(
                    timeout,
                    tokio::task::spawn_blocking(move || backend.list_devices()),
                )
                .await;
                let found = match listed {
                    Ok(Ok(Ok(found))) => {
                        // Fresh result — refresh the cache for this backend.
                        if let Ok(mut c) = cache.lock() {
                            c.insert(backend_id.clone(), found.clone());
                        }
                        found
                    }
                    Ok(Ok(Err(e))) => {
                        eprintln!("[error] failed to list devices from backend: {e}");
                        Vec::new()
                    }
                    Ok(Err(_)) => Vec::new(), // spawn_blocking panicked
                    Err(_) => {
                        // Backend didn't answer in time. If a capture is holding
                        // this backend's channel, that's expected — fall back to
                        // the last-known-good list so the camera stays visible
                        // instead of flickering to "disconnected". Otherwise the
                        // backend is genuinely slow/absent this round: drop it.
                        if backend_has_capture(&capturing, &backend_id) {
                            cache
                                .lock()
                                .ok()
                                .and_then(|c| c.get(&backend_id).cloned())
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        }
                    }
                };
                found.into_iter().map(|d| (priority, d)).collect::<Vec<_>>()
            })
        })
        .collect();

    // Await in spawn order so the listing order stays stable across polls.
    let mut devices: Vec<(i32, DeviceInfo)> = Vec::new();
    for task in tasks {
        if let Ok(part) = task.await {
            devices.extend(part);
        }
    }

    Json(dedup_devices(devices))
}

/// Drops cross-backend duplicates: when several backends report the same physical
/// camera (same [`DeviceInfo::dedup_key`]), only the highest-priority backend's
/// entry is kept. Devices without a dedup key are always kept (never deduped).
/// Order is otherwise preserved.
fn dedup_devices(devices: Vec<(i32, DeviceInfo)>) -> Vec<DeviceInfo> {
    use std::collections::HashMap;

    // Diagnostic (TOUCAN_DEDUP_DEBUG=1): one line per /cameras call showing each
    // device's (priority, dedup_key, name) to spot cross-backend key mismatches.
    if crate::camera::dedup_debug_enabled() {
        eprintln!(
            "[dedup] in: {:?}",
            devices
                .iter()
                .map(|(p, d)| (*p, d.dedup_key.clone(), d.name.clone()))
                .collect::<Vec<_>>()
        );
    }

    // Winning priority per dedup key.
    let mut best: HashMap<&str, i32> = HashMap::new();
    for (priority, dev) in &devices {
        if let Some(key) = dev.dedup_key.as_deref() {
            best.entry(key)
                .and_modify(|p| *p = (*p).max(*priority))
                .or_insert(*priority);
        }
    }

    // Keep keyless devices, and for keyed ones only the first at the winning
    // priority (guards against two backends sharing the top priority).
    let mut taken: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(devices.len());
    for (priority, dev) in &devices {
        match dev.dedup_key.as_deref() {
            None => out.push(dev.clone()),
            Some(key) => {
                if best.get(key) == Some(priority) && taken.insert(key) {
                    out.push(dev.clone());
                }
            }
        }
    }
    out
}

pub async fn connect_camera(
    State(backends): State<BackendState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    dispatch(&backends, &id, |b, native_id| b.connect(native_id)).await
}

pub async fn get_parameters(
    State(backends): State<BackendState>,
    Path(id): Path<String>,
) -> Response {
    let dev_id = match DeviceId::decode(&id) {
        Ok(d) => d,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid device id" })),
            )
                .into_response()
        }
    };

    let backend = match backends.get(&dev_id.backend) {
        Some(b) => b.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("unknown backend: {}", dev_id.backend) })),
            )
                .into_response()
        }
    };

    let native_id = dev_id.native_id.clone();
    let result =
        tokio::task::spawn_blocking(move || backend.get_parameters(&native_id)).await;

    match result {
        Ok(Ok(params)) => Json(params).into_response(),
        Ok(Err(CameraError::NotConnected)) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "device is not connected" })),
        )
            .into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "internal error" })),
        )
            .into_response(),
    }
}

/// How long a disconnect waits for the device's live-view loop to finish its
/// in-flight frame poll before closing the session regardless.
const LIVE_VIEW_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

pub async fn disconnect_camera(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // Retire the live-view loop before closing the session: removing its entry
    // makes it stop at its next iteration (and send "end of stream" to its
    // clients), and the next stream always starts a fresh loop. Then wait for it to
    // have actually returned, so no frame poll is still running against the camera
    // while the session is torn down — on some SDKs that overlap leaves the body in
    // a state where the next session's live view never starts.
    let entry = state.live_views.lock().await.remove(&id);
    if let Some(mut entry) = entry {
        let stopped = entry.stopped.wait_for(|stopped| *stopped);
        // Bounded: a poll stuck behind a long capture must not hang the request.
        // `wait_for` also returns (with an error) if the loop task is gone.
        if tokio::time::timeout(LIVE_VIEW_STOP_TIMEOUT, stopped).await.is_err() {
            eprintln!("[warn] live view loop for {id} still busy after {LIVE_VIEW_STOP_TIMEOUT:?}, disconnecting anyway");
        }
    }
    dispatch(&state.backends, &id, |b, native_id| b.disconnect(native_id)).await
}

/// Predefined placeholder JPEGs pushed into the live-view stream when the
/// camera is not delivering frames, so the client always sees a clear image
/// instead of a frozen or blank panel.
/// - `NOSIGNAL_JPEG`: the camera is connected but has *never* produced a frame.
///   Once a stream has started it is never shown again — a mid-stream gap keeps
///   the last real frame on screen instead.
/// - `ENDOFSTREAM_JPEG`: terminal frame, sent only when the camera is gone for
///   good (no longer reported by its backend's device list). Latency, however
///   long, never ends a stream.
const NOSIGNAL_JPEG: &[u8] = include_bytes!("../../static/assets/nosignal.jpg");
const ENDOFSTREAM_JPEG: &[u8] = include_bytes!("../../static/assets/endofstream.jpg");

/// Read a JPEG's pixel dimensions from its header without decoding the pixels.
fn jpeg_dimensions(jpeg: &[u8]) -> Option<(u32, u32)> {
    image::ImageReader::with_format(std::io::Cursor::new(jpeg), image::ImageFormat::Jpeg)
        .into_dimensions()
        .ok()
}

/// Composite the "end of stream" art onto a black canvas of `width`×`height`
/// (the last real frame's resolution) so the terminal placeholder keeps the
/// exact aspect ratio of the live stream instead of snapping to the art's own
/// 16:9. The art is scaled to *contain* (fit fully inside, preserving its
/// aspect ratio), centered, and the remaining area is left black — letterbox or
/// pillarbox padding as needed. Returns re-encoded JPEG bytes, or `None` if
/// decoding/encoding fails (caller falls back to the raw art).
fn compose_endofstream(width: u32, height: u32) -> Option<Vec<u8>> {
    if width == 0 || height == 0 {
        return None;
    }
    let art = image::load_from_memory_with_format(ENDOFSTREAM_JPEG, image::ImageFormat::Jpeg)
        .ok()?
        .to_rgb8();
    let (aw, ah) = (art.width(), art.height());
    if aw == 0 || ah == 0 {
        return None;
    }

    // "contain" scale factor: fit the art fully within the canvas.
    let scale = f64::min(width as f64 / aw as f64, height as f64 / ah as f64);
    let nw = ((aw as f64 * scale).round() as u32).clamp(1, width);
    let nh = ((ah as f64 * scale).round() as u32).clamp(1, height);

    let resized =
        image::imageops::resize(&art, nw, nh, image::imageops::FilterType::Lanczos3);

    // Black canvas, art centered.
    let mut canvas = image::RgbImage::from_pixel(width, height, image::Rgb([0, 0, 0]));
    let ox = ((width - nw) / 2) as i64;
    let oy = ((height - nh) / 2) as i64;
    image::imageops::overlay(&mut canvas, &resized, ox, oy);

    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
        .encode_image(&image::DynamicImage::ImageRgb8(canvas))
        .ok()?;
    Some(out)
}

/// Whether the camera really went away: it is no longer reported by its own
/// backend's device list (unplugged, powered off, peer gone). This is the only
/// condition that ends a live-view stream — a stalled pipeline or a long
/// latency keeps the device listed, and must only freeze the preview on the
/// last frame, never close it.
///
/// `opaque_id` is compared against `DeviceInfo.id`, which backends build with
/// `DeviceId::new(backend, native_id).encode()` — the same opaque string the
/// route was called with. An enumeration failure is *not* treated as gone: a
/// transient backend error must not tear the stream down.
async fn device_vanished(backend: &Arc<dyn CameraBackend>, opaque_id: &str) -> bool {
    let b = backend.clone();
    match tokio::task::spawn_blocking(move || b.list_devices()).await {
        Ok(Ok(devices)) => !devices.iter().any(|d| d.id == opaque_id),
        _ => false,
    }
}

/// Wrap raw JPEG bytes in a `multipart/x-mixed-replace` part (boundary `frame`).
fn multipart_frame(jpeg: &[u8]) -> Bytes {
    let mut buf = format!(
        "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
        jpeg.len()
    )
    .into_bytes();
    buf.extend_from_slice(jpeg);
    buf.extend_from_slice(b"\r\n");
    Bytes::from(buf)
}

pub async fn live_view(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let dev_id = match DeviceId::decode(&id) {
        Ok(d) => d,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid device id" })),
            )
                .into_response()
        }
    };

    let backend = match state.backends.get(&dev_id.backend) {
        Some(b) => b.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("unknown backend: {}", dev_id.backend) })),
            )
                .into_response()
        }
    };

    // Pre-flight: reject before sending any headers if device is not connected.
    {
        let backend_clone = backend.clone();
        let native_id = dev_id.native_id.clone();
        let connected = tokio::task::spawn_blocking(move || backend_clone.is_connected(&native_id))
            .await
            .unwrap_or(false);

        if !connected {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "device is not connected" })),
            )
                .into_response();
        }
    }

    // Subscribe to the device's broadcast channel, starting its capture loop if
    // there is none. The decision is taken under the map lock, and the loop only
    // retires (removes its entry) under that same lock, so "an entry exists" is
    // exactly "a loop is running and will feed this receiver". Deciding on
    // `receiver_count() == 1` instead raced with a loop that was exiting: a client
    // could subscribe to a dying loop (and get its end-of-stream frame), or two
    // loops could end up polling the same camera.
    let rx = {
        let mut senders = state.live_views.lock().await;
        match senders.get(&id) {
            Some(entry) => entry.tx.subscribe(),
            None => {
                let (tx, _) = broadcast::channel::<Arc<Bytes>>(4);
                let tx = Arc::new(tx);
                let rx = tx.subscribe();
                let (stopped_tx, stopped_rx) = watch::channel(false);
                senders.insert(
                    id.clone(),
                    LiveViewEntry {
                        tx: tx.clone(),
                        stopped: stopped_rx,
                    },
                );
                tokio::spawn(capture_loop(CaptureLoop {
                    tx,
                    stopped: stopped_tx,
                    backend: backend.clone(),
                    native_id: dev_id.native_id.clone(),
                    opaque_id: id.clone(),
                    live_views: state.live_views.clone(),
                    capturing: state.capturing.clone(),
                }));
                rx
            }
        }
    };

    // Convert the broadcast receiver into an HTTP body stream.
    // The capture loop broadcasts a terminal placeholder frame (end-of-stream or
    // no-signal) before it exits, then the channel closes and the stream ends
    // cleanly. A clean end leaves that placeholder displayed on the <img> element
    // (onerror does not fire) — which is exactly the clear final image we want,
    // instead of a frozen last real frame. Genuine transport failures (server
    // gone) still surface as a real error and trigger the client's onerror.
    let stream = BroadcastStream::new(rx).filter_map(|res| match res {
        Ok(frame) => Some(Ok::<Bytes, std::io::Error>((*frame).clone())),
        Err(_) => None, // lagged frames — just skip
    });

    Response::builder()
        .header(
            header::CONTENT_TYPE,
            "multipart/x-mixed-replace; boundary=frame",
        )
        .body(Body::from_stream(stream))
        .unwrap()
}

/// Everything one device's capture loop owns.
struct CaptureLoop {
    tx: Arc<broadcast::Sender<Arc<Bytes>>>,
    /// Set to `true` (and dropped) when the loop returns — see [`LiveViewEntry`].
    stopped: watch::Sender<bool>,
    backend: Arc<dyn CameraBackend>,
    native_id: String,
    opaque_id: String,
    live_views: LiveViewSenders,
    capturing: CapturingSet,
}

/// Why a capture loop stopped.
enum LoopEnd {
    /// Nobody is watching any more. The entry is already removed; nothing to send.
    NoViewers,
    /// The entry was removed or replaced by someone else (explicit disconnect).
    Retired,
    /// The device is no longer enumerated by its backend.
    Vanished,
    /// The blocking poll panicked.
    Failed,
}

/// Polls one device's live view and broadcasts the frames until nobody watches,
/// the session is closed, or the device is gone.
async fn capture_loop(ctx: CaptureLoop) {
    let CaptureLoop {
        tx,
        stopped,
        backend,
        native_id,
        opaque_id,
        live_views,
        capturing,
    } = ctx;

    // ~30 fps. This already oversamples real camera live-view rates (~20-30 fps
    // unique), so it captures every fresh frame; polling faster (e.g. 16 ms) only
    // wastes USB bandwidth — which matters when two cameras stream at once:
    // aggressive per-frame USB reads (Canon EVF) starve another camera's passive
    // SDK stream (Nikon). Fast backends (AVFoundation) are kept from spinning at
    // CPU speed.
    let frame_interval = tokio::time::Duration::from_millis(32);
    // Consecutive polls that returned no frame. Latency alone never ends the
    // stream: a stall only freezes the preview on the last real frame (or shows
    // "no signal" if there was never one) and triggers the periodic "is the device
    // still there?" check below.
    let mut consecutive_misses: u32 = 0;
    // Grace period before showing the "no signal" placeholder while the camera is
    // still warming up (before its very first frame). Without it, "no signal"
    // flashes during normal initialization. ~2 s at ~32 ms/poll ≈ 60 misses.
    const NOSIGNAL_GRACE_MISSES: u32 = 60;
    // After this many consecutive misses the stall is no longer a hiccup, so start
    // asking the backend whether the device is still enumerated. ~1.5 s at ~32
    // ms/poll ≈ 45 misses.
    const STALL_MISSES: u32 = 45;
    // Re-check device presence every ~2 s while stalled (≈64 polls).
    // `list_devices` can hit USB/HTTP, so it must stay rare.
    const DEVICE_CHECK_EVERY: u32 = 64;
    // Re-send the cached frame at least this often (~15x/s) even when the bytes
    // are unchanged. Real cameras have sensor noise so every frame differs and
    // dedup rarely triggers; but virtual cameras (OBS, Logi Capture) re-emit
    // byte-identical JPEGs on a static scene, which the dedup would otherwise drop
    // forever — freezing the preview and starving late `broadcast` subscribers,
    // who only receive frames sent after they subscribe. The heartbeat keeps a
    // static virtual camera alive and feeds late subscribers within one interval.
    const HEARTBEAT: tokio::time::Duration = tokio::time::Duration::from_millis(66);

    // Whether the camera has ever delivered a real frame. Decides the terminal
    // placeholder: "end of stream" if it worked and then stopped, "no signal" if
    // it never produced anything.
    let mut had_signal = false;
    // Precomputed placeholder frames (built once, cloned per send).
    let nosignal_frame = Arc::new(multipart_frame(NOSIGNAL_JPEG));
    let endofstream_frame = Arc::new(multipart_frame(ENDOFSTREAM_JPEG));
    // Only broadcast frames that actually changed, so polling faster than the
    // camera's frame rate doesn't flood clients with duplicates.
    let mut last_jpeg: Option<Bytes> = None;
    // Cached multipart frame + when it was last sent, for the heartbeat.
    let mut last_frame: Option<Arc<Bytes>> = None;
    let mut last_send = tokio::time::Instant::now();

    // `send` only fails when there is no receiver left, which the check at the top
    // of the next iteration handles, so its result is ignored throughout.
    let end = loop {
        let tick = tokio::time::Instant::now();

        // Checked before *every* poll, not only during a stall: once a disconnect
        // has removed this loop's entry, it must not touch the camera again. A loop
        // that kept polling for a while after the disconnect would otherwise race
        // the session teardown — and, if the client reconnected quickly, find a
        // working session, never stall, and run unregistered for good next to the
        // new loop, two loops driving one camera.
        {
            let mut senders = live_views.lock().await;
            let ours = senders
                .get(&opaque_id)
                .is_some_and(|e| Arc::ptr_eq(&e.tx, &tx));
            if !ours {
                break LoopEnd::Retired;
            }
            // Retire under the lock, so no client can subscribe to this loop
            // between the check and the removal.
            if tx.receiver_count() == 0 {
                senders.remove(&opaque_id);
                break LoopEnd::NoViewers;
            }
        }

        let b = backend.clone();
        let nid = native_id.clone();
        let result = tokio::task::spawn_blocking(move || b.get_live_view_frame(&nid)).await;

        // A poll that produced no frame ("miss"): either the camera is not ready,
        // or the backend errored. Neither ends the stream — only the device
        // disappearing from the backend's device list does (handled below).
        let mut missed = false;

        match result {
            Ok(Ok(jpeg)) => {
                consecutive_misses = 0;
                had_signal = true;
                let jpeg = Bytes::from(jpeg);
                if last_jpeg.as_ref() == Some(&jpeg) {
                    // Unchanged frame (we may poll faster than the camera
                    // produces). Re-send the cached frame only on the heartbeat.
                    if last_send.elapsed() >= HEARTBEAT {
                        if let Some(frame) = &last_frame {
                            let _ = tx.send(frame.clone());
                            last_send = tokio::time::Instant::now();
                        }
                    }
                } else {
                    last_jpeg = Some(jpeg.clone());
                    let frame = Arc::new(multipart_frame(&jpeg));
                    last_frame = Some(frame.clone());
                    let _ = tx.send(frame);
                    last_send = tokio::time::Instant::now();
                }
            }
            Ok(Err(e)) => {
                // Not-ready is the normal gap; any other error (a "busy" backend
                // during a capture, a transient SDK failure) is treated the same
                // way — logged once per run of misses so a permanently erroring
                // camera can't flood the log.
                if !matches!(e, CameraError::SdkError(0x0000_A102)) && consecutive_misses == 0 {
                    eprintln!("[warn] live view frame error for {native_id}: {e}");
                }
                missed = true;
            }
            Err(_) => break LoopEnd::Failed, // spawn_blocking panicked
        }

        if missed {
            if is_capturing(&capturing, &opaque_id) {
                // A capture holds this camera's channel: the gap is expected, not
                // a stall. Hold the last real frame.
                consecutive_misses = 0;
            } else {
                consecutive_misses += 1;
                if had_signal {
                    // The stream was live: keep showing the last real frame,
                    // heartbeat-paced so late subscribers get it too. Never "no
                    // signal" — that is warm-up only.
                    if last_send.elapsed() >= HEARTBEAT {
                        if let Some(frame) = &last_frame {
                            let _ = tx.send(frame.clone());
                            last_send = tokio::time::Instant::now();
                        }
                    }
                } else if consecutive_misses >= NOSIGNAL_GRACE_MISSES
                    && last_send.elapsed() >= HEARTBEAT
                {
                    // Warm-up: the camera never produced a frame. After the grace
                    // period show "no signal" so the client sees a clear image
                    // instead of a blank panel.
                    let _ = tx.send(nosignal_frame.clone());
                    last_send = tokio::time::Instant::now();
                    // Force the next real frame to be broadcast even if
                    // byte-identical to the placeholder gap.
                    last_jpeg = None;
                }

                // Sustained stall. Latency is not a reason to close the stream —
                // the only one is the camera being gone for good, so ask the
                // backend periodically whether it is still enumerated.
                if consecutive_misses >= STALL_MISSES
                    && (consecutive_misses - STALL_MISSES).is_multiple_of(DEVICE_CHECK_EVERY)
                    && device_vanished(&backend, &opaque_id).await
                {
                    break LoopEnd::Vanished;
                }
            }
        }

        let elapsed = tick.elapsed();
        if elapsed < frame_interval {
            tokio::time::sleep(frame_interval - elapsed).await;
        }
    };

    match end {
        LoopEnd::NoViewers => {}
        LoopEnd::Retired => eprintln!("[info] live view for {native_id}: session closed, ending stream"),
        LoopEnd::Vanished => eprintln!("[warn] live view for {native_id}: device no longer listed, ending stream"),
        LoopEnd::Failed => eprintln!("[warn] live view for {native_id}: frame poll panicked, ending stream"),
    }

    // Unregister before the terminal frames go out, so a client that subscribes
    // from now on starts a fresh loop instead of joining this dying one. Only if
    // the entry is still ours: a disconnect may already have removed it, and a
    // new stream may have replaced it.
    if matches!(end, LoopEnd::Vanished | LoopEnd::Failed) {
        let mut senders = live_views.lock().await;
        if senders
            .get(&opaque_id)
            .is_some_and(|e| Arc::ptr_eq(&e.tx, &tx))
        {
            senders.remove(&opaque_id);
        }
    }

    // Send a terminal placeholder as the final frame so the client sees a clear
    // last image: "end of stream" if the camera had been delivering frames,
    // otherwise "no signal" (it never started). Buffered broadcast frames are
    // still delivered to subscribers after `tx` is dropped, so they receive it.
    if tx.receiver_count() > 0 {
        let terminal = if had_signal {
            // Composite the end-of-stream art onto a canvas matching the last real
            // frame's resolution, so the placeholder keeps the stream's aspect
            // ratio (black padding fills the difference) instead of snapping to the
            // art's 16:9. Falls back to the raw art if we have no last frame or
            // compositing fails.
            last_jpeg
                .as_ref()
                .and_then(|j| jpeg_dimensions(j))
                .and_then(|(w, h)| compose_endofstream(w, h))
                .map(|bytes| Arc::new(multipart_frame(&bytes)))
                .unwrap_or_else(|| endofstream_frame.clone())
        } else {
            nosignal_frame.clone()
        };
        let _ = tx.send(terminal);
        // Follow the terminal placeholder with a closing boundary. A
        // multipart/x-mixed-replace part is only rendered by the browser once the
        // NEXT boundary arrives; without this trailing marker the final
        // placeholder never displays and the client keeps showing the previous
        // (frozen) frame. This is the last thing sent before the channel closes.
        let _ = tx.send(Arc::new(Bytes::from_static(b"--frame--\r\n")));
    }

    // No poll is in flight any more: let a waiting disconnect proceed.
    let _ = stopped.send(true);
}

#[derive(Deserialize)]
pub struct SetParameterBody {
    #[serde(rename = "type")]
    param_type: ParameterType,
    /// Always a string. Range params: stringified integer. Select / RangeSelect: opaque key.
    value: String,
}

pub async fn set_parameter(
    State(backends): State<BackendState>,
    Path(id): Path<String>,
    Json(body): Json<SetParameterBody>,
) -> Response {
    let dev_id = match DeviceId::decode(&id) {
        Ok(d) => d,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid device id" })),
            )
                .into_response()
        }
    };

    let backend = match backends.get(&dev_id.backend) {
        Some(b) => b.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("unknown backend: {}", dev_id.backend) })),
            )
                .into_response()
        }
    };

    let native_id = dev_id.native_id.clone();
    let result = tokio::task::spawn_blocking(move || {
        backend.set_parameter(&native_id, body.param_type, &body.value)
    })
    .await;

    match result {
        Ok(Ok(())) => StatusCode::OK.into_response(),
        Ok(Err(CameraError::NotConnected)) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "device is not connected" })),
        )
            .into_response(),
        Ok(Err(CameraError::NotSupported)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "unknown parameter type" })),
        )
            .into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "internal error" })),
        )
            .into_response(),
    }
}

/// Upper bound on the number of frames averaged in a single capture request.
/// Each extra frame is one more shutter actuation plus a full JPEG decode, so
/// the request time grows linearly — 20 is already several seconds on a DSLR.
const MAX_AVERAGING_FRAMES: u32 = 20;

/// JPEG quality used when re-encoding an averaged capture. Single-frame
/// captures are passed through untouched, so this only applies to merges.
const AVERAGED_JPEG_QUALITY: u8 = 95;

#[derive(Deserialize)]
pub struct CaptureQuery {
    /// Number of consecutive shots to average together ("frame averaging") to
    /// cancel out sensor noise. Kept as a raw string so a malformed value
    /// falls back to 1 instead of rejecting the request.
    frames: Option<String>,
    /// Mirror the image left-right (`1` or `true`).
    flip_x: Option<String>,
    /// Mirror the image top-bottom (`1` or `true`).
    flip_y: Option<String>,
}

/// Resolve a boolean query parameter: only `1` and `true` enable it.
fn parse_flag(raw: Option<&str>) -> bool {
    raw.is_some_and(|s| {
        let s = s.trim();
        s == "1" || s.eq_ignore_ascii_case("true")
    })
}

/// Turn a burst into the JPEG to return: averaged when it holds several frames,
/// then mirrored. A single unflipped shot is the camera's own JPEG, untouched.
fn process_frames(mut frames: Vec<Vec<u8>>, flip: Flip) -> Result<Vec<u8>, String> {
    if frames.len() > 1 {
        return average_frames(&frames, flip);
    }
    let jpeg = frames.pop().unwrap_or_default();
    if flip.is_none() {
        return Ok(jpeg);
    }
    flip_jpeg(&jpeg, flip).map(|(out, _)| out)
}

/// Resolve the `frames` query parameter: absent, malformed or zero means 1
/// (averaging disabled), and anything above `MAX_AVERAGING_FRAMES` is clamped.
fn parse_frame_count(raw: Option<&str>) -> u32 {
    match raw {
        None => 1,
        Some(s) => match s.trim().parse::<u32>() {
            Ok(0) | Err(_) => 1,
            Ok(n) => n.min(MAX_AVERAGING_FRAMES),
        },
    }
}

/// Average several JPEGs pixel by pixel and re-encode the result.
///
/// Frame averaging exploits the fact that sensor noise is random while the
/// scene is not: the mean of N shots keeps the signal and divides the noise
/// standard deviation by sqrt(N). All frames must share the same dimensions
/// (a camera that changed resolution mid-burst is a hard error, not something
/// to silently crop). The per-channel mean is truncated, matching the original
/// JS implementation. `flip` is applied before the encode, so it costs no extra
/// generation loss.
fn average_frames(frames: &[Vec<u8>], flip: Flip) -> Result<Vec<u8>, String> {
    let first = frames
        .first()
        .ok_or_else(|| "no frame to merge".to_string())?;
    let mut acc = image::load_from_memory_with_format(first, image::ImageFormat::Jpeg)
        .map_err(|e| format!("cannot decode captured frame: {e}"))?
        .to_rgb8();
    let (width, height) = (acc.width(), acc.height());

    if frames.len() == 1 {
        flip.apply(&mut acc);
        return encode_rgb_jpeg(&acc);
    }

    // u32 accumulators: 20 frames x 255 fits with room to spare.
    let mut sums: Vec<u32> = acc.as_raw().iter().map(|&b| b as u32).collect();

    for frame in &frames[1..] {
        let img = image::load_from_memory_with_format(frame, image::ImageFormat::Jpeg)
            .map_err(|e| format!("cannot decode captured frame: {e}"))?
            .to_rgb8();
        if img.width() != width || img.height() != height {
            return Err(format!(
                "frame size inconsistency: expected {width}x{height}, got {}x{}",
                img.width(),
                img.height()
            ));
        }
        for (sum, &byte) in sums.iter_mut().zip(img.as_raw().iter()) {
            *sum += byte as u32;
        }
    }

    let n = frames.len() as u32;
    for (out, sum) in acc.as_mut().iter_mut().zip(sums.iter()) {
        *out = (*sum / n) as u8;
    }

    flip.apply(&mut acc);
    encode_rgb_jpeg(&acc)
}

fn encode_rgb_jpeg(img: &image::RgbImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, AVERAGED_JPEG_QUALITY)
        .encode_image(&image::DynamicImage::ImageRgb8(img.clone()))
        .map_err(|e| format!("cannot encode merged frame: {e}"))?;
    Ok(out)
}

pub async fn capture_photo(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<CaptureQuery>,
) -> Response {
    let frame_count = parse_frame_count(query.frames.as_deref());
    let flip = Flip {
        x: parse_flag(query.flip_x.as_deref()),
        y: parse_flag(query.flip_y.as_deref()),
    };

    let dev_id = match DeviceId::decode(&id) {
        Ok(d) => d,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid device id" })),
            )
                .into_response()
        }
    };

    let backend = match state.backends.get(&dev_id.backend) {
        Some(b) => b.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("unknown backend: {}", dev_id.backend) })),
            )
                .into_response()
        }
    };

    // Mark this device as capturing for the whole call so the `/cameras` listing
    // and the live-view loop tolerate the channel being blocked by the capture
    // instead of reporting a disconnect / ending the stream. Dropped on return.
    let _capture_guard = CaptureGuard::new(state.capturing.clone(), id.clone());

    let native_id = dev_id.native_id.clone();
    // The whole burst runs on a single blocking task: the shots must be
    // consecutive on the same session, and the merge and flip are CPU-bound.
    let result = tokio::task::spawn_blocking(move || {
        let mut frames = Vec::with_capacity(frame_count as usize);
        for _ in 0..frame_count {
            frames.push(backend.capture_photo(&native_id)?);
        }
        process_frames(frames, flip).map_err(CameraError::Backend)
    })
    .await;

    match result {
        Ok(Ok(bytes)) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/jpeg")
            .header(header::CONTENT_LENGTH, bytes.len())
            .body(Body::from(bytes))
            .unwrap(),
        Ok(Err(CameraError::NotConnected)) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "device is not connected" })),
        )
            .into_response(),
        Ok(Err(CameraError::NotSupported)) => (
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({ "error": "photo capture not supported by this backend" })),
        )
            .into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "internal error" })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Decodes an opaque device ID, routes to the correct backend, and runs `op` on a
/// blocking thread (the SDK calls are blocking — keep them off the async executor
/// so one slow/stuck backend can't freeze the HTTP server).
async fn dispatch(
    backends: &HashMap<String, Arc<dyn CameraBackend>>,
    opaque_id: &str,
    op: fn(&dyn CameraBackend, &str) -> Result<(), CameraError>,
) -> Response {
    let dev_id = match DeviceId::decode(opaque_id) {
        Ok(d) => d,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid device id" })),
            )
                .into_response()
        }
    };

    let backend = match backends.get(&dev_id.backend) {
        Some(b) => b.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("unknown backend: {}", dev_id.backend) })),
            )
                .into_response()
        }
    };

    let native_id = dev_id.native_id;
    let result = tokio::task::spawn_blocking(move || op(backend.as_ref(), &native_id))
        .await
        .unwrap_or(Err(CameraError::SdkError(0xFFFF_FFFF)));

    match result {
        Ok(()) => StatusCode::OK.into_response(),
        Err(CameraError::DeviceNotFound(id)) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("device not found: {id}") })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod dedup_tests {
    use super::*;

    fn dev(id: &str, key: Option<&str>) -> DeviceInfo {
        DeviceInfo {
            id: id.to_string(),
            name: id.to_string(),
            connected: false,
            dedup_key: key.map(str::to_string),
        }
    }

    #[test]
    fn higher_priority_backend_wins_duplicate() {
        // gphoto2 (prio 0) and the Nikon SDK (prio 10) both report the same body.
        let out = dedup_devices(vec![
            (0, dev("gphoto", Some("04b0:z5ii"))),
            (10, dev("nikon", Some("04b0:z5ii"))),
        ]);
        let ids: Vec<&str> = out.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["nikon"]);
    }

    #[test]
    fn keyless_and_distinct_devices_are_all_kept() {
        let out = dedup_devices(vec![
            (0, dev("webcam", None)),                    // no key → always kept
            (0, dev("gphoto-d850", Some("04b0:d850"))),  // no SDK entry → unique
            (10, dev("nikon-z5ii", Some("04b0:z5ii"))),
            (0, dev("gphoto-z5ii", Some("04b0:z5ii"))),  // dup of the Nikon one
        ]);
        let ids: Vec<&str> = out.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["webcam", "gphoto-d850", "nikon-z5ii"]);
    }

    #[test]
    fn two_keyless_duplicates_of_same_key_collapse_to_one() {
        // Same priority + same key (e.g. two backends both prio 0) → keep first.
        let out = dedup_devices(vec![
            (0, dev("a", Some("04a9:eosr5"))),
            (0, dev("b", Some("04a9:eosr5"))),
        ]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "a");
    }
}

#[cfg(test)]
mod endofstream_tests {
    use super::*;

    #[test]
    fn composited_placeholder_matches_last_frame_resolution() {
        // A non-16:9 frame (e.g. a 3:2 DSLR preview): the placeholder must adopt
        // the exact canvas size, padding to fit the 16:9 art.
        let (w, h) = (1200, 800);
        let jpeg = compose_endofstream(w, h).expect("compositing should succeed");
        let (ow, oh) = jpeg_dimensions(&jpeg).expect("output should be a valid JPEG");
        assert_eq!((ow, oh), (w, h));
    }

    #[test]
    fn zero_dimensions_are_rejected() {
        assert!(compose_endofstream(0, 720).is_none());
        assert!(compose_endofstream(1280, 0).is_none());
    }

    #[test]
    fn embedded_art_dimensions_are_readable() {
        // Guards the include_bytes! asset staying a decodable JPEG.
        assert!(jpeg_dimensions(ENDOFSTREAM_JPEG).is_some());
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_jpeg(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(width, height, image::Rgb(rgb));
        encode_rgb_jpeg(&img).expect("encode")
    }

    #[test]
    fn frame_count_defaults_to_one() {
        assert_eq!(parse_frame_count(None), 1);
        assert_eq!(parse_frame_count(Some("")), 1);
        assert_eq!(parse_frame_count(Some("abc")), 1);
        assert_eq!(parse_frame_count(Some("-3")), 1);
        assert_eq!(parse_frame_count(Some("2.5")), 1);
        assert_eq!(parse_frame_count(Some("0")), 1);
    }

    #[test]
    fn frame_count_is_parsed_and_capped() {
        assert_eq!(parse_frame_count(Some("1")), 1);
        assert_eq!(parse_frame_count(Some(" 7 ")), 7);
        assert_eq!(parse_frame_count(Some("20")), 20);
        assert_eq!(parse_frame_count(Some("21")), 20);
        assert_eq!(parse_frame_count(Some("99999")), 20);
    }

    #[test]
    fn flip_is_only_enabled_by_1_or_true() {
        for on in ["1", "true", " TRUE "] {
            assert!(parse_flag(Some(on)), "{on:?}");
        }
        for off in [None, Some(""), Some("0"), Some("false"), Some("yes")] {
            assert!(!parse_flag(off), "{off:?}");
        }
    }

    #[test]
    fn a_single_unflipped_shot_is_returned_untouched() {
        let shot = b"opaque camera bytes".to_vec();
        let out = process_frames(vec![shot.clone()], Flip::default()).expect("process");
        assert_eq!(out, shot);
    }

    #[test]
    fn an_averaged_burst_is_flipped() {
        let half = image::RgbImage::from_fn(32, 16, |x, _| {
            image::Rgb(if x < 16 { [200, 0, 0] } else { [0, 0, 200] })
        });
        let shot = encode_rgb_jpeg(&half).expect("encode");
        let flip = Flip { x: true, y: false };
        let out = process_frames(vec![shot.clone(), shot], flip).expect("process");
        let img = image::load_from_memory(&out).expect("decode").to_rgb8();
        assert!(img.get_pixel(4, 8).0[2] > 150, "left half must now be blue");
        assert!(img.get_pixel(28, 8).0[0] > 150, "right half must now be red");
    }

    #[test]
    fn averaging_two_frames_returns_the_mean() {
        let frames = vec![
            solid_jpeg(16, 16, [100, 0, 50]),
            solid_jpeg(16, 16, [200, 0, 150]),
        ];
        let merged = average_frames(&frames, Flip::default()).expect("merge");
        let img = image::load_from_memory_with_format(&merged, image::ImageFormat::Jpeg)
            .expect("decode")
            .to_rgb8();
        assert_eq!((img.width(), img.height()), (16, 16));
        let px = img.get_pixel(8, 8).0;
        // JPEG is lossy: allow a small tolerance around (150, 0, 100).
        assert!((px[0] as i32 - 150).abs() <= 3, "red was {}", px[0]);
        assert!((px[1] as i32).abs() <= 3, "green was {}", px[1]);
        assert!((px[2] as i32 - 100).abs() <= 3, "blue was {}", px[2]);
    }

    #[test]
    fn averaging_rejects_mismatched_sizes() {
        let frames = vec![
            solid_jpeg(16, 16, [10, 10, 10]),
            solid_jpeg(8, 8, [10, 10, 10]),
        ];
        let err = average_frames(&frames, Flip::default()).expect_err("should fail");
        assert!(err.contains("frame size inconsistency"), "{err}");
    }

    #[test]
    fn averaging_no_frame_is_an_error() {
        assert!(average_frames(&[], Flip::default()).is_err());
    }
}
