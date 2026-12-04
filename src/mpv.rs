use std::ffi::{c_char, c_double, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::process::Command;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;

use libloading::Library;
use log::{info, warn};

const MPV_FORMAT_NONE: c_int = 0;
const MPV_FORMAT_STRING: c_int = 1;
const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_INT64: c_int = 4;
const MPV_FORMAT_DOUBLE: c_int = 5;

const MPV_EVENT_NONE: c_int = 0;
const MPV_EVENT_END_FILE: c_int = 7;
const MPV_EVENT_FILE_LOADED: c_int = 8;
const MPV_EVENT_PROPERTY_CHANGE: c_int = 22;

const MPV_END_FILE_REASON_EOF: c_int = 0;
const MPV_END_FILE_REASON_ERROR: c_int = 4;

const MPV_RENDER_PARAM_INVALID: c_int = 0;
const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
const MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;
const MPV_RENDER_PARAM_SW_SIZE: c_int = 17;
const MPV_RENDER_PARAM_SW_FORMAT: c_int = 18;
const MPV_RENDER_PARAM_SW_STRIDE: c_int = 19;
const MPV_RENDER_PARAM_SW_POINTER: c_int = 20;

const MPV_RENDER_UPDATE_FRAME: u64 = 1 << 0;

#[repr(C)]
struct MpvHandle {
    _private: [u8; 0],
}

#[repr(C)]
struct MpvRenderContext {
    _private: [u8; 0],
}

#[repr(C)]
struct MpvEventRaw {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct MpvEventPropertyRaw {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct MpvEventEndFileRaw {
    reason: c_int,
    error: c_int,
    playlist_entry_id: i64,
    playlist_insert_id: i64,
    playlist_insert_num_entries: c_int,
}

#[repr(C)]
struct MpvRenderParam {
    type_: c_int,
    data: *mut c_void,
}

type MpvRenderUpdateFn = unsafe extern "C" fn(cb_ctx: *mut c_void);

struct LibMpvApi {
    _lib: Library,
    mpv_create: unsafe extern "C" fn() -> *mut MpvHandle,
    mpv_initialize: unsafe extern "C" fn(*mut MpvHandle) -> c_int,
    mpv_terminate_destroy: unsafe extern "C" fn(*mut MpvHandle),
    mpv_command: unsafe extern "C" fn(*mut MpvHandle, *const *const c_char) -> c_int,
    mpv_set_option_string:
        unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int,
    mpv_set_property:
        unsafe extern "C" fn(*mut MpvHandle, *const c_char, c_int, *const c_void) -> c_int,
    mpv_set_property_string:
        unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int,
    mpv_get_property:
        unsafe extern "C" fn(*mut MpvHandle, *const c_char, c_int, *mut c_void) -> c_int,
    mpv_observe_property:
        unsafe extern "C" fn(*mut MpvHandle, u64, *const c_char, c_int) -> c_int,
    mpv_wait_event: unsafe extern "C" fn(*mut MpvHandle, c_double) -> *mut MpvEventRaw,
    mpv_free: unsafe extern "C" fn(*mut c_void),
    mpv_render_context_create: unsafe extern "C" fn(
        *mut *mut MpvRenderContext,
        *mut MpvHandle,
        *mut MpvRenderParam,
    ) -> c_int,
    mpv_render_context_set_update_callback:
        unsafe extern "C" fn(*mut MpvRenderContext, MpvRenderUpdateFn, *mut c_void),
    mpv_render_context_update: unsafe extern "C" fn(*mut MpvRenderContext) -> u64,
    mpv_render_context_render:
        unsafe extern "C" fn(*mut MpvRenderContext, *mut MpvRenderParam) -> c_int,
    mpv_render_context_free: unsafe extern "C" fn(*mut MpvRenderContext),
}

impl LibMpvApi {
    fn load() -> Result<Self, String> {
        configure_runtime_environment();
        #[cfg(target_os = "windows")]
        ensure_windows_dependencies();

        let mut candidates: Vec<PathBuf> = Vec::new();
        let lib_names: &[&str] = if cfg!(target_os = "windows") {
            &["mpv-2.dll", "libmpv-2.dll", "mpv-1.dll", "libmpv-1.dll", "mpv.dll"]
        } else if cfg!(target_os = "macos") {
            &["libmpv.2.dylib", "libmpv.1.dylib", "libmpv.dylib"]
        } else {
            &["libmpv.so.2", "libmpv.so", "libmpv.so.1"]
        };

        for dir in candidate_runtime_dirs() {
            for name in lib_names {
                candidates.push(dir.join(name));
            }
        }
        for name in lib_names {
            candidates.push(PathBuf::from(name));
        }

        let mut last_err = String::new();
        let mut loaded_lib = None;
        for candidate in candidates {
            match unsafe { Library::new(&candidate) } {
                Ok(lib) => {
                    info!("Loaded libmpv from {:?}", candidate);
                    loaded_lib = Some(lib);
                    break;
                }
                Err(e) => {
                    last_err = e.to_string();
                }
            }
        }

        let lib = loaded_lib.ok_or_else(|| {
            format!("Could not load libmpv shared library ({last_err}). Install libmpv-dev on Linux or place mpv-2.dll next to the executable on Windows.")
        })?;

        unsafe {
            let mpv_create = *lib.get(b"mpv_create\0").map_err(|e| e.to_string())?;
            let mpv_initialize = *lib.get(b"mpv_initialize\0").map_err(|e| e.to_string())?;
            let mpv_terminate_destroy = *lib
                .get(b"mpv_terminate_destroy\0")
                .map_err(|e| e.to_string())?;
            let mpv_command = *lib.get(b"mpv_command\0").map_err(|e| e.to_string())?;
            let mpv_set_option_string = *lib
                .get(b"mpv_set_option_string\0")
                .map_err(|e| e.to_string())?;
            let mpv_set_property = *lib.get(b"mpv_set_property\0").map_err(|e| e.to_string())?;
            let mpv_set_property_string = *lib
                .get(b"mpv_set_property_string\0")
                .map_err(|e| e.to_string())?;
            let mpv_get_property = *lib.get(b"mpv_get_property\0").map_err(|e| e.to_string())?;
            let mpv_observe_property = *lib
                .get(b"mpv_observe_property\0")
                .map_err(|e| e.to_string())?;
            let mpv_wait_event = *lib.get(b"mpv_wait_event\0").map_err(|e| e.to_string())?;
            let mpv_free = *lib.get(b"mpv_free\0").map_err(|e| e.to_string())?;
            let mpv_render_context_create = *lib
                .get(b"mpv_render_context_create\0")
                .map_err(|e| e.to_string())?;
            let mpv_render_context_set_update_callback = *lib
                .get(b"mpv_render_context_set_update_callback\0")
                .map_err(|e| e.to_string())?;
            let mpv_render_context_update = *lib
                .get(b"mpv_render_context_update\0")
                .map_err(|e| e.to_string())?;
            let mpv_render_context_render = *lib
                .get(b"mpv_render_context_render\0")
                .map_err(|e| e.to_string())?;
            let mpv_render_context_free = *lib
                .get(b"mpv_render_context_free\0")
                .map_err(|e| e.to_string())?;

            Ok(Self {
                _lib: lib,
                mpv_create,
                mpv_initialize,
                mpv_terminate_destroy,
                mpv_command,
                mpv_set_option_string,
                mpv_set_property,
                mpv_set_property_string,
                mpv_get_property,
                mpv_observe_property,
                mpv_wait_event,
                mpv_free,
                mpv_render_context_create,
                mpv_render_context_set_update_callback,
                mpv_render_context_update,
                mpv_render_context_render,
                mpv_render_context_free,
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackType {
    Audio,
    Sub,
    Video,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaTrack {
    pub id: i64,
    pub track_type: TrackType,
    pub title: Option<String>,
    pub lang: Option<String>,
    pub selected: bool,
}

impl MediaTrack {
    pub fn display_label(&self) -> String {
        if let Some(ref title) = self.title {
            if !title.is_empty() {
                return title.clone();
            }
        }
        if let Some(ref lang) = self.lang {
            if !lang.is_empty() {
                return lang.clone();
            }
        }
        match self.track_type {
            TrackType::Audio => format!("Audio {}", self.id),
            TrackType::Sub => format!("Sub {}", self.id),
            TrackType::Video => format!("Video {}", self.id),
            TrackType::Other(_) => format!("Track {}", self.id),
        }
    }
}

#[derive(Debug, Clone)]
pub enum MpvEvent {
    TimePosChanged(f64),
    DurationChanged(f64),
    CacheDurationChanged(f64),
    PauseChanged(bool),
    BufferingChanged(bool),
    FileLoaded,
    PlaybackError,
    TrackListChanged(Vec<MediaTrack>),
    VideoAspectChanged(f64),
    MediaTitleChanged(String),
    MouseMoved,
    EofReached,
}

unsafe extern "C" fn on_mpv_render_update(cb_ctx: *mut c_void) {
    if !cb_ctx.is_null() {
        let flag = &*(cb_ctx as *const AtomicBool);
        flag.store(true, Ordering::Release);
    }
}

/// Safe wrapper around `libmpv` client and software render context.
pub struct MpvPlayer {
    api: LibMpvApi,
    handle: *mut MpvHandle,
    render_ctx: *mut MpvRenderContext,
    frame_ready: Arc<AtomicBool>,
    frame_ready_raw: *const AtomicBool,
    pixel_buffer: Vec<u8>,
    buffer_size: (usize, usize),
    pub pause: bool,
    pub time_pos: Option<f64>,
    /// yt-dlp child feeding the current live stream through a pipe
    /// (Unix live playback only). Kept alive while mpv reads from
    /// `fd://<n>`; killed on stop / new play / drop so no orphaned
    /// yt-dlp keeps downloading after playback moves on.
    #[cfg(unix)]
    live_pipe: Option<LivePipe>,
}

/// Full-quality yt-dlp format selector, used for every URL (live
/// and VOD alike). A 720p60 cap on live streams was tried (PR #38)
/// and reverted: the user reported it made no difference — the
/// Linux cache still drained to 0 and refilled slowly — so the
/// segment fetch itself, not the bitrate, is the bottleneck.
/// Live streams therefore go back to full quality (up to 1080p60
/// source).
pub const VOD_YTDL_FORMAT: &str =
    "(bestvideo[dynamic_range=SDR][vcodec!^=av01]/bestvideo[vcodec!^=av01])+bestaudio/best";

/// A yt-dlp child process whose stdout is the live stream mpv reads
/// from via `fd://<n>`. The `ChildStdout` is kept alive for as long
/// as mpv is reading: dropping it would close the read end and
/// starve playback. mpv's plain `fd://` does not close the fd
/// after use (that is what `fdclose://` is for), so ownership
/// stays here and `stop_live_pipe` closes it.
#[cfg(unix)]
struct LivePipe {
    child: Child,
    stdout: Option<std::process::ChildStdout>,
}

/// Build the mpv URL for a pipe read end (`fd://<n>`). Pure
/// function, unit-testable without libmpv.
#[cfg(unix)]
fn pipe_fd_url(fd: std::os::unix::io::RawFd) -> String {
    format!("fd://{fd}")
}

/// Kill a live-pipe child and drop its stdout (best effort, never
/// panics). The read end is closed by dropping it, so a killed
/// yt-dlp cannot keep the pipe — or the download — alive.
#[cfg(unix)]
fn kill_live_pipe(pipe: &mut LivePipe) {
    let _ = pipe.child.kill();
    let _ = pipe.child.wait();
    pipe.stdout.take();
}

impl MpvPlayer {
    pub fn new() -> Result<Self, String> {
        let api = LibMpvApi::load()?;

        unsafe {
            let handle = (api.mpv_create)();
            if handle.is_null() {
                return Err("mpv_create() returned NULL".to_string());
            }

            let set_opt = |k: &str, v: &str| {
                if let (Ok(ck), Ok(cv)) = (CString::new(k), CString::new(v)) {
                    let rc = (api.mpv_set_option_string)(handle, ck.as_ptr(), cv.as_ptr());
                    if rc < 0 {
                        warn!("mpv_set_option_string({k}, {v}) failed with code {rc}");
                    }
                }
            };

            // Match all options from client.py plus libmpv render backend
            set_opt("vo", "libmpv");
            set_opt("sw-fast", "yes");
            set_opt("input-default-bindings", "yes");
            set_opt("input-vo-keyboard", "yes");
            set_opt("osc", "no");
            set_opt("cache", "yes");
            // Keep ~20s of demuxer readahead so a slow live HLS
            // segment does not immediately starve playback. On an old
            // libmpv these options simply warn and are ignored.
            set_opt("cache-secs", "20");
            set_opt("demuxer-readahead-secs", "20");
            set_opt("keep-open", "yes");
            // Reconnect options belong on both layers: `stream-lavf-o`
            // covers streamed (live / non-seekable) inputs, which mpv
            // otherwise never reconnects, and `demuxer-lavf-o` covers
            // HLS / lavf-demuxed inputs. Setting only one left live
            // Twitch/Kick HLS without a reconnect path on some libmpv
            // builds; setting both is harmless.
            // `reconnect_delay_max` is the cap on ffmpeg's backoff
            // between retries of a stalled segment/playlist fetch.
            // At 5s, repeated failures stacked into the
            // seconds-to-a-minute gaps seen on live streams (cache
            // drains to 0, nothing is fetched for a long time, then
            // playback resumes). 2s retries a stalled fetch sooner;
            // the app-level stall watchdog is the backstop if the
            // fetch still does not recover.
            set_opt(
                "stream-lavf-o",
                "reconnect=1,reconnect_streamed=1,reconnect_delay_max=2",
            );
            set_opt(
                "demuxer-lavf-o",
                "reconnect=1,reconnect_streamed=1,reconnect_delay_max=2",
            );
            set_opt("ytdl", "yes");
            set_opt("script-opts", "ytdl_hook-ytdl_path=yt-dlp");
            set_opt(
                "ytdl-raw-options",
                "extractor-args=youtube:player_client=visionos",
            );
            set_opt("hwdec", "no");
            set_opt("ytdl-format", VOD_YTDL_FORMAT);

            let init_rc = (api.mpv_initialize)(handle);
            if init_rc < 0 {
                (api.mpv_terminate_destroy)(handle);
                return Err(format!("mpv_initialize failed with code {init_rc}"));
            }

            // Create software render context so video frames can be drawn directly into egui textures
            let sw_api = CString::new("sw").unwrap();
            let mut params = [
                MpvRenderParam {
                    type_: MPV_RENDER_PARAM_API_TYPE,
                    data: sw_api.as_ptr() as *mut c_void,
                },
                MpvRenderParam {
                    type_: MPV_RENDER_PARAM_INVALID,
                    data: std::ptr::null_mut(),
                },
            ];

            let mut render_ctx: *mut MpvRenderContext = std::ptr::null_mut();
            let rc = (api.mpv_render_context_create)(
                &mut render_ctx,
                handle,
                params.as_mut_ptr(),
            );
            if rc < 0 || render_ctx.is_null() {
                warn!("mpv_render_context_create (sw) returned {rc}; continuing without embedded render context");
                render_ctx = std::ptr::null_mut();
            }

            let frame_ready = Arc::new(AtomicBool::new(false));
            let frame_ready_raw = Arc::as_ptr(&frame_ready);
            if !render_ctx.is_null() {
                (api.mpv_render_context_set_update_callback)(
                    render_ctx,
                    on_mpv_render_update,
                    frame_ready_raw as *mut c_void,
                );
            }

            // Observe the same properties as client.py
            let observe = |userdata: u64, prop: &str, fmt: c_int| {
                if let Ok(cprop) = CString::new(prop) {
                    (api.mpv_observe_property)(handle, userdata, cprop.as_ptr(), fmt);
                }
            };
            observe(1, "pause", MPV_FORMAT_FLAG);
            observe(2, "time-pos", MPV_FORMAT_DOUBLE);
            observe(3, "duration", MPV_FORMAT_DOUBLE);
            observe(4, "demuxer-cache-duration", MPV_FORMAT_DOUBLE);
            observe(5, "track-list/count", MPV_FORMAT_INT64);
            observe(6, "mouse-pos", MPV_FORMAT_NONE);
            observe(7, "video-out-params/aspect", MPV_FORMAT_DOUBLE);
            observe(8, "video-params/aspect", MPV_FORMAT_DOUBLE);
            observe(9, "dwidth", MPV_FORMAT_INT64);
            observe(10, "dheight", MPV_FORMAT_INT64);
            observe(11, "media-title", MPV_FORMAT_STRING);
            observe(12, "paused-for-cache", MPV_FORMAT_FLAG);
            observe(13, "eof-reached", MPV_FORMAT_FLAG);

            Ok(Self {
                api,
                handle,
                render_ctx,
                frame_ready,
                frame_ready_raw,
                pixel_buffer: Vec::new(),
                buffer_size: (0, 0),
                pause: true,
                time_pos: None,
                #[cfg(unix)]
                live_pipe: None,
            })
        }
    }

    /// Executes an mpv command array (e.g. `&["stop"]` or `&["loadfile", url, "replace"]`).
    pub fn command(&self, args: &[&str]) {
        let c_args: Vec<CString> = args
            .iter()
            .filter_map(|s| CString::new(*s).ok())
            .collect();
        let mut ptrs: Vec<*const c_char> = c_args.iter().map(|cs| cs.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe {
            (self.api.mpv_command)(self.handle, ptrs.as_ptr());
        }
    }

    pub fn play(&mut self, url: &str) {
        // A normal load replaces whatever was playing: stop a
        // live-pipe yt-dlp child from the previous stream first,
        // or it would keep downloading with nobody reading.
        #[cfg(unix)]
        self.stop_live_pipe();
        self.command(&["loadfile", url, "replace"]);
    }

    pub fn stop(&mut self) {
        #[cfg(unix)]
        self.stop_live_pipe();
        self.command(&["stop"]);
    }

    /// Play a live URL through a yt-dlp pipe (Unix only). Spawns
    /// `yt-dlp -f <uncapped selector> -o - --no-part --quiet
    /// --no-warnings <url>` with stdout piped, and loads
    /// `fd://<n>` into mpv, where <n> is the raw fd of the
    /// child's stdout. yt-dlp downloads HLS segments with its own
    /// HTTP client (persistent connections, retries) and writes a
    /// continuous stream, so mpv's cache fills from the pipe at
    /// yt-dlp's speed instead of ffmpeg's HLS demuxer stalling
    /// per segment. Returns `false` if yt-dlp could not be
    /// spawned — the caller falls back to the ytdl path.
    /// Any previous live pipe is stopped first.
    #[cfg(unix)]
    pub fn play_live_pipe(&mut self, url: &str) -> bool {
        self.stop_live_pipe();
        let ytdlp = resolve_ytdlp_executable();
        let mut cmd = Command::new(&ytdlp);
        cmd.args([
            "-f",
            VOD_YTDL_FORMAT,
            "-o",
            "-",
            "--no-part",
            "--quiet",
            "--no-warnings",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                warn!("Failed to spawn yt-dlp for live pipe on {url}: {e}");
                return false;
            }
        };
        let Some(stdout) = child.stdout.take() else {
            warn!("yt-dlp child for {url} has no piped stdout");
            let _ = child.kill();
            let _ = child.wait();
            return false;
        };
        let fd = stdout.as_raw_fd();
        let pipe_url = pipe_fd_url(fd);
        self.live_pipe = Some(LivePipe {
            child,
            stdout: Some(stdout),
        });
        info!("Live pipe: yt-dlp streaming {url} via {pipe_url}");
        // NB: load directly via `command`, not `play()`: `play()`
        // stops any live pipe first, which would kill the pipe we
        // have just started.
        self.command(&["loadfile", &pipe_url, "replace"]);
        true
    }

    /// Stop the live yt-dlp pipe, if any: kill the child and drop
    /// its stdout so no orphaned yt-dlp keeps downloading. Best
    /// effort; never panics. No-op when no pipe is running.
    #[cfg(unix)]
    pub fn stop_live_pipe(&mut self) {
        if let Some(mut pipe) = self.live_pipe.take() {
            kill_live_pipe(&mut pipe);
        }
    }

    pub fn set_pause(&mut self, paused: bool) {
        self.pause = paused;
        let flag: c_int = if paused { 1 } else { 0 };
        if let Ok(name) = CString::new("pause") {
            unsafe {
                (self.api.mpv_set_property)(
                    self.handle,
                    name.as_ptr(),
                    MPV_FORMAT_FLAG,
                    &flag as *const c_int as *const c_void,
                );
            }
        }
    }

    pub fn set_time_pos(&mut self, pos: f64) {
        self.time_pos = Some(pos);
        if let Ok(name) = CString::new("time-pos") {
            unsafe {
                (self.api.mpv_set_property)(
                    self.handle,
                    name.as_ptr(),
                    MPV_FORMAT_DOUBLE,
                    &pos as *const f64 as *const c_void,
                );
            }
        }
    }

    pub fn set_volume(&self, volume: f64) {
        if let Ok(name) = CString::new("volume") {
            unsafe {
                (self.api.mpv_set_property)(
                    self.handle,
                    name.as_ptr(),
                    MPV_FORMAT_DOUBLE,
                    &volume as *const f64 as *const c_void,
                );
            }
        }
    }

    pub fn set_audio_track(&self, track_id: Option<i64>) {
        let val = match track_id {
            Some(id) => id.to_string(),
            None => "no".to_string(),
        };
        self.set_property_str("aid", &val);
    }

    pub fn set_subtitle_track(&self, track_id: Option<i64>) {
        let val = match track_id {
            Some(id) => id.to_string(),
            None => "no".to_string(),
        };
        self.set_property_str("sid", &val);
    }

    pub fn update_cache_size(&self, value_mb: i64) {
        let bytes_val = value_mb.saturating_mul(1024 * 1024);
        self.set_property_str("cache", "yes");
        self.set_property_i64("demuxer-max-bytes", bytes_val);
        self.set_property_i64("demuxer-max-back-bytes", bytes_val);
    }

    /// Set the yt-dlp format selector for the next `play()` (see
    /// `VOD_YTDL_FORMAT`). Must be called before `play()` — mpv
    /// resolves the format when the URL is loaded, so changing it
    /// afterwards has no effect on the stream already playing.
    pub fn set_ytdl_format(&self, format: &str) {
        self.set_property_str("ytdl-format", format);
    }

    pub fn set_property_str(&self, prop: &str, value: &str) {
        if let (Ok(cprop), Ok(cval)) = (CString::new(prop), CString::new(value)) {
            unsafe {
                (self.api.mpv_set_property_string)(self.handle, cprop.as_ptr(), cval.as_ptr());
            }
        }
    }

    pub fn set_property_i64(&self, prop: &str, value: i64) {
        if let Ok(cprop) = CString::new(prop) {
            unsafe {
                (self.api.mpv_set_property)(
                    self.handle,
                    cprop.as_ptr(),
                    MPV_FORMAT_INT64,
                    &value as *const i64 as *const c_void,
                );
            }
        }
    }

    fn get_property_i64(&self, prop: &str) -> Option<i64> {
        let cprop = CString::new(prop).ok()?;
        let mut val: i64 = 0;
        let rc = unsafe {
            (self.api.mpv_get_property)(
                self.handle,
                cprop.as_ptr(),
                MPV_FORMAT_INT64,
                &mut val as *mut i64 as *mut c_void,
            )
        };
        if rc >= 0 {
            Some(val)
        } else {
            None
        }
    }

    fn get_property_double(&self, prop: &str) -> Option<f64> {
        let cprop = CString::new(prop).ok()?;
        let mut val: f64 = 0.0;
        let rc = unsafe {
            (self.api.mpv_get_property)(
                self.handle,
                cprop.as_ptr(),
                MPV_FORMAT_DOUBLE,
                &mut val as *mut f64 as *mut c_void,
            )
        };
        if rc >= 0 && val.is_finite() {
            Some(val)
        } else {
            None
        }
    }

    fn read_video_aspect(&self) -> Option<f64> {
        if let Some(aspect) = self.get_property_double("video-out-params/aspect") {
            if aspect > 0.01 {
                return Some(aspect);
            }
        }
        if let Some(aspect) = self.get_property_double("video-params/aspect") {
            if aspect > 0.01 {
                return Some(aspect);
            }
        }
        if let (Some(dw), Some(dh)) = (
            self.get_property_i64("dwidth"),
            self.get_property_i64("dheight"),
        ) {
            if dw > 0 && dh > 0 {
                return Some(dw as f64 / dh as f64);
            }
        }
        None
    }

    fn get_property_bool(&self, prop: &str) -> Option<bool> {
        let cprop = CString::new(prop).ok()?;
        let mut val: c_int = 0;
        let rc = unsafe {
            (self.api.mpv_get_property)(
                self.handle,
                cprop.as_ptr(),
                MPV_FORMAT_FLAG,
                &mut val as *mut c_int as *mut c_void,
            )
        };
        if rc >= 0 {
            Some(val != 0)
        } else {
            None
        }
    }

    fn get_property_string(&self, prop: &str) -> Option<String> {
        let cprop = CString::new(prop).ok()?;
        let mut ptr: *mut c_char = std::ptr::null_mut();
        let rc = unsafe {
            (self.api.mpv_get_property)(
                self.handle,
                cprop.as_ptr(),
                MPV_FORMAT_STRING,
                &mut ptr as *mut *mut c_char as *mut c_void,
            )
        };
        if rc >= 0 && !ptr.is_null() {
            let s = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
            unsafe {
                (self.api.mpv_free)(ptr as *mut c_void);
            }
            Some(s)
        } else {
            None
        }
    }

    pub fn get_media_title(&self) -> Option<String> {
        self.get_property_string("media-title")
    }

    pub fn is_idle(&self) -> bool {
        self.get_property_bool("idle-active").unwrap_or(false)
    }

    pub fn is_eof_reached(&self) -> bool {
        self.get_property_bool("eof-reached").unwrap_or(false)
    }

    fn read_track_list(&self) -> Vec<MediaTrack> {
        let count = self.get_property_i64("track-list/count").unwrap_or(0);
        let mut tracks = Vec::new();
        for i in 0..count {
            let id = self
                .get_property_i64(&format!("track-list/{i}/id"))
                .unwrap_or(i + 1);
            let raw_type = self
                .get_property_string(&format!("track-list/{i}/type"))
                .unwrap_or_default();
            let track_type = match raw_type.as_str() {
                "audio" => TrackType::Audio,
                "sub" => TrackType::Sub,
                "video" => TrackType::Video,
                other => TrackType::Other(other.to_string()),
            };
            let title = self.get_property_string(&format!("track-list/{i}/title"));
            let lang = self.get_property_string(&format!("track-list/{i}/lang"));
            let selected = self
                .get_property_bool(&format!("track-list/{i}/selected"))
                .unwrap_or(false);
            tracks.push(MediaTrack {
                id,
                track_type,
                title,
                lang,
                selected,
            });
        }
        tracks
    }

    /// Drains all queued `mpv` events without blocking.
    pub fn poll_events(&mut self) -> Vec<MpvEvent> {
        let mut out = Vec::new();
        loop {
            let ev_ptr = unsafe { (self.api.mpv_wait_event)(self.handle, 0.0) };
            if ev_ptr.is_null() {
                break;
            }
            let ev = unsafe { &*ev_ptr };
            if ev.event_id == MPV_EVENT_NONE {
                break;
            }
            match ev.event_id {
                MPV_EVENT_PROPERTY_CHANGE if !ev.data.is_null() => {
                    let prop = unsafe { &*(ev.data as *const MpvEventPropertyRaw) };
                    if !prop.name.is_null() {
                        let name = unsafe { CStr::from_ptr(prop.name).to_string_lossy() };
                        match name.as_ref() {
                            "pause" if prop.format == MPV_FORMAT_FLAG && !prop.data.is_null() => {
                                let flag = unsafe { *(prop.data as *const c_int) != 0 };
                                self.pause = flag;
                                out.push(MpvEvent::PauseChanged(flag));
                            }
                            "time-pos"
                                if prop.format == MPV_FORMAT_DOUBLE && !prop.data.is_null() =>
                            {
                                let val = unsafe { *(prop.data as *const f64) };
                                self.time_pos = Some(val);
                                out.push(MpvEvent::TimePosChanged(val));
                            }
                            "duration"
                                if prop.format == MPV_FORMAT_DOUBLE && !prop.data.is_null() =>
                            {
                                let val = unsafe { *(prop.data as *const f64) };
                                out.push(MpvEvent::DurationChanged(val));
                            }
                            "demuxer-cache-duration"
                                if prop.format == MPV_FORMAT_DOUBLE && !prop.data.is_null() =>
                            {
                                let val = unsafe { *(prop.data as *const f64) };
                                out.push(MpvEvent::CacheDurationChanged(val));
                            }
                            "track-list/count" => {
                                let tracks = self.read_track_list();
                                out.push(MpvEvent::TrackListChanged(tracks));
                            }
                            "video-out-params/aspect" | "video-params/aspect"
                                if prop.format == MPV_FORMAT_DOUBLE && !prop.data.is_null() =>
                            {
                                let val = unsafe { *(prop.data as *const f64) };
                                if val > 0.01 && val.is_finite() {
                                    out.push(MpvEvent::VideoAspectChanged(val));
                                }
                            }
                            "dwidth" | "dheight" => {
                                if let Some(aspect) = self.read_video_aspect() {
                                    out.push(MpvEvent::VideoAspectChanged(aspect));
                                }
                            }
                            "mouse-pos" => {
                                out.push(MpvEvent::MouseMoved);
                            }
                            "media-title"
                                if prop.format == MPV_FORMAT_STRING && !prop.data.is_null() =>
                            {
                                let raw_ptr = unsafe { *(prop.data as *const *const c_char) };
                                if !raw_ptr.is_null() {
                                    let s = unsafe {
                                        CStr::from_ptr(raw_ptr).to_string_lossy().into_owned()
                                    };
                                    out.push(MpvEvent::MediaTitleChanged(s));
                                }
                            }
                            "paused-for-cache"
                                if prop.format == MPV_FORMAT_FLAG && !prop.data.is_null() =>
                            {
                                let flag = unsafe { *(prop.data as *const c_int) != 0 };
                                out.push(MpvEvent::BufferingChanged(flag));
                            }
                            "eof-reached"
                                if prop.format == MPV_FORMAT_FLAG && !prop.data.is_null() =>
                            {
                                let flag = unsafe { *(prop.data as *const c_int) != 0 };
                                if flag {
                                    out.push(MpvEvent::EofReached);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                MPV_EVENT_FILE_LOADED => {
                    out.push(MpvEvent::FileLoaded);
                }
                MPV_EVENT_END_FILE if !ev.data.is_null() => {
                    let end_file = unsafe { &*(ev.data as *const MpvEventEndFileRaw) };
                    if end_file.reason == MPV_END_FILE_REASON_EOF {
                        out.push(MpvEvent::EofReached);
                    } else if end_file.reason == MPV_END_FILE_REASON_ERROR {
                        out.push(MpvEvent::PlaybackError);
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// If a new video frame is ready, renders it into an RGBA buffer of size `(width, height)`.
    pub fn render_frame_if_updated(&mut self, width: usize, height: usize) -> Option<&[u8]> {
        if self.render_ctx.is_null() || width == 0 || height == 0 {
            return None;
        }

        let size_changed = self.buffer_size != (width, height);
        let signalled = self.frame_ready.swap(false, Ordering::AcqRel);
        if !signalled && !size_changed {
            return None;
        }

        unsafe {
            let flags = (self.api.mpv_render_context_update)(self.render_ctx);
            if (flags & MPV_RENDER_UPDATE_FRAME) == 0 && !size_changed {
                return None;
            }

            let stride = width * 4;
            let needed = stride * height;
            if self.pixel_buffer.len() != needed {
                self.pixel_buffer.resize(needed, 0);
            }
            self.buffer_size = (width, height);

            let mut size: [c_int; 2] = [width as c_int, height as c_int];
            let fmt = CString::new("rgb0").unwrap();
            let mut stride_c: usize = stride;
            let mut block_for_target: c_int = 0;

            let mut params = [
                MpvRenderParam {
                    type_: MPV_RENDER_PARAM_SW_SIZE,
                    data: size.as_mut_ptr() as *mut c_void,
                },
                MpvRenderParam {
                    type_: MPV_RENDER_PARAM_SW_FORMAT,
                    data: fmt.as_ptr() as *mut c_void,
                },
                MpvRenderParam {
                    type_: MPV_RENDER_PARAM_SW_STRIDE,
                    data: &mut stride_c as *mut usize as *mut c_void,
                },
                MpvRenderParam {
                    type_: MPV_RENDER_PARAM_SW_POINTER,
                    data: self.pixel_buffer.as_mut_ptr() as *mut c_void,
                },
                MpvRenderParam {
                    type_: MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                    data: &mut block_for_target as *mut c_int as *mut c_void,
                },
                MpvRenderParam {
                    type_: MPV_RENDER_PARAM_INVALID,
                    data: std::ptr::null_mut(),
                },
            ];

            let rc = (self.api.mpv_render_context_render)(self.render_ctx, params.as_mut_ptr());
            if rc < 0 {
                return None;
            }

            // Ensure alpha channel is opaque (255) for egui::ColorImage::from_rgba_unmultiplied
            for chunk in self.pixel_buffer.chunks_exact_mut(4) {
                chunk[3] = 255;
            }

            Some(&self.pixel_buffer)
        }
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        // Kill a live-pipe yt-dlp child before destroying the mpv
        // handle: mpv may still be reading from the pipe, and the
        // child must not outlive the player.
        #[cfg(unix)]
        self.stop_live_pipe();
        unsafe {
            if !self.render_ctx.is_null() {
                (self.api.mpv_render_context_free)(self.render_ctx);
                self.render_ctx = std::ptr::null_mut();
            }
            if !self.handle.is_null() {
                (self.api.mpv_terminate_destroy)(self.handle);
                self.handle = std::ptr::null_mut();
            }
            let _ = self.frame_ready_raw;
        }
    }
}

/// Returns candidate directories to search for bundled binaries/DLLs (`mpv-2.dll`, `yt-dlp.exe`):
/// the executable directory, its parent/grandparent (for `target/release` or `target/debug`),
/// and the current working directory.
pub fn candidate_runtime_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(appdir) = std::env::var("APPDIR") {
        let appdir_bin = PathBuf::from(appdir).join("usr").join("bin");
        dirs.push(appdir_bin);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            dirs.push(exe_dir.to_path_buf());
            if let Some(parent) = exe_dir.parent() {
                dirs.push(parent.to_path_buf());
                if let Some(grandparent) = parent.parent() {
                    dirs.push(grandparent.to_path_buf());
                }
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if !dirs.iter().any(|d| d == &cwd) {
            dirs.push(cwd);
        }
    }
    dirs
}

/// Configures `LC_NUMERIC=C` and adds executable and user binary directories to `PATH`.
pub fn configure_runtime_environment() {
    extern "C" {
        fn setlocale(category: c_int, locale: *const c_char) -> *mut c_char;
    }
    #[cfg(target_os = "linux")]
    const LC_NUMERIC: c_int = 1;
    #[cfg(not(target_os = "linux"))]
    const LC_NUMERIC: c_int = 4;

    if let Ok(c_locale) = CString::new("C") {
        unsafe {
            setlocale(LC_NUMERIC, c_locale.as_ptr());
        }
    }

    let mut paths: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();

    for dir in candidate_runtime_dirs() {
        if !paths.iter().any(|p| p == &dir) {
            if cfg!(target_os = "windows") {
                paths.insert(0, dir);
            } else {
                paths.push(dir);
            }
        }
    }

    if cfg!(target_os = "linux") {
        if let Ok(home) = std::env::var("HOME") {
            let local_bin = PathBuf::from(home).join(".local").join("bin");
            if !paths.iter().any(|p| p == &local_bin) {
                paths.push(local_bin);
            }
        }
    }

    if let Ok(joined) = std::env::join_paths(paths) {
        std::env::set_var("PATH", joined);
    }
}

/// On Windows, when `AVCWT.exe` is launched by double-clicking, automatically downloads
/// `yt-dlp.exe` and `mpv-2.dll` next to the executable if they are not already present.
///
/// Downloads are done with plain Rust HTTPS (ureq + rustls) — no shell
/// scripts, no external downloader. The previous implementation spawned a
/// system shell to fetch the files, which is exactly the behaviour Windows
/// Defender flags as a trojan downloader.
/// Best effort, as before: any failure is logged and startup continues.
#[cfg(target_os = "windows")]
fn ensure_windows_dependencies() {
    let target_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));

    let has_mpv_dll = candidate_runtime_dirs().iter().any(|dir| {
        ["mpv-2.dll", "libmpv-2.dll", "mpv-1.dll", "libmpv-1.dll", "mpv.dll"]
            .iter()
            .any(|name| dir.join(name).exists())
    });

    let has_ytdlp = candidate_runtime_dirs()
        .iter()
        .any(|dir| dir.join("yt-dlp.exe").exists());

    if has_mpv_dll && has_ytdlp {
        return;
    }

    if !has_ytdlp {
        let dest = target_dir.join("yt-dlp.exe");
        match download_file(YTDLP_DOWNLOAD_URL, &dest) {
            Ok(()) => info!("Downloaded yt-dlp.exe to {}", dest.display()),
            Err(e) => {
                warn!("Failed to download yt-dlp.exe: {e}");
                let _ = std::fs::remove_file(&dest);
            }
        }
    }

    if !has_mpv_dll {
        match download_mpv_dll(&target_dir) {
            Ok(()) => info!("Downloaded mpv-2.dll to {}", target_dir.display()),
            Err(e) => warn!("Failed to download mpv-2.dll: {e}"),
        }
    }
}

#[cfg(target_os = "windows")]
const YTDLP_DOWNLOAD_URL: &str =
    "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";

#[cfg(target_os = "windows")]
const MPV_RELEASES_URL: &str =
    "https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases?per_page=10";

/// Download `url` (following redirects) to `dest` using ureq + rustls.
/// Windows-only; the Linux build never compiles this.
#[cfg(target_os = "windows")]
fn download_file(url: &str, dest: &std::path::Path) -> Result<(), String> {
    let mut reader = ureq::get(url)
        .set("User-Agent", "AVCWT")
        .call()
        .map_err(|e| e.to_string())?
        .into_reader();
    let mut file = std::fs::File::create(dest).map_err(|e| e.to_string())?;
    std::io::copy(&mut reader, &mut file).map_err(|e| e.to_string())?;
    Ok(())
}

/// Pick the mpv-dev .7z asset URL from a GitHub releases API payload:
/// the first release whose assets contain a file named
/// `mpv-dev-x86_64-20*.7z` that does not contain "v3" (same selection rule
/// as the old implementation). Pure function, so it is unit-testable on
/// any platform — the HTTP part stays Windows-only.
// Only called by the Windows-only downloader (and the unit test), so it
// would otherwise trip dead-code warnings on Linux.
#[allow(dead_code)]
fn select_mpv_dev_asset(releases: &serde_json::Value) -> Option<String> {
    let list = releases.as_array()?;
    for release in list {
        let Some(assets) = release.get("assets").and_then(|a| a.as_array()) else {
            continue;
        };
        for asset in assets {
            let Some(name) = asset.get("name").and_then(|n| n.as_str()) else {
                continue;
            };
            if name.starts_with("mpv-dev-x86_64-20")
                && name.ends_with(".7z")
                && !name.contains("v3")
            {
                return asset
                    .get("browser_download_url")
                    .and_then(|u| u.as_str())
                    .map(str::to_string);
            }
        }
    }
    None
}

/// Download the mpv-dev .7z from the latest matching GitHub release and
/// extract the mpv dll(s) next to the executable. Windows-only.
#[cfg(target_os = "windows")]
fn download_mpv_dll(target_dir: &std::path::Path) -> Result<(), String> {
    let body = ureq::get(MPV_RELEASES_URL)
        .set("User-Agent", "AVCWT")
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| e.to_string())?
        .into_string()
        .map_err(|e| e.to_string())?;
    let releases: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let asset_url = select_mpv_dev_asset(&releases)
        .ok_or_else(|| "No matching mpv-dev asset found in GitHub releases".to_string())?;

    let archive = target_dir.join("mpv-dev.7z");
    download_file(&asset_url, &archive)?;
    // If extraction fails, leave the .7z in place and report the error;
    // the caller logs it and startup continues.
    match extract_mpv_dlls(&archive, target_dir) {
        Ok(()) => {
            let _ = std::fs::remove_file(&archive);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Extract the mpv dll(s) from `archive` into `target_dir`.
///
/// Prefers `7z` (flat extract, as the old script did) and falls back to
/// `tar` (bsdtar on Windows 10+, which reads .7z). `tar` preserves archive
/// paths, so any dll found below `target_dir` afterwards is moved up to
/// its root, and the directories the extraction created are removed.
/// Runs the tool directly from Rust — no shell involved.
#[cfg(target_os = "windows")]
fn extract_mpv_dlls(
    archive: &std::path::Path,
    target_dir: &std::path::Path,
) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let archive_name = archive
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("mpv-dev.7z");

    // Snapshot the directory first so extraction leftovers can be cleaned up.
    let before: Vec<PathBuf> = std::fs::read_dir(target_dir)
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();

    let run = |exe: &str, args: &[&str]| -> std::io::Result<std::process::ExitStatus> {
        Command::new(exe)
            .args(args)
            .current_dir(target_dir)
            .creation_flags(CREATE_NO_WINDOW)
            .status()
    };

    // 7z first: `7z e <archive> *mpv*.dll -y` extracts flat.
    let seven_zip_ok = match run("7z", &["e", archive_name, "*mpv*.dll", "-y"]) {
        Ok(status) => status.success(),
        Err(_) => false,
    };
    if !seven_zip_ok {
        // Fall back to tar (bsdtar): `tar -xf <archive> *mpv*.dll`.
        let tar_ok = match run("tar", &["-xf", archive_name, "*mpv*.dll"]) {
            Ok(status) => status.success(),
            Err(e) => return Err(format!("Failed to run tar: {e}")),
        };
        if !tar_ok {
            return Err("Both 7z and tar failed to extract mpv-dev.7z".to_string());
        }
    }

    // Move any mpv dll found below target_dir up to its root.
    let mut found = Vec::new();
    collect_mpv_dlls(target_dir, &mut found, 0);
    for dll in &found {
        if let Some(name) = dll.file_name() {
            let dest = target_dir.join(name);
            if dll != &dest {
                let _ = std::fs::rename(dll, &dest);
            }
        }
    }

    // Remove directories the extraction created (anything not present before).
    for entry in std::fs::read_dir(target_dir)
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect::<Vec<_>>())
        .unwrap_or_default()
    {
        if entry.is_dir() && !before.contains(&entry) {
            let _ = std::fs::remove_dir_all(&entry);
        }
    }

    // libmpv-2.dll is renamed to mpv-2.dll, as before.
    let libmpv = target_dir.join("libmpv-2.dll");
    let mpv = target_dir.join("mpv-2.dll");
    if libmpv.is_file() && !mpv.is_file() {
        let _ = std::fs::rename(&libmpv, &mpv);
    }

    if mpv.is_file() || libmpv.is_file() || target_dir.join("mpv-1.dll").is_file() {
        Ok(())
    } else {
        Err("No mpv dll found after extracting mpv-dev.7z".to_string())
    }
}

/// Recursively collect files named `*mpv*.dll` under `dir` (depth-limited).
#[cfg(target_os = "windows")]
fn collect_mpv_dlls(dir: &std::path::Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.is_dir() {
            collect_mpv_dlls(&path, out, depth + 1);
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let lower = name.to_ascii_lowercase();
            if lower.contains("mpv") && lower.ends_with(".dll") {
                out.push(path);
            }
        }
    }
}

/// Resolves the path to `yt-dlp` (or `yt-dlp.exe` on Windows) from candidate runtime directories,
/// falling back to `"yt-dlp"` on the system `PATH`.
pub fn resolve_ytdlp_executable() -> String {
    // On Linux this used to ignore bundled copies entirely and rely only
    // on PATH, so an AppImage-bundled `yt-dlp` next to the executable was
    // never used. Check candidate dirs on every platform first.
    let bin_name = if cfg!(target_os = "windows") {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    for dir in candidate_runtime_dirs() {
        let candidate = dir.join(bin_name);
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "yt-dlp".to_string()
}

/// Asynchronously checks whether a URL is a livestream using `yt-dlp` (matching `_check_is_live` in `client.py`).
pub fn check_is_live_async(url: String, tx: Sender<(String, bool)>) {
    std::thread::spawn(move || {
        let is_live = if url.starts_with("http://") || url.starts_with("https://") {
            let mut cmd = Command::new(resolve_ytdlp_executable());
            cmd.args([
                "--dump-single-json",
                "--flat-playlist",
                "--quiet",
                "--no-warnings",
                &url,
            ]);
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            cmd.output()
                .ok()
                .and_then(|out| {
                    if out.status.success() {
                        serde_json::from_slice::<serde_json::Value>(&out.stdout).ok()
                    } else {
                        None
                    }
                })
                .and_then(|val| val.get("is_live")?.as_bool())
                .unwrap_or(false)
        } else {
            false
        };
        let _ = tx.send((url, is_live));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mpv_player_initialization_and_properties() {
        let mut player = MpvPlayer::new().expect("libmpv should initialize cleanly");
        assert_eq!(
            player.get_property_string("ytdl-raw-options").as_deref(),
            Some("extractor-args=youtube:player_client=visionos")
        );
        assert_eq!(
            player.get_property_string("ytdl-format").as_deref(),
            Some(VOD_YTDL_FORMAT)
        );
        // The format helper round-trips the (uncapped) selector
        // before the next loadfile.
        player.set_ytdl_format(VOD_YTDL_FORMAT);
        assert_eq!(
            player.get_property_string("ytdl-format").as_deref(),
            Some(VOD_YTDL_FORMAT)
        );
        assert_eq!(player.get_property_string("hwdec").as_deref(), Some("no"));
        assert_eq!(
            player.get_property_string("stream-lavf-o").as_deref(),
            Some("reconnect=1,reconnect_streamed=1,reconnect_delay_max=2")
        );
        assert_eq!(
            player.get_property_string("demuxer-lavf-o").as_deref(),
            Some("reconnect=1,reconnect_streamed=1,reconnect_delay_max=2")
        );
        player.update_cache_size(250);
        player.set_volume(80.0);
        player.set_pause(true);
        player.set_audio_track(None);
        player.set_subtitle_track(None);
        let _events = player.poll_events();
    }

    #[test]
    fn test_select_mpv_dev_asset() {
        // First release has only a v3 asset and a .zip — both must be
        // skipped; the matching asset in the second release wins.
        let payload = serde_json::json!([
            {
                "assets": [
                    {
                        "name": "mpv-dev-x86_64-v3-20251201-git-abcdef.7z",
                        "browser_download_url": "https://example.com/v3.7z"
                    },
                    {
                        "name": "mpv-dev-x86_64-20251201-git-abcdef.zip",
                        "browser_download_url": "https://example.com/not-7z.zip"
                    }
                ]
            },
            {
                "assets": [
                    {
                        "name": "mpv-dev-x86_64-20251201-git-abcdef.7z",
                        "browser_download_url": "https://example.com/mpv-dev.7z"
                    },
                    {
                        "name": "mpv-x86_64-20251201.7z",
                        "browser_download_url": "https://example.com/other.7z"
                    }
                ]
            },
            { "assets": [] },
            { "tag_name": "no-assets-here" }
        ]);
        assert_eq!(
            select_mpv_dev_asset(&payload).as_deref(),
            Some("https://example.com/mpv-dev.7z")
        );

        // A matching asset in the first release wins outright.
        let first_wins = serde_json::json!([
            {
                "assets": [
                    {
                        "name": "mpv-dev-x86_64-20250115-git-123456.7z",
                        "browser_download_url": "https://example.com/first.7z"
                    }
                ]
            },
            {
                "assets": [
                    {
                        "name": "mpv-dev-x86_64-20250201-git-999999.7z",
                        "browser_download_url": "https://example.com/second.7z"
                    }
                ]
            }
        ]);
        assert_eq!(
            select_mpv_dev_asset(&first_wins).as_deref(),
            Some("https://example.com/first.7z")
        );

        // Nothing matching anywhere -> None.
        assert_eq!(
            select_mpv_dev_asset(&serde_json::json!([])),
            None
        );
        assert_eq!(
            select_mpv_dev_asset(&serde_json::json!([
                {"assets": [{"name": "mpv-dev-x86_64-v3-20250101-git-abc.7z", "browser_download_url": "https://example.com/v3.7z"}]}
            ])),
            None
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_pipe_fd_url_format() {
        assert_eq!(pipe_fd_url(7), "fd://7");
        assert_eq!(pipe_fd_url(0), "fd://0");
        assert_eq!(pipe_fd_url(123), "fd://123");
    }

    #[test]
    #[cfg(unix)]
    fn test_kill_live_pipe_stops_dummy_child() {
        // A harmless `sleep` stands in for yt-dlp: no network,
        // no libmpv, just a child with a piped stdout.
        let mut child = Command::new("sleep")
            .arg("30")
            .stdout(Stdio::piped())
            .spawn()
            .expect("sleep should spawn");
        assert!(child.try_wait().expect("try_wait").is_none());
        let stdout = child.stdout.take();
        let mut pipe = LivePipe { child, stdout };
        kill_live_pipe(&mut pipe);
        assert!(pipe.stdout.is_none());
        assert!(pipe
            .child
            .try_wait()
            .expect("try_wait after kill")
            .is_some());
    }
}

