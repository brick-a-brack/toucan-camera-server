/// Lazy, USB-vendor-gated wrapper shared by the single-vendor SDK backends
/// (Canon, Nikon, …): the real backend is only instantiated once its brand is
/// detected on the bus. See `lazy.rs`.
#[cfg(any(
    feature = "backend-canon",
    feature = "backend-nikon-zs2",
    feature = "backend-sony"
))]
pub mod lazy;

#[cfg(all(feature = "backend-canon", any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub mod canon;

/// Meaning of Canon property codes, identical in the EDSDK and over raw PTP.
#[cfg(any(feature = "backend-canon", feature = "backend-ptp"))]
mod canon_codes;

/// Cameras driven over PTP without a vendor SDK (Canon EOS, Nikon, Sony).
#[cfg(all(feature = "backend-ptp", any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub mod ptp;

#[cfg(all(feature = "backend-nikon-zs2", any(target_os = "macos", target_os = "windows")))]
pub mod nikon_zs2;

#[cfg(all(feature = "backend-sony", any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub mod sony;

#[cfg(all(feature = "backend-webcam-linux", target_os = "linux"))]
pub mod webcam_linux;

#[cfg(all(feature = "backend-gphoto2", any(target_os = "linux", target_os = "macos")))]
pub mod gphoto2;

#[cfg(all(feature = "backend-webcam-macos", target_os = "macos"))]
pub mod webcam_macos;

#[cfg(all(feature = "backend-webcam-windows", target_os = "windows"))]
pub mod webcam_windows;

#[cfg(all(feature = "backend-camera2-android", target_os = "android"))]
pub mod camera2_android;

#[cfg(feature = "backend-remote")]
pub mod remote;
