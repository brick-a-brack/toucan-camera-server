# PTP backend (`backend-ptp`)

Drives cameras without any vendor SDK. Supported brands:

- Canon EOS;
- Nikon: Z series. DSLRs that can shoot to the computer are accepted, but have not
  been tested;
- Sony Alpha and Cinema Line, in PC Remote mode. Before 2020, they have no exposure
  settings here. The live view has no zoom.

On Windows, the libusbK driver that comes with Sony's SDK takes the Sony bodies away
from the system: remove it to use them with this backend.

| Platform      | How the camera is reached                                              |
| ------------- | ---------------------------------------------------------------------- |
| Windows       | WPD vendor pass-through, over the stock MTP driver: nothing to install |
| Linux / macOS | USB, with `nusb`: the program that holds the camera must let go of it  |

When a vendor SDK backend is compiled in as well (`backend-canon`,
`backend-sony`, `backend-nikon-zs2` on Windows and macOS), it keeps its brand and this backend ignores those cameras.

## Layers

```text
PtpBackend     mod.rs         CameraBackend: lists the cameras, owns the connections
 └ Connection  connection.rs  one thread per camera; polling, keep-alive, loss detection
    ├ Driver   driver.rs      trait: what is specific to a vendor
    │  ├ Canon canon/         EOS protocol
    │  ├ Nikon nikon/         PTP properties, plus Nikon operations
    │  └ Sony  sony/          Sony properties and buttons
    └ Session  session.rs     PTP transactions, busy retries, block downloads
       └ Transport            transport/{wpd,usb}.rs
```

## Adding a vendor

1. Create `<vendor>/mod.rs` with a type implementing `Driver`. Only `open` is
   required; override the methods the cameras can honour, the others answer
   "not supported" or do nothing.
2. Add a `pub fn driver(&DeviceInfo) -> Option<Box<dyn Driver>>`, returning `None`
   for models without remote control (they are then not listed).
3. Declare the module in `mod.rs` and add an entry to `VENDORS` in `driver.rs`, with
   the name to display and `served_by_sdk` set when another backend owns the brand.

`parameters.rs` has labels and controls shared by vendors whose values are numbers.
Listing, connection threads, transports, routes and the web UI need no change.

## Adding a body to a supported vendor

Most need nothing: the accepted values come from the camera. When a family behaves
differently, describe the difference in the vendor's `Quirks` rather than testing
the model name where it matters. Nikon and Sony bodies describe themselves well enough
to need none: their drivers look at the operations and properties each one has.

## Tests

`cargo test --features backend-ptp` runs the unit tests, each driver being
played against a scripted body. `tests/ptp_simulator.rs` plugs simulated cameras
into the machine (Windows, or Linux as root):

```sh
FAKE_CAMERA=/path/to/fake-camera \
  cargo test --features backend-ptp --test ptp_simulator -- --ignored --nocapture
```
