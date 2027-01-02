//! A connected camera and the thread that owns it.
//!
//! PTP allows one transaction at a time, and the Windows transport is bound to
//! its thread, so each camera gets a dedicated thread to which the backend sends
//! closures. Between them the thread polls the camera and keeps it awake. One
//! thread per camera: a long exposure on one never stalls another.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use super::driver::{Driver, Vendor};
use super::protocol::PtpError;
use super::session::Session;
use super::transport;
use crate::camera::CameraError;

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// Runs on the camera thread. Returns whether the link to the camera failed.
type Job = Box<dyn FnOnce(&mut dyn Driver, &mut Session) -> bool + Send>;

enum Message {
    Run(Job),
    Close { done: mpsc::Sender<()> },
}

pub struct Connection {
    messages: mpsc::Sender<Message>,
    alive: Arc<AtomicBool>,
    pub model: String,
}

impl Connection {
    /// Connects to a camera and prepares it. Blocks until it is ready.
    pub fn open(vendor: &'static Vendor, native_id: &str) -> Result<Self, CameraError> {
        let (messages, inbox) = mpsc::channel();
        let (ready, outcome) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let (flag, id) = (alive.clone(), native_id.to_string());
        std::thread::Builder::new()
            .name("ptp-camera".into())
            .spawn(move || {
                match prepare(vendor, &id) {
                    Ok((mut driver, mut session)) => {
                        let _ = ready.send(Ok(session.info.model.clone()));
                        run(driver.as_mut(), &mut session, &inbox);
                    }
                    Err(e) => {
                        let _ = ready.send(Err(e));
                    }
                }
                flag.store(false, Ordering::SeqCst);
            })
            .map_err(|e| CameraError::Backend(format!("cannot start the camera thread: {e}")))?;
        let model = outcome
            .recv()
            .map_err(|_| CameraError::Backend("the camera thread stopped unexpectedly".into()))??;
        Ok(Self { messages, alive, model })
    }

    /// False once the camera was unplugged, switched off, or closed.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Runs `f` on the camera thread and waits for its result.
    pub fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut dyn Driver, &mut Session) -> Result<T, PtpError> + Send + 'static,
    ) -> Result<T, CameraError> {
        let (reply, result) = mpsc::channel();
        let job: Job = Box::new(move |driver, session| {
            let outcome = f(driver, session);
            let link_failed = matches!(outcome, Err(PtpError::Transport(_)));
            let _ = reply.send(outcome);
            link_failed
        });
        // Either channel is closed when the thread ended: the camera is gone.
        self.messages.send(Message::Run(job)).map_err(|_| CameraError::NotConnected)?;
        Ok(result.recv().map_err(|_| CameraError::NotConnected)??)
    }

    /// Gives the camera back, waiting up to `limit` for what it is doing to end.
    pub fn close(&self, limit: Duration) {
        let (done, closed) = mpsc::channel();
        if self.messages.send(Message::Close { done }).is_ok() {
            let _ = closed.recv_timeout(limit);
        }
    }
}

fn prepare(vendor: &Vendor, native_id: &str) -> Result<(Box<dyn Driver>, Session), PtpError> {
    let mut session = Session::open(transport::open(native_id)?)?;
    let Some(mut driver) = (vendor.driver)(&session.info) else {
        session.close();
        return Err(PtpError::NotSupported);
    };
    session.info.model = (vendor.name)(&session.info.model);
    if let Err(e) = driver.open(&mut session) {
        driver.close(&mut session);
        session.close();
        return Err(e);
    }
    Ok((driver, session))
}

fn run(driver: &mut dyn Driver, session: &mut Session, inbox: &mpsc::Receiver<Message>) {
    let mut last_poll = Instant::now();
    let mut last_keep_alive = Instant::now();
    let done = loop {
        let message = inbox.recv_timeout(POLL_INTERVAL.saturating_sub(last_poll.elapsed()));
        let mut link_failed = match message {
            Ok(Message::Run(job)) => job(driver, session),
            Ok(Message::Close { done }) => break Some(done),
            Err(mpsc::RecvTimeoutError::Timeout) => false,
            Err(mpsc::RecvTimeoutError::Disconnected) => break None,
        };
        // Also reached under a steady flow of jobs, such as live view.
        if !link_failed && last_poll.elapsed() >= POLL_INTERVAL {
            let mut outcome = driver.poll(session);
            if outcome.is_ok() && last_keep_alive.elapsed() >= KEEP_ALIVE_INTERVAL {
                outcome = driver.keep_alive(session);
                last_keep_alive = Instant::now();
            }
            last_poll = Instant::now();
            link_failed = matches!(outcome, Err(PtpError::Transport(_)));
        }
        // One failed transfer is not the end, a camera that stays silent is.
        if link_failed && !session.is_alive() {
            eprintln!("[ptp] {} disconnected unexpectedly", session.info.model);
            return;
        }
    };
    driver.close(session);
    session.close();
    if let Some(done) = done {
        let _ = done.send(());
    }
}
