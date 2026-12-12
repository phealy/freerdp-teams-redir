//! C interface for the shim (plan §2.2). Every function runs inside `catch_unwind`; a panic must
//! never unwind into FreeRDP. Buffers are copied at the boundary.
//!
//! Differences from the plan's draft: channels are plain `int`s (an out-of-range value from C
//! would be undefined behaviour in a Rust enum), `tr_host_api` has a `close` callback for the
//! panic path, and `tr_core_wants_channel` lets the shim skip listeners for experiment run A.
//! Messages are addressed by connection id, not channel: the host opens several `webrtc.1`
//! connections at once, and each has its own conversation.

#![allow(non_camel_case_types)]

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};

use rpc::{Channel, Config, ConnId, Core, Host, LogLevel, SessionInfo};

pub const TR_CH_WEBRTC: c_int = 1;
pub const TR_CH_CPC: c_int = 2;

/// Callbacks into the shim. They may run on dispatcher or media threads and must be thread-safe.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct tr_host_api {
    pub user: *mut c_void,
    /// Sends one complete message on a connection. Returns 0 on success.
    pub write: Option<
        unsafe extern "C" fn(user: *mut c_void, conn: u32, data: *const u8, len: usize) -> c_int,
    >,
    /// Closes a connection.
    pub close: Option<unsafe extern "C" fn(user: *mut c_void, conn: u32)>,
    /// `level` uses wLog's numbering (0 trace … 4 error). `msg` is NUL-terminated.
    pub log: Option<unsafe extern "C" fn(user: *mut c_void, level: c_int, msg: *const c_char)>,
    pub video_control:
        Option<unsafe extern "C" fn(user: *mut c_void, window: u32, state: *const tr_video_state)>,
    pub video_frame: Option<
        unsafe extern "C" fn(
            user: *mut c_void,
            window: u32,
            width: u32,
            height: u32,
            y: *const u8,
            u: *const u8,
            v: *const u8,
        ),
    >,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct tr_video_state {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub mapping_id: u64,
    pub use_mapping: u32,
    pub visible: u32,
    pub mirror: u32,
    pub fit: u32,
    pub clip_enabled: u32,
    pub clip_left: i32,
    pub clip_top: i32,
    pub clip_right: i32,
    pub clip_bottom: i32,
}

type VideoState = Arc<Mutex<Option<tr_video_state>>>;

struct CVideoSurface {
    api: tr_host_api,
    states: Mutex<HashMap<u32, VideoState>>,
}

unsafe impl Send for CVideoSurface {}
unsafe impl Sync for CVideoSurface {}

impl CVideoSurface {
    fn update(&self, window: u32, edit: impl FnOnce(&mut tr_video_state)) {
        let element = self
            .states
            .lock()
            .unwrap()
            .entry(window)
            .or_insert_with(|| {
                Arc::new(Mutex::new(Some(tr_video_state {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                    mapping_id: 0,
                    use_mapping: 0,
                    visible: 1,
                    mirror: 0,
                    fit: 1,
                    clip_enabled: 0,
                    clip_left: 0,
                    clip_top: 0,
                    clip_right: 0,
                    clip_bottom: 0,
                })))
            })
            .clone();
        let mut state = element.lock().unwrap();
        let Some(state) = state.as_mut() else {
            return;
        };
        edit(state);
        if let Some(control) = self.api.video_control {
            // SAFETY: the shim copies state synchronously; api outlives this surface.
            unsafe { control(self.api.user, window, state) };
        }
    }
}

impl rpc::video::VideoSurface for CVideoSurface {
    fn occlusion(&self, window: u32, rect: Option<[i32; 4]>) {
        self.update(window, |state| {
            state.clip_enabled = u32::from(rect.is_some());
            if let Some([left, top, right, bottom]) = rect {
                (
                    state.clip_left,
                    state.clip_top,
                    state.clip_right,
                    state.clip_bottom,
                ) = (left, top, right, bottom);
            }
        });
    }

    fn geometry(&self, window: u32, rect: Option<[i32; 4]>, mapping: Option<u64>) {
        self.update(window, |state| {
            if let Some([left, top, right, bottom]) = rect {
                (state.left, state.top, state.right, state.bottom) = (left, top, right, bottom);
            }
            if let Some(id) = mapping {
                state.mapping_id = id;
                state.use_mapping = 1;
            }
        });
    }

    fn frame(&self, window: u32, frame: &media::VideoFrame) {
        let w = frame.width as usize;
        let h = frame.height as usize;
        if w == 0
            || h == 0
            || w > 4096
            || h > 4096
            || frame.y.len() < w * h
            || frame.u.len() < w.div_ceil(2) * h.div_ceil(2)
            || frame.v.len() < w.div_ceil(2) * h.div_ceil(2)
        {
            return;
        }
        let element = self.states.lock().unwrap().get(&window).cloned();
        let Some(element) = element else {
            return;
        };
        let state = element.lock().unwrap();
        if state.is_none() {
            return;
        }
        if let Some(submit) = self.api.video_frame {
            // SAFETY: VideoFrame contains tightly packed owned I420 planes. The shim copies
            // them before returning; the per-stream lock serializes submission with destruction.
            unsafe {
                submit(
                    self.api.user,
                    window,
                    frame.width,
                    frame.height,
                    frame.y.as_ptr(),
                    frame.u.as_ptr(),
                    frame.v.as_ptr(),
                )
            };
        }
    }

    fn control(&self, message: videoipc::Message) {
        use videoipc::Message;
        match message {
            Message::Close { window } => {
                let element = self.states.lock().unwrap().get(&window).cloned();
                let Some(element) = element else {
                    return;
                };
                let mut state = element.lock().unwrap();
                if state.take().is_some()
                    && let Some(control) = self.api.video_control
                {
                    // SAFETY: null state explicitly destroys a surface.
                    unsafe { control(self.api.user, window, std::ptr::null()) };
                }
                let mut states = self.states.lock().unwrap();
                if states
                    .get(&window)
                    .is_some_and(|current| Arc::ptr_eq(current, &element))
                {
                    states.remove(&window);
                }
            }
            Message::Visible { window, visible } => {
                self.update(window, |s| s.visible = u32::from(visible))
            }
            Message::Mirror { window, mirrored } => {
                self.update(window, |s| s.mirror = u32::from(mirrored))
            }
            Message::Fit { window, fit } => self.update(window, |s| s.fit = fit as u32),
            _ => {}
        }
    }
}

impl Drop for CVideoSurface {
    fn drop(&mut self) {
        if let Some(control) = self.api.video_control {
            for (window, element) in self.states.get_mut().unwrap() {
                // SAFETY: dropping the core joins its dispatcher and stops its video producers.
                if element.lock().unwrap().take().is_some() {
                    unsafe { control(self.api.user, *window, std::ptr::null()) };
                }
            }
        }
    }
}

pub struct tr_core {
    core: Core,
}

struct CHost {
    api: tr_host_api,
    video: Option<Arc<CVideoSurface>>,
}

// The shim guarantees the callbacks and `user` are usable from any thread.
unsafe impl Send for CHost {}
unsafe impl Sync for CHost {}

fn channel_from(ch: c_int) -> Option<Channel> {
    match ch {
        TR_CH_WEBRTC => Some(Channel::Webrtc),
        TR_CH_CPC => Some(Channel::Cpc),
        _ => None,
    }
}

impl Host for CHost {
    fn video_surface(&self) -> Option<Arc<dyn rpc::video::VideoSurface>> {
        self.video
            .as_ref()
            .map(|v| v.clone() as Arc<dyn rpc::video::VideoSurface>)
    }
    fn write(&self, conn: ConnId, data: &[u8]) -> bool {
        match self.api.write {
            // SAFETY: the shim supplied the callback with this contract.
            Some(f) => unsafe { f(self.api.user, conn, data.as_ptr(), data.len()) == 0 },
            None => false,
        }
    }

    fn close(&self, conn: ConnId) {
        if let Some(f) = self.api.close {
            // SAFETY: as above.
            unsafe { f(self.api.user, conn) }
        }
    }

    fn log(&self, level: LogLevel, msg: &str) {
        if let Some(f) = self.api.log {
            let text: Vec<u8> = msg
                .bytes()
                .filter(|&b| b != 0)
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: `text` is NUL-terminated and outlives the call.
            unsafe { f(self.api.user, level as c_int, text.as_ptr().cast()) }
        }
    }
}

unsafe fn c_str(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: the caller passes a NUL-terminated string.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// Creates the core. `session_json` is `{"display":{"width":W,"height":H},"client":{"name":..,"version":..}}`.
/// Returns NULL on failure.
///
/// # Safety
/// `api` must point to a valid `tr_host_api` (copied), `session_json` to a NUL-terminated string or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tr_core_new(
    api: *const tr_host_api,
    session_json: *const c_char,
) -> *mut tr_core {
    catch_unwind(AssertUnwindSafe(|| {
        if api.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: checked non-null; the struct is plain data.
        let api = unsafe { std::ptr::read(api) };
        let session = SessionInfo::from_json(&unsafe { c_str(session_json) });
        let video = (api.video_frame.is_some() && api.video_control.is_some()).then(|| {
            Arc::new(CVideoSurface {
                api,
                states: Mutex::new(HashMap::new()),
            })
        });
        let core = Core::new(
            Arc::new(CHost { api, video }),
            Config::from_env(),
            session,
            engine(),
        );
        Box::into_raw(Box::new(tr_core { core }))
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// The media engine: libwebrtc, or with `--no-default-features` the fake one, for builds that only
/// exercise the protocol and must not download libwebrtc.
#[cfg(feature = "libwebrtc")]
fn engine() -> Arc<dyn media::MediaEngine> {
    Arc::new(media::lk::LkEngine::new())
}

#[cfg(not(feature = "libwebrtc"))]
fn engine() -> Arc<dyn media::MediaEngine> {
    Arc::new(media::fake::FakeEngine::default())
}

/// Whether the shim should listen on `ch` (experiment run A and the off switch say no).
///
/// # Safety
/// `c` must come from `tr_core_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tr_core_wants_channel(c: *const tr_core, ch: c_int) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: per the contract above.
        let (Some(c), Some(ch)) = (unsafe { c.as_ref() }, channel_from(ch)) else {
            return 0;
        };
        c.core.wants_channel(ch) as c_int
    }))
    .unwrap_or(0)
}

/// A connection was accepted on channel `ch`. `conn` must be unique for the life of the core.
///
/// # Safety
/// `c` must come from `tr_core_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tr_core_channel_opened(c: *mut tr_core, ch: c_int, conn: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let (Some(c), Some(ch)) = (unsafe { c.as_ref() }, channel_from(ch)) {
            c.core.channel_opened(conn, ch);
        }
    }));
}

/// Queues one complete message; the buffer is copied.
///
/// # Safety
/// `c` must come from `tr_core_new`; `data` must be valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tr_core_data(c: *mut tr_core, conn: u32, data: *const u8, len: usize) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if data.is_null() {
            return;
        }
        if let Some(c) = unsafe { c.as_ref() } {
            // SAFETY: per the contract above.
            c.core
                .data(conn, unsafe { std::slice::from_raw_parts(data, len) });
        }
    }));
}

/// # Safety
/// `c` must come from `tr_core_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tr_core_channel_closed(c: *mut tr_core, conn: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(c) = unsafe { c.as_ref() } {
            c.core.channel_closed(conn);
        }
    }));
}

/// # Safety
/// `c` must come from `tr_core_new`; `session_json` a NUL-terminated string or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tr_core_session_changed(c: *mut tr_core, session_json: *const c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(c) = unsafe { c.as_ref() } {
            c.core
                .session_changed(SessionInfo::from_json(&unsafe { c_str(session_json) }));
        }
    }));
}

/// Stops the dispatcher thread and frees the core. The shim must not hold a lock the host
/// callbacks take while calling this, since it waits for the thread to finish.
///
/// # Safety
/// `c` must come from `tr_core_new` and is invalid afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tr_core_free(c: *mut tr_core) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !c.is_null() {
            // SAFETY: ownership returns from the shim.
            drop(unsafe { Box::from_raw(c) });
        }
    }));
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::sync::{Condvar, Mutex, mpsc};
    use std::time::Duration;

    use super::*;

    static WRITES: Mutex<Vec<(u32, Vec<u8>)>> = Mutex::new(Vec::new());

    #[derive(Default)]
    struct VideoCalls {
        states: Vec<Option<tr_video_state>>,
        frames: usize,
    }

    unsafe extern "C" fn video_control(user: *mut c_void, _: u32, state: *const tr_video_state) {
        // SAFETY: this test supplies a live Mutex for the duration of all callbacks.
        let calls = unsafe { &*user.cast::<Mutex<VideoCalls>>() };
        calls
            .lock()
            .unwrap()
            .states
            .push(unsafe { state.as_ref() }.copied());
    }

    unsafe extern "C" fn video_frame(
        user: *mut c_void,
        _: u32,
        _: u32,
        _: u32,
        _: *const u8,
        _: *const u8,
        _: *const u8,
    ) {
        // SAFETY: same test-owned callback state as video_control.
        let calls = unsafe { &*user.cast::<Mutex<VideoCalls>>() };
        calls.lock().unwrap().frames += 1;
    }

    struct BlockingVideoCalls {
        frames: mpsc::Sender<u32>,
        closed: mpsc::Sender<u32>,
        release: Mutex<bool>,
        ready: Condvar,
    }

    impl BlockingVideoCalls {
        fn unblock(&self) {
            *self.release.lock().unwrap() = true;
            self.ready.notify_all();
        }
    }

    unsafe extern "C" fn blocking_video_control(
        user: *mut c_void,
        window: u32,
        state: *const tr_video_state,
    ) {
        // SAFETY: the test owns this state until every callback thread has joined.
        let calls = unsafe { &*user.cast::<BlockingVideoCalls>() };
        if state.is_null() {
            let _ = calls.closed.send(window);
        }
    }

    unsafe extern "C" fn blocking_video_frame(
        user: *mut c_void,
        window: u32,
        _: u32,
        _: u32,
        _: *const u8,
        _: *const u8,
        _: *const u8,
    ) {
        // SAFETY: same test-owned callback state as blocking_video_control.
        let calls = unsafe { &*user.cast::<BlockingVideoCalls>() };
        let _ = calls.frames.send(window);
        if window == 1 {
            let _release = calls
                .ready
                .wait_while(calls.release.lock().unwrap(), |release| !*release)
                .unwrap();
        }
    }

    fn blocking_video_surface(calls: &BlockingVideoCalls) -> CVideoSurface {
        CVideoSurface {
            api: tr_host_api {
                user: (calls as *const BlockingVideoCalls).cast_mut().cast(),
                write: None,
                close: None,
                log: None,
                video_control: Some(blocking_video_control),
                video_frame: Some(blocking_video_frame),
            },
            states: Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn blocked_video_stream_does_not_block_another_stream() {
        use rpc::video::VideoSurface;
        let (frames, received) = mpsc::channel();
        let (closed, _) = mpsc::channel();
        let calls = BlockingVideoCalls {
            frames,
            closed,
            release: Mutex::new(false),
            ready: Condvar::new(),
        };
        let video = blocking_video_surface(&calls);
        video.geometry(1, None, Some(1));
        video.geometry(2, None, Some(2));
        let frame = media::VideoFrame {
            width: 2,
            height: 2,
            y: vec![16; 4],
            u: vec![128],
            v: vec![128],
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(|| video.frame(1, &frame));
            let first_ready = received.recv_timeout(Duration::from_secs(5));
            let second = scope.spawn(|| {
                video.control(videoipc::Message::Mirror {
                    window: 2,
                    mirrored: true,
                });
                video.frame(2, &frame);
            });
            let second_ready = received.recv_timeout(Duration::from_secs(5));
            calls.unblock();
            first.join().unwrap();
            second.join().unwrap();
            assert_eq!(first_ready, Ok(1));
            assert_eq!(second_ready, Ok(2));
        });
    }

    #[test]
    fn closing_video_waits_for_its_frame_and_rejects_late_frames() {
        use rpc::video::VideoSurface;
        let (frames, received) = mpsc::channel();
        let (closed, destroyed) = mpsc::channel();
        let calls = BlockingVideoCalls {
            frames,
            closed,
            release: Mutex::new(false),
            ready: Condvar::new(),
        };
        let video = blocking_video_surface(&calls);
        video.geometry(1, None, Some(1));
        let frame = media::VideoFrame {
            width: 2,
            height: 2,
            y: vec![16; 4],
            u: vec![128],
            v: vec![128],
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(|| video.frame(1, &frame));
            let first_ready = received.recv_timeout(Duration::from_secs(5));
            let close = scope.spawn(|| video.control(videoipc::Message::Close { window: 1 }));
            let early_close = destroyed.recv_timeout(Duration::from_millis(100));
            calls.unblock();
            first.join().unwrap();
            close.join().unwrap();
            assert_eq!(first_ready, Ok(1));
            assert_eq!(early_close, Err(mpsc::RecvTimeoutError::Timeout));
            assert_eq!(destroyed.recv_timeout(Duration::from_secs(5)), Ok(1));
        });
        video.frame(1, &frame);
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn embedded_video_tracks_mapping_visibility_and_stops_frames_after_close() {
        use rpc::video::VideoSurface;
        let calls = Mutex::new(VideoCalls::default());
        let api = tr_host_api {
            user: (&calls as *const Mutex<VideoCalls>).cast_mut().cast(),
            write: None,
            close: None,
            log: None,
            video_control: Some(video_control),
            video_frame: Some(video_frame),
        };
        let video = CVideoSurface {
            api,
            states: Mutex::new(HashMap::new()),
        };
        video.geometry(7, Some([-100, 0, 100, 100]), None);
        video.geometry(7, None, Some(u64::MAX));
        video.occlusion(7, Some([-100, 0, 100, 20]));
        video.control(videoipc::Message::Visible {
            window: 7,
            visible: false,
        });
        video.control(videoipc::Message::Mirror {
            window: 7,
            mirrored: true,
        });
        {
            let calls = calls.lock().unwrap();
            let last = calls.states.last().unwrap().unwrap();
            assert_eq!(last.left, -100);
            assert_eq!(last.mapping_id, u64::MAX);
            assert_eq!((last.use_mapping, last.visible, last.mirror), (1, 0, 1));
            assert_eq!(last.clip_enabled, 1);
            assert_eq!(
                (
                    last.clip_left,
                    last.clip_top,
                    last.clip_right,
                    last.clip_bottom
                ),
                (-100, 0, 100, 20)
            );
        }
        video.occlusion(7, None);
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .states
                .last()
                .unwrap()
                .unwrap()
                .clip_enabled,
            0
        );
        let frame = media::VideoFrame {
            width: 2,
            height: 2,
            y: vec![16; 4],
            u: vec![128],
            v: vec![128],
        };
        video.frame(7, &frame);
        video.frame(
            7,
            &media::VideoFrame {
                y: vec![],
                ..frame.clone()
            },
        );
        video.control(videoipc::Message::Close { window: 7 });
        video.frame(7, &frame);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.frames, 1);
        assert!(calls.states.last().unwrap().is_none());
    }

    unsafe extern "C" fn write(_: *mut c_void, conn: u32, data: *const u8, len: usize) -> c_int {
        WRITES.lock().unwrap().push((
            conn,
            unsafe { std::slice::from_raw_parts(data, len) }.to_vec(),
        ));
        0
    }

    #[test]
    fn round_trip_through_the_c_interface() {
        let api = tr_host_api {
            user: std::ptr::null_mut(),
            write: Some(write),
            close: None,
            log: None,
            video_control: None,
            video_frame: None,
        };
        let session = CString::new(r#"{"display":{"width":800,"height":600}}"#).unwrap();
        unsafe {
            let c = tr_core_new(&api, session.as_ptr());
            assert!(!c.is_null());
            assert_eq!(tr_core_wants_channel(c, TR_CH_WEBRTC), 1);
            assert_eq!(tr_core_wants_channel(c, 99), 0);
            tr_core_channel_opened(c, TR_CH_CPC, 7);
            tr_core_channel_opened(c, 99, 8); // ignored, not UB
            let ping = br#"{"contentType":"scpie","messageName":"Ping"}"#;
            tr_core_data(c, 7, ping.as_ptr(), ping.len());
            tr_core_data(c, 8, ping.as_ptr(), ping.len()); // unknown connection: dropped
            tr_core_free(c); // drains the queue before returning
        }
        let w = WRITES.lock().unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].0, 7);
        assert_eq!(w[0].1, br#"{"contentType":"scpie","messageName":"Pong"}"#);
    }
}
