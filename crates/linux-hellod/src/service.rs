use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use linux_hello_camera::{discover_cameras, CameraStream};
use linux_hello_core::{verify_face, FaceEngine, Storage, UserProfile, DEFAULT_COSINE_THRESHOLD};

use crate::protocol::{Request, Response};

pub struct HelloService {
    engine: FaceEngine,
    storage: Storage,
    preferred_cam: Option<PathBuf>,
    camera_path: Mutex<PathBuf>,
    threshold: f32,
    lock: Mutex<()>,
}

impl HelloService {
    pub fn new(
        models_dir: &Path,
        storage_dir: &Path,
        preferred_cam: Option<&Path>,
        threshold: Option<f32>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let det_model = models_dir.join("face_detection_yunet.onnx");
        let rec_model = models_dir.join("face_recognition_sface.onnx");

        let engine = FaceEngine::new(&det_model, &rec_model, 640, 400)?;
        let storage = Storage::new(storage_dir)?;

        // Discover camera: require a genuine IR camera unless explicitly specified
        let camera_path = if let Some(p) = preferred_cam {
            p.to_path_buf()
        } else {
            let cams = discover_cameras();
            cams.into_iter()
                .find(|c| c.is_ir)
                .map(|c| c.path)
                .ok_or("No Infrared (IR) camera detected on this system. Linux-Hello requires a dedicated IR camera for secure biometric authentication.")?
        };

        Ok(HelloService {
            engine,
            storage,
            preferred_cam: preferred_cam.map(Path::to_path_buf),
            camera_path: Mutex::new(camera_path),
            threshold: threshold.unwrap_or(DEFAULT_COSINE_THRESHOLD),
            lock: Mutex::new(()),
        })
    }

    fn current_camera_path(&self) -> PathBuf {
        self.camera_path
            .lock()
            .map(|p| p.clone())
            .unwrap_or_default()
    }

    fn open_camera_with_retry(
        &self,
        max_wait: Duration,
    ) -> Result<CameraStream, (PathBuf, linux_hello_camera::CameraError)> {
        let mut cam_path = self.current_camera_path();

        // Fast path: camera is already ready at its known path
        match CameraStream::open(&cam_path, 640, 400) {
            Ok(stream) => return Ok(stream),
            Err(first_err) => {
                if max_wait.is_zero() {
                    return Err((cam_path, first_err));
                }

                let deadline = Instant::now() + max_wait;
                let mut last_err = first_err;

                while Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(150));

                    // If no explicit --camera was pinned, re-discover in case /dev/videoX renumbered after suspend
                    if self.preferred_cam.is_none() {
                        if let Some(ir_cam) = discover_cameras().into_iter().find(|c| c.is_ir) {
                            if ir_cam.path != cam_path {
                                log::info!(
                                    "IR camera path updated from {:?} to {:?}",
                                    cam_path,
                                    ir_cam.path
                                );
                                cam_path = ir_cam.path;
                                if let Ok(mut guard) = self.camera_path.lock() {
                                    *guard = cam_path.clone();
                                }
                            }
                        }
                    }

                    match CameraStream::open(&cam_path, 640, 400) {
                        Ok(stream) => return Ok(stream),
                        Err(e) => last_err = e,
                    }
                }

                Err((cam_path, last_err))
            }
        }
    }

    pub fn handle_request(&self, request: Request) -> Response {
        let _guard = match self.lock.lock() {
            Ok(g) => g,
            Err(_) => {
                return Response::Error {
                    message: "Internal mutex poisoned".into(),
                }
            }
        };

        match request {
            Request::Authenticate { username, timeout_ms } => {
                self.authenticate(&username, timeout_ms)
            }
            Request::Enroll { username, label } => {
                self.enroll(&username, &label)
            }
            Request::Status => {
                self.status()
            }
        }
    }

    fn authenticate(&self, username: &str, timeout_ms: u64) -> Response {
        let profile = match self.storage.load_profile(username) {
            Ok(Some(p)) => p,
            Ok(None) => {
                return Response::AuthResult {
                    success: false,
                    score: 0.0,
                    message: format!("User '{}' is not enrolled in linux-hello (expected {:?})", username, self.storage.user_path(username)),
                };
            }
            Err(e) => {
                return Response::Error {
                    message: format!("Failed to load profile for '{}': {}", username, e),
                };
            }
        };

        let start_time = Instant::now();
        let timeout = Duration::from_millis(timeout_ms);
        let open_retry_budget = Duration::from_millis(1500).min(timeout / 2);

        let mut stream = match self.open_camera_with_retry(open_retry_budget) {
            Ok(s) => s,
            Err((path, e)) => {
                return Response::Error {
                    message: format!("Failed to open camera {:?}: {}", path, e),
                };
            }
        };

        let mut best_score = -1.0f32;

        while start_time.elapsed() < timeout {
            // Read frame
            let frame = match stream.capture_frame(400) {
                Ok(f) => f,
                Err(_) => continue,
            };

            // Only skip pitch black or uninitialized frames
            if frame.mean_brightness < 5.0 {
                continue;
            }

            let faces = match self.engine.process_frame(&frame.gray_data, frame.width, frame.height) {
                Ok(f) => f,
                Err(_) => continue,
            };

            for face in faces {
                if !face.is_valid_human_face() {
                    continue;
                }

                let result = verify_face(&face, &profile, self.threshold);
                if result.best_score > best_score {
                    best_score = result.best_score;
                }

                if result.matched {
                    return Response::AuthResult {
                        success: true,
                        score: result.best_score,
                        message: format!(
                            "Authentication successful (matched: {:?}, score: {:.3})",
                            result.matched_label.unwrap_or_else(|| "default".into()),
                            result.best_score
                        ),
                    };
                }
            }
        }

        Response::AuthResult {
            success: false,
            score: best_score.max(0.0),
            message: format!(
                "Authentication timed out (best similarity score: {:.3}, threshold: {:.3})",
                best_score.max(0.0),
                self.threshold
            ),
        }
    }

    fn enroll(&self, username: &str, label: &str) -> Response {
        let mut stream = match self.open_camera_with_retry(Duration::from_millis(1500)) {
            Ok(s) => s,
            Err((path, e)) => {
                return Response::Error {
                    message: format!("Failed to open camera {:?}: {}", path, e),
                };
            }
        };

        let start_time = Instant::now();
        let timeout = Duration::from_secs(6);

        while start_time.elapsed() < timeout {
            let frame = match stream.capture_frame(400) {
                Ok(f) => f,
                Err(_) => continue,
            };

            if frame.mean_brightness < 5.0 {
                continue;
            }

            let faces = match self.engine.process_frame(&frame.gray_data, frame.width, frame.height) {
                Ok(f) => f,
                Err(_) => continue,
            };

            let valid_face = faces.into_iter().find(|f| f.is_valid_human_face());
            if let Some(face) = valid_face {
                let mut profile = self
                    .storage
                    .load_profile(username)
                    .unwrap_or(None)
                    .unwrap_or_else(|| UserProfile::new(username.to_string()));

                profile.add_embedding(face.embedding.clone(), label.to_string());
                if let Err(e) = self.storage.save_profile(&profile) {
                    return Response::Error {
                        message: format!("Failed to save profile: {}", e),
                    };
                }

                return Response::EnrollResult {
                    success: true,
                    score: face.score,
                    total_enrolled: profile.enrolled_embeddings.len(),
                    message: format!(
                        "Successfully enrolled face for user '{}' (label: '{}', total models: {})",
                        username,
                        label,
                        profile.enrolled_embeddings.len()
                    ),
                };
            }
        }

        Response::EnrollResult {
            success: false,
            score: 0.0,
            total_enrolled: 0,
            message: "No face detected in IR camera stream during enrollment. Ensure you are directly facing the camera.".into(),
        }
    }

    fn status(&self) -> Response {
        let cams = discover_cameras();
        let mut cam_path = self.current_camera_path();
        let mut camera_found = cams.iter().any(|c| c.path == cam_path);

        if !camera_found && self.preferred_cam.is_none() {
            if let Some(ir_cam) = cams.into_iter().find(|c| c.is_ir) {
                cam_path = ir_cam.path;
                if let Ok(mut guard) = self.camera_path.lock() {
                    *guard = cam_path.clone();
                }
                camera_found = true;
            }
        }

        let enrolled_users = self.storage.list_users().unwrap_or_default();

        Response::StatusResult {
            ready: true,
            camera_found,
            camera_path: cam_path.to_string_lossy().into_owned(),
            enrolled_users,
        }
    }
}
