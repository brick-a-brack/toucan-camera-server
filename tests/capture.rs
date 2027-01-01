//! Integration tests for the capture route's query parameters, driven against
//! an in-memory mock backend.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use tower::ServiceExt; // for `oneshot`

use toucan_camera::build_router;
use toucan_camera::camera::{
    CameraBackend, CameraError, CameraParameter, DeviceId, DeviceInfo, ParameterType,
};
use toucan_camera::routes::cameras::{AppState, BackendState};

const TOKEN: &str = "test-token";

/// Always captures the same picture: red on the left, blue on the right.
struct MockBackend;

fn picture() -> Vec<u8> {
    let img = image::RgbImage::from_fn(64, 32, |x, _| {
        image::Rgb(if x < 32 { [200, 0, 0] } else { [0, 0, 200] })
    });
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Jpeg)
        .unwrap();
    out
}

impl CameraBackend for MockBackend {
    fn backend_id(&self) -> &str {
        "mock"
    }

    fn list_devices(&self) -> Result<Vec<DeviceInfo>, CameraError> {
        Ok(Vec::new())
    }

    fn connect(&self, _native_id: &str) -> Result<(), CameraError> {
        Ok(())
    }

    fn disconnect(&self, _native_id: &str) -> Result<(), CameraError> {
        Ok(())
    }

    fn is_connected(&self, _native_id: &str) -> bool {
        true
    }

    fn get_parameters(&self, _native_id: &str) -> Result<Vec<CameraParameter>, CameraError> {
        Ok(Vec::new())
    }

    fn get_live_view_frame(&self, _native_id: &str) -> Result<Vec<u8>, CameraError> {
        Err(CameraError::NotSupported)
    }

    fn set_parameter(
        &self,
        _native_id: &str,
        _param_type: ParameterType,
        _value: &str,
    ) -> Result<(), CameraError> {
        Ok(())
    }

    fn capture_photo(&self, _native_id: &str) -> Result<Vec<u8>, CameraError> {
        Ok(picture())
    }
}

async fn capture(query: &str) -> Vec<u8> {
    let mut map: HashMap<String, Arc<dyn CameraBackend>> = HashMap::new();
    map.insert("mock".into(), Arc::new(MockBackend));
    let backends: BackendState = Arc::new(map);
    let token = Arc::new(RwLock::new(TOKEN.to_string()));
    let instance_id = Arc::new("test-instance".to_string());
    #[cfg(feature = "backend-remote")]
    let state = AppState::new(
        backends,
        token,
        instance_id,
        Arc::new(toucan_camera::backends::remote::PeerRegistry::new()),
    );
    #[cfg(not(feature = "backend-remote"))]
    let state = AppState::new(backends, token, instance_id);

    let id = DeviceId::new("mock", "cam0").encode();
    let req = Request::post(format!("/cameras/{id}/capture?token={TOKEN}{query}"))
        .body(Body::empty())
        .unwrap();
    let resp = build_router(state).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec()
}

fn starts_with_red(jpeg: &[u8]) -> bool {
    let img = image::load_from_memory(jpeg).unwrap().to_rgb8();
    let px = img.get_pixel(8, 16).0;
    px[0] > px[2]
}

#[tokio::test]
async fn capture_is_untouched_without_a_flip() {
    assert_eq!(capture("").await, picture());
    assert_eq!(capture("&flip_x=0&flip_y=false").await, picture());
}

#[tokio::test]
async fn flip_x_mirrors_a_single_shot_and_an_averaged_burst() {
    assert!(!starts_with_red(&capture("&flip_x=1").await));
    assert!(!starts_with_red(&capture("&flip_x=true&frames=2").await));
}

#[tokio::test]
async fn flip_y_alone_leaves_left_and_right_in_place() {
    let flipped = capture("&flip_y=1").await;
    assert_ne!(flipped, picture());
    assert!(starts_with_red(&flipped));
}
