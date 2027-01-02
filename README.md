# Toucan Camera Server

[![Official Website](docs/tags/website.svg)](https://brickfilms.com/) [![Discord](docs/tags/discord.svg)](https://discord.com/invite/mmU2sVAJUq)

**ToucanCameraServer** is an awesome, free, and open-source camera control REST API. The goal is to let users control cameras through a web API.

👉 _This project is supported by Brick à Brack, the non-profit organization that owns [Brickfilms.com](https://brickfilms.com/) - the biggest brickfilming community. You can join us; it's free and without ads!_ 🎥

- 📡 **Live view** - View the camera feed in real time (MJPEG Stream).
- 📸 **Take photos** - Take photos with any camera.
- ⚙️ **Change settings** - Update camera settings easily.
- 🔗 **Relay remote cameras** - Connect to other ToucanCameraServer instances and control their cameras as if they were local.

## Get started

Start the server — a token is generated automatically and the URL to open is printed:

```sh
./toucan-camera-server
```

```
[config] PORT=8040
[config] EXPOSE=false
[config] TOKEN=xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx
[info] Listening on http://127.0.0.1:8040/?token=xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx
```

Open the printed URL in a browser to access the web UI. The token is already included in the URL — no extra setup needed.

**Options**

| Flag              | Description                                                                       |
| ----------------- | --------------------------------------------------------------------------------- |
| `--port <port>`   | Port to listen on (default: `8040`, falls back to a free port if in use)          |
| `--token <token>` | Authentication token (default: auto-generated UUID v4)                            |
| `--expose`        | Bind to `0.0.0.0` (reachable from the LAN) instead of `127.0.0.1` (loopback only) |

By default the server is reachable only from the local machine. Use `--expose` to make it reachable from other devices on the network (it always stays protected by the token). The Android app always listens on the LAN (a phone server exists to be driven from another device); embedders can still pick loopback through the `expose` argument of the native `startServer`.

## Authentication

Every request must include the token, either as a header or a query parameter:

| Method                  | Example                         |
| ----------------------- | ------------------------------- |
| `Authorization` header  | `Authorization: Bearer <token>` |
| `token` query parameter | `GET /cameras?token=<token>`    |

Requests with an invalid or missing token receive a `403 Forbidden` response.

## Remote cameras

A server can relay cameras from other ToucanCameraServer instances ("peers") on the network. Remote cameras then show up in `GET /cameras` (and the web UI) tagged with the peer's `host:port`, and you can connect, stream, capture, and change settings on them exactly like local cameras.

Manage peers from the **Remote peers** panel in the web UI, or via the API:

| Method   | Endpoint      | Description                                                          |
| -------- | ------------- | -------------------------------------------------------------------- |
| `GET`    | `/peers`      | List registered peers                                                |
| `POST`   | `/peers`      | Register a peer — body `{ "url": "192.168.1.5:8040", "token": "…" }` |
| `DELETE` | `/peers/{id}` | Remove a peer                                                        |

The `url` may be given as `host:port` or `http://host:port`. The `token` is the **peer's** own authentication token, and is optional. When adding a peer, the server checks that it is reachable and that the token is valid — an unreachable or invalid peer is rejected and never stored.

> Peers are kept in memory only and are not persisted across restarts. For two machines to reach each other, start each server with `--expose`.

## Embed it in an Android app

The Android release ships the server engine on its own as `toucan-camera-lib-android.zip`
(`libtoucan_camera.so`), next to the Toucan app itself. Your app supplies the Android
side — a foreground service and its notification — and drives the server through five
native calls. See **[docs/android-embedding.md](docs/android-embedding.md)** for the
contract, and note the one constraint: JNI short names pin the declaring class to
`com.brickfilms.toucancameraserver.CameraServerService`, whatever your own package is.

## Contribute

Feel free to make pull-requests or report issues 😉

## Compatibility

| Backend                      | Windows | macOS | Linux | Android |
| ---------------------------- | ------- | ----- | ----- | ------- |
| Webcams / Cameras            | 🟢¹     | 🟢²   | 🟢³   | 🟢⁴     |
| Canon EOS (EDSDK)            | 🟢      | 🟢    | 🟢    | 🔴      |
| Canon EOS without SDK (PTP)⁹ | 🟢      | 🟠    | 🟢    | 🔴      |
| Nikon Z without SDK (PTP)⁹   | 🟢      | 🟠    | 🟢    | 🔴      |
| Sony without SDK (PTP)⁹      | 🟢      | 🟠    | 🟢    | 🔴      |
| Nikon Z series 2⁷            | 🟢      | 🟢    | 🔴    | 🔴      |
| Sony (Camera Remote SDK)⁸    | 🟢      | 🟢    | 🟢    | 🔴      |
| Various cameras (libgphoto2) | 🔴      | 🟢⁶   | 🟢⁶   | 🔴      |
| Remote (other instances)     | 🟢⁵     | 🟢⁵   | 🟢⁵   | 🟢⁵     |

🟢 - Supported  
🟠 - Planned  
🔴 - Not compatible / possible

1. Using MediaFoundation and DirectShow
2. Using AVFoundation and IOKit
3. Using V4L2
4. Using camera2
5. Relayed over HTTP — see [Remote cameras](#remote-cameras)
6. Using libgphoto2 — Fuji and many other PTP/USB cameras (older Nikon bodies too). Bodies covered by a vendor SDK (Canon, Nikon Z series 2, Sony) are handled by that SDK instead, so they never appear twice.
7. Using the Nikon Remote SDK — **Z series 2 bodies only** (Z9, Z8, Z6III, Z7II, Z6II, Z7, Z6, Z5II, Z5, Zf, Z50II, Z50, Z30, Zfc, ZR). Older Nikon cameras fall back to libgphoto2 on macOS / Linux.
8. Using the Sony Camera Remote SDK (α / ILCE / ILME / ZV / DSC bodies). **The camera must be in PC Remote mode** (`MENU → Network → Transfer/Remote → PC Remote: On`, `PC Remote Cnct Method: USB`) — a body in any other USB mode is not detected at all. Disable its power-save while tethered: a body that sleeps leaves the USB bus and stops being visible. On Windows the camera also needs the libusbK driver shipped with the SDK — see [the backend README](src/backends/sony/README.md).
9. Not in the release archives, which use the vendor SDKs: build with `--features backend-ptp`, without `backend-canon` for Canon, `backend-nikon-zs2` for Nikon and `backend-sony` for Sony. Sony bodies must be in PC Remote mode and, on Windows, the libusbK driver that comes with Sony's SDK must not be installed. Only tested against simulated cameras so far; the macOS version compiles from the same code as Linux but is untested. See [the backend README](src/backends/ptp/README.md).

> All native dependencies (Canon EDSDK, Nikon Remote SDK, Sony Camera Remote SDK, libgphoto2 and its camera drivers, …) are packaged inside the release archives — just download, unzip and run, nothing else to install.

> ⚠️ **One DSLR at a time.** Connecting a Nikon, a Canon and a Sony body (or several DSLRs) to the same machine simultaneously can cause cross-SDK interference: each vendor SDK probes the USB/PTP bus and may disturb the other's session, leading to slow enumeration, dropped live views, or unstable connections. For reliable operation, keep a single DSLR connected at a time. Webcams are unaffected.
