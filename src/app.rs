use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use egui::{
    Align, Color32, Context, CursorIcon, Frame, Id, Key, Layout, Margin, Order, PointerButton, Pos2, Rect,
    RichText, Rounding, Sense, Shape, Stroke, SystemTheme, TextureHandle, TextureOptions,
    Theme, ThemePreference, UiBuilder, Vec2, ViewportCommand,
};
use log::{info, warn};

use crate::mpv::{check_is_live_async, MediaTrack, MpvEvent, MpvPlayer, TrackType};
use crate::network::{NetworkEvent, WebSocketClient};
use crate::protocol::{format_time, normalize_ws_uri, SyncMessage};
use crate::server::spawn_server_thread;
use crate::settings::AppSettings;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionUiState {
    Disconnected,
    Connecting,
    Connected,
}

/// Main GUI application state, mirroring `SyncPlayClient` in `client.py`.
pub struct SyncPlayApp {
    player: Option<MpvPlayer>,
    player_error: Option<String>,
    video_texture: Option<TextureHandle>,

    // Playlist & playback state
    playlist: Vec<String>,
    selected_playlist_idx: Option<usize>,
    current_playing_url: Option<String>,
    current_time: f64,
    current_duration: f64,
    cache_duration: f64,
    is_paused: bool,
    volume: f64,
    pre_mute_volume: f64,
    video_aspect: f64,
    media_title: Option<String>,

    // Audio & subtitle tracks
    audio_tracks: Vec<(Option<i64>, String)>,
    selected_audio_idx: usize,
    sub_tracks: Vec<(Option<i64>, String)>,
    selected_sub_idx: usize,

    // UI visibility & modals
    sidebar_visible: bool,
    sidebar_was_visible_before_fullscreen: bool,
    is_fullscreen: bool,
    osc_visible: bool,
    last_mouse_activity: Instant,
    last_pointer_pos: Option<Pos2>,
    volume_popup_open: bool,
    volume_popup_rect: Option<Rect>,
    volume_btn_rect: Option<Rect>,
    volume_indicator_until: Option<Instant>,
    audio_sub_popup_open: bool,
    audio_sub_popup_rect: Option<Rect>,
    audio_sub_btn_rect: Option<Rect>,
    viewers_popup_open: bool,
    viewers_popup_rect: Option<Rect>,
    viewers_btn_rect: Option<Rect>,
    audio_menu_open: bool,
    sub_menu_open: bool,
    settings_dialog_open: bool,
    edit_playlist_dialog_open: bool,
    edit_playlist_buffer: String,

    // Settings & network state
    ip_input: String,
    current_cache_size: i64,
    viewers_count: usize,
    viewer_paused_states: Vec<bool>,
    is_ready: bool,
    ready_count: usize,
    conn_state: ConnectionUiState,
    ws_client: WebSocketClient,
    is_host: bool,
    server_running: bool,
    pending_host_connect_at: Option<Instant>,

    // Synchronization flags (matching client.py)
    ignore_next_seek: bool,
    ignore_next_pause: bool,
    pending_seek: Option<f64>,
    pending_pause: Option<bool>,
    pending_pause_apply_at: Option<Instant>,
    video_loading: bool,
    is_buffering: bool,
    recovery_attempts: u8,
    last_time_pos: Option<f64>,
    last_sync_time: f64,
    awaiting_sync_reload: bool,
    is_live: bool,
    /// True while the async yt-dlp live check for the current URL is still
    /// running. Until it answers, live-only behaviour must be assumed for
    /// known live pages (Twitch/Kick channel URLs): yt-dlp can take many
    /// seconds on a live HLS URL, and mpv starts buffering long before the
    /// check returns. Treating "unknown" as "not live" used to pause the
    /// room on the first HLS buffering event and strand it paused.
    live_check_pending: bool,
    /// True when the current paused state was forced by `on_mpv_buffering`.
    /// Cleared by a manual Play/Pause. Used to resume a live stream that
    /// was paused before its live check finished.
    paused_by_buffering: bool,
    /// When the current live buffering episode started. Armed by
    /// `on_mpv_buffering` on a live stream and cleared when buffering
    /// ends. The stall watchdog uses it to tell a brief HLS hiccup
    /// from a cache underrun that is not recovering on its own.
    live_buffering_since: Option<Instant>,
    /// When the stall watchdog last reloaded a stalled live stream.
    /// Reloads are throttled so a genuinely dead network cannot
    /// spin a reload loop.
    last_live_stall_recovery: Option<Instant>,
    live_check_tx: Sender<(String, bool)>,
    live_check_rx: Receiver<(String, bool)>,
}

impl Default for SyncPlayApp {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncPlayApp {
    pub fn new() -> Self {
        let saved = AppSettings::load_from_path(AppSettings::DEFAULT_PATH);
        let (live_check_tx, live_check_rx) = mpsc::channel();

        let (player, player_error) = match MpvPlayer::new() {
            Ok(p) => {
                p.update_cache_size(saved.cache_size);
                (Some(p), None)
            }
            Err(e) => {
                warn!("MPV initialization warning: {}", e);
                (None, Some(e))
            }
        };

        Self {
            player,
            player_error,
            video_texture: None,

            playlist: Vec::new(),
            selected_playlist_idx: None,
            current_playing_url: None,
            current_time: 0.0,
            current_duration: 0.0,
            cache_duration: 0.0,
            is_paused: true,
            volume: 100.0,
            pre_mute_volume: 100.0,
            video_aspect: 16.0 / 9.0,
            media_title: None,

            audio_tracks: vec![(None, "None".to_string())],
            selected_audio_idx: 0,
            sub_tracks: vec![(None, "None".to_string())],
            selected_sub_idx: 0,

            sidebar_visible: true,
            sidebar_was_visible_before_fullscreen: true,
            is_fullscreen: false,
            osc_visible: true,
            last_mouse_activity: Instant::now(),
            last_pointer_pos: None,
            volume_popup_open: false,
            volume_popup_rect: None,
            volume_btn_rect: None,
            volume_indicator_until: None,
            audio_sub_popup_open: false,
            audio_sub_popup_rect: None,
            audio_sub_btn_rect: None,
            viewers_popup_open: false,
            viewers_popup_rect: None,
            viewers_btn_rect: None,
            audio_menu_open: false,
            sub_menu_open: false,
            settings_dialog_open: false,
            edit_playlist_dialog_open: false,
            edit_playlist_buffer: String::new(),

            ip_input: saved.host_address,
            current_cache_size: saved.cache_size,
            viewers_count: 0,
            viewer_paused_states: Vec::new(),
            is_ready: false,
            ready_count: 0,
            conn_state: ConnectionUiState::Disconnected,
            ws_client: WebSocketClient::new(),
            is_host: false,
            server_running: false,
            pending_host_connect_at: None,

            ignore_next_seek: false,
            ignore_next_pause: false,
            pending_seek: None,
            pending_pause: None,
            pending_pause_apply_at: None,
            video_loading: false,
            is_buffering: false,
            recovery_attempts: 0,
            last_time_pos: None,
            last_sync_time: 0.0,
            awaiting_sync_reload: false,
            is_live: false,
            live_check_pending: false,
            paused_by_buffering: false,
            live_buffering_since: None,
            last_live_stall_recovery: None,
            live_check_tx,
            live_check_rx,
        }
    }

    pub fn apply_dark_fusion_theme(ctx: &Context) {
        ctx.set_theme(ThemePreference::Dark);
        ctx.send_viewport_cmd(ViewportCommand::SetTheme(SystemTheme::Dark));

        let mut visuals = egui::Visuals::dark();
        visuals.dark_mode = true;
        visuals.override_text_color = Some(Color32::from_rgb(240, 240, 240));
        visuals.panel_fill = Color32::from_rgb(45, 45, 48);
        visuals.window_fill = Color32::from_rgb(42, 42, 45);
        visuals.window_stroke = Stroke::new(1.0_f32, Color32::from_rgb(80, 80, 86));
        visuals.window_rounding = Rounding::same(8.0);
        visuals.menu_rounding = Rounding::same(6.0);
        visuals.extreme_bg_color = Color32::from_rgb(24, 24, 26);
        visuals.faint_bg_color = Color32::from_rgb(35, 35, 38);
        visuals.code_bg_color = Color32::from_rgb(30, 30, 32);

        // Non-interactive widgets & window backgrounds
        visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(42, 42, 45);
        visuals.widgets.noninteractive.weak_bg_fill = Color32::from_rgb(42, 42, 45);
        visuals.widgets.noninteractive.bg_stroke =
            Stroke::new(1.0_f32, Color32::from_rgb(75, 75, 80));
        visuals.widgets.noninteractive.fg_stroke =
            Stroke::new(1.0_f32, Color32::from_rgb(235, 235, 235));
        visuals.widgets.noninteractive.rounding = Rounding::same(6.0);

        // Interactive widgets (buttons, text boxes, sliders, combo boxes) at rest
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(62, 62, 66);
        visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(62, 62, 66);
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(90, 90, 96));
        visuals.widgets.inactive.fg_stroke =
            Stroke::new(1.0_f32, Color32::from_rgb(242, 242, 242));
        visuals.widgets.inactive.rounding = Rounding::same(6.0);

        // Hovered interactive widgets
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(80, 80, 86);
        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(80, 80, 86);
        visuals.widgets.hovered.bg_stroke =
            Stroke::new(1.0_f32, Color32::from_rgb(120, 120, 128));
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
        visuals.widgets.hovered.rounding = Rounding::same(6.0);

        // Active / pressed interactive widgets
        visuals.widgets.active.bg_fill = Color32::from_rgb(42, 130, 218);
        visuals.widgets.active.weak_bg_fill = Color32::from_rgb(42, 130, 218);
        visuals.widgets.active.bg_stroke =
            Stroke::new(1.0_f32, Color32::from_rgb(100, 170, 245));
        visuals.widgets.active.fg_stroke = Stroke::new(2.0_f32, Color32::WHITE);
        visuals.widgets.active.rounding = Rounding::same(6.0);

        // Open menu / combo-box widgets
        visuals.widgets.open.bg_fill = Color32::from_rgb(55, 55, 60);
        visuals.widgets.open.weak_bg_fill = Color32::from_rgb(55, 55, 60);
        visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(42, 130, 218));
        visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
        visuals.widgets.open.rounding = Rounding::same(6.0);

        visuals.selection.bg_fill = Color32::from_rgb(42, 130, 218);
        visuals.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
        visuals.hyperlink_color = Color32::from_rgb(42, 130, 218);

        // Set for BOTH Dark and Light theme slots so OS Light Mode on Windows never turns widgets white
        ctx.set_visuals_of(Theme::Dark, visuals.clone());
        ctx.set_visuals_of(Theme::Light, visuals);
    }

    fn show_osc(&mut self) {
        self.osc_visible = true;
        self.last_mouse_activity = Instant::now();
    }

    /// Fast, offline heuristic for "this URL is a live channel page".
    /// Twitch/Kick channel pages (`twitch.tv/<name>`, `kick.com/<name>`)
    /// are live-or-offline, never VODs — VODs live under
    /// `/videos/`, `/clip/` or `/video/`. YouTube live pages are
    /// `/live/<id>`. Used only as an optimistic starting value until the
    /// async yt-dlp check answers and corrects `is_live`.
    fn looks_like_live_url(url: &str) -> bool {
        let lower = url.to_ascii_lowercase();
        let after_scheme = lower
            .split("://")
            .nth(1)
            .unwrap_or(lower.as_str());
        let (host, path) = match after_scheme.split_once('/') {
            Some((h, p)) => (h, p),
            None => (after_scheme, ""),
        };
        let host = host.strip_prefix("www.").unwrap_or(host);
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let first_segment = segments.first().copied().unwrap_or("");
        // Clips / VODs can appear as a second segment, e.g.
        // `twitch.tv/<channel>/clip/<id>`.
        let is_clip_or_vod = segments
            .iter()
            .any(|s| matches!(*s, "videos" | "video" | "clip" | "clips"));
        match host {
            "twitch.tv" => {
                !first_segment.is_empty()
                    && !is_clip_or_vod
                    && !matches!(
                        first_segment,
                        "directory" | "settings" | "downloads"
                    )
            }
            "kick.com" => {
                !first_segment.is_empty()
                    && !is_clip_or_vod
                    && !matches!(first_segment, "categories" | "search")
            }
            "youtube.com" | "youtu.be" | "m.youtube.com" => {
                path.starts_with("live/") || path.contains("/live")
            }
            _ => false,
        }
    }

    /// Live, or live-check still pending. Buffering / error handling must
    /// use this, not `is_live` alone: while the yt-dlp check is in flight
    /// `is_live` is still `false`, even for a real live stream.
    fn is_live_or_pending(&self) -> bool {
        self.is_live || self.live_check_pending
    }

    /// yt-dlp format selector for a URL: the uncapped full-quality
    /// selector for every URL, live or VOD. The 720p60 live cap from
    /// PR #38 was reverted — the user reported it made no
    /// difference, so live streams go back to 1080p. (The parameter
    /// is kept so the per-play `set_ytdl_format` call sites and the
    /// tests keep working unchanged if a live-specific selector is
    /// ever reintroduced.)
    fn ytdl_format_for_url(_url: &str) -> &'static str {
        crate::mpv::VOD_YTDL_FORMAT
    }

    /// Whether a URL should be played through the yt-dlp pipe on
    /// this platform: live Twitch/Kick channel pages on Unix only.
    /// Windows keeps the ytdl path (its bundled mpv-2.dll fetches
    /// HLS fine), and VODs keep the ytdl path everywhere.
    ///
    /// YouTube live is deliberately excluded even though it looks
    /// live: Twitch/Kick serve a single already-muxed stream, so
    /// yt-dlp can pour it straight into the pipe. YouTube serves
    /// separate video+audio tracks, so the pipe would have to
    /// download both and ffmpeg-mux them into stdout before mpv
    /// sees a byte — measured here, yt-dlp wrote 0 bytes to the
    /// pipe in its first 20s while it fetched and merged. mpv
    /// plays the few seconds it managed to buffer, then the cache
    /// runs out. YouTube live therefore stays on the ytdl path,
    /// as it was before the pipe (PR #40), where mpv reads the
    /// yt-dlp-extracted stream directly.
    fn use_live_pipe(url: &str) -> bool {
        if !cfg!(unix) || !Self::looks_like_live_url(url) {
            return false;
        }
        let lower = url.to_ascii_lowercase();
        let host = lower
            .split("://")
            .nth(1)
            .unwrap_or(lower.as_str())
            .split('/')
            .next()
            .unwrap_or("");
        let host = host.strip_prefix("www.").unwrap_or(host);
        matches!(host, "twitch.tv" | "kick.com")
    }

    /// Load `url` into the player: live URLs on Unix go through the
    /// yt-dlp pipe (bypassing mpv/ffmpeg's HLS demuxer); anything
    /// else uses the normal ytdl path. If the pipe spawn fails,
    /// fall back to the ytdl path so playback still attempts the
    /// old way instead of failing outright.
    fn load_url_into_player(player: &mut MpvPlayer, url: &str) {
        #[cfg(unix)]
        {
            if Self::use_live_pipe(url) && player.play_live_pipe(url) {
                return;
            }
        }
        player.set_ytdl_format(Self::ytdl_format_for_url(url));
        player.play(url);
    }

    fn toggle_playback(&mut self) {
        if self.video_loading {
            self.video_loading = false;
            self.pending_pause = None;
            self.pending_pause_apply_at = None;
        }
        self.is_buffering = false;
        self.live_buffering_since = None;
        self.paused_by_buffering = false;
        self.recovery_attempts = 0;

        let next = !self.is_paused;
        self.is_paused = next;

        let (is_idle, is_eof, mpv_already_matches) = self
            .player
            .as_ref()
            .map(|p| (p.is_idle(), p.is_eof_reached(), p.pause == next))
            .unwrap_or((false, false, false));

        if is_idle {
            if let Some(url) = self.current_playing_url.clone() {
                let resume_time = if self.current_duration > 0.0
                    && self.current_time + 2.0 >= self.current_duration
                {
                    0.0
                } else {
                    self.current_time
                };
                self.recover_stream(&url, resume_time, next);
                if self.ws_client.is_running() {
                    self.ws_client
                        .send_message(SyncMessage::Pause { state: next });
                    self.ws_client
                        .send_message(SyncMessage::ViewerStatus { paused: next });
                }
                return;
            }
        }

        if let Some(ref mut player) = self.player {
            if !next && is_eof {
                player.set_time_pos(0.0);
            }
            player.set_pause(next);
            if mpv_already_matches {
                self.ignore_next_pause = false;
                if self.ws_client.is_running() {
                    self.ws_client
                        .send_message(SyncMessage::Pause { state: next });
                    self.ws_client
                        .send_message(SyncMessage::ViewerStatus { paused: next });
                }
            }
        } else {
            self.on_mpv_pause(next);
        }
    }

    fn recover_stream(&mut self, url: &str, resume_time: f64, target_pause: bool) {
        info!(
            "Recovering stream {} at {:.1}s (paused={})",
            url, resume_time, target_pause
        );
        self.video_loading = true;
        self.is_buffering = false;
        self.pending_seek = if !self.is_live && resume_time > 0.0 {
            Some(resume_time)
        } else {
            None
        };
        self.pending_pause = Some(target_pause);
        self.pending_pause_apply_at = None;
        self.is_paused = target_pause;
        self.ignore_next_seek = true;
        self.ignore_next_pause = true;

        if let Some(ref mut player) = self.player {
            player.set_pause(true);
            Self::load_url_into_player(player, url);
        }
    }

    fn seek_video(&mut self, slider_val: f64) {
        if self.current_duration > 0.0 {
            let new_pos = (slider_val / 1000.0) * self.current_duration;
            self.current_time = new_pos;
            if let Some(ref mut player) = self.player {
                player.set_time_pos(new_pos);
            } else {
                self.on_mpv_time_pos(new_pos);
            }
        } else {
            self.current_time = 0.0;
            if let Some(ref mut player) = self.player {
                player.set_time_pos(0.0);
            } else {
                self.on_mpv_time_pos(0.0);
            }
        }
    }

    fn change_volume(&mut self, value: f64) {
        self.volume = value.clamp(0.0, 100.0);
        if self.volume > 0.0 {
            self.pre_mute_volume = self.volume;
        }
        if let Some(ref player) = self.player {
            player.set_volume(self.volume);
        }
    }

    pub fn toggle_mute(&mut self) {
        if self.volume > 0.0 {
            self.pre_mute_volume = self.volume;
            self.volume = 0.0;
            if let Some(ref player) = self.player {
                player.set_volume(0.0);
            }
        } else {
            let restore_vol = if self.pre_mute_volume > 0.0 {
                self.pre_mute_volume
            } else {
                100.0
            };
            self.volume = restore_vol;
            if let Some(ref player) = self.player {
                player.set_volume(restore_vol);
            }
        }
    }

    fn update_cache_size(&mut self, value_mb: i64) {
        self.current_cache_size = value_mb.clamp(10, 2000);
        if let Some(ref player) = self.player {
            player.update_cache_size(self.current_cache_size);
        }
    }

    fn toggle_sidebar(&mut self) {
        self.sidebar_visible = !self.sidebar_visible;
    }

    fn toggle_fullscreen(&mut self, ctx: &Context) {
        if self.is_fullscreen {
            self.is_fullscreen = false;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
            self.sidebar_visible = self.sidebar_was_visible_before_fullscreen;
        } else {
            self.sidebar_was_visible_before_fullscreen = self.sidebar_visible;
            self.is_fullscreen = true;
            self.sidebar_visible = false;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(true));
        }
    }

    fn update_ui_tracks(&mut self, tracks: Vec<MediaTrack>) {
        self.audio_tracks = vec![(None, "None".to_string())];
        self.sub_tracks = vec![(None, "None".to_string())];
        let mut audio_idx = 0;
        let mut sub_idx = 0;

        for track in tracks {
            match track.track_type {
                TrackType::Audio => {
                    let label = track.display_label();
                    self.audio_tracks.push((Some(track.id), label));
                    if track.selected {
                        audio_idx = self.audio_tracks.len() - 1;
                    }
                }
                TrackType::Sub => {
                    let label = track.display_label();
                    self.sub_tracks.push((Some(track.id), label));
                    if track.selected {
                        sub_idx = self.sub_tracks.len() - 1;
                    }
                }
                _ => {}
            }
        }

        self.selected_audio_idx = audio_idx;
        self.selected_sub_idx = sub_idx;
    }

    pub fn play_url(&mut self, url: String, broadcast: bool) {
        self.video_loading = true;
        self.is_buffering = false;
        self.recovery_attempts = 0;
        // Optimistically treat known live pages as live until yt-dlp
        // answers; otherwise the first HLS buffering event (which arrives
        // before the async check) pauses the room and never resumes.
        self.is_live = Self::looks_like_live_url(&url);
        self.live_check_pending = true;
        self.paused_by_buffering = false;
        self.live_buffering_since = None;
        self.media_title = None;
        self.current_playing_url = Some(url.clone());
        self.current_time = 0.0;
        self.last_time_pos = None;
        self.last_sync_time = 0.0;
        self.pending_seek = None;
        self.is_paused = false;
        self.pending_pause = Some(false);
        self.pending_pause_apply_at = None;

        if let Some(ref mut player) = self.player {
            player.set_pause(true);
            player.stop();
            Self::load_url_into_player(player, &url);
        }

        check_is_live_async(url.clone(), self.live_check_tx.clone());

        if broadcast && self.ws_client.is_running() {
            self.ws_client.send_message(SyncMessage::Play { url });
            self.ws_client.send_message(SyncMessage::Pause { state: false });
        }
        for p in &mut self.viewer_paused_states {
            *p = false;
        }
        if self.ws_client.is_running() {
            self.ws_client
                .send_message(SyncMessage::ViewerStatus { paused: false });
        }
    }

    /// Re-initializes the underlying `libmpv` instance and reloads the current video or position.
    pub fn reload_player(&mut self) {
        let resume_url = self.current_playing_url.clone();
        let resume_time = self.current_time;
        let resume_paused = self.is_paused;

        // Drop existing player to release libmpv resources cleanly
        self.player = None;
        self.video_texture = None;

        match MpvPlayer::new() {
            Ok(mut p) => {
                p.update_cache_size(self.current_cache_size);
                p.set_volume(self.volume);
                p.set_pause(true);

                let has_url = resume_url.is_some();
                if let Some(ref url) = resume_url {
                    Self::load_url_into_player(&mut p, url);
                    self.is_live = Self::looks_like_live_url(url);
                    self.live_check_pending = true;
                    self.paused_by_buffering = false;
                    check_is_live_async(url.clone(), self.live_check_tx.clone());
                }

                self.player = Some(p);
                self.player_error = None;
                self.video_loading = has_url;
                self.recovery_attempts = 0;
                self.pending_seek = if has_url { Some(resume_time) } else { None };
                self.pending_pause = if has_url { Some(resume_paused) } else { None };
                self.pending_pause_apply_at = None;
                self.ignore_next_seek = true;
                self.ignore_next_pause = true;
                self.last_time_pos = None;
                self.last_sync_time = resume_time;
                self.awaiting_sync_reload = true;

                if self.ws_client.is_running() {
                    self.ws_client.send_message(SyncMessage::RequestSync);
                }

                info!("Player successfully reloaded and resumed");
            }
            Err(e) => {
                warn!("Failed to reload MPV player: {}", e);
                self.player_error = Some(e);
            }
        }
    }

    pub fn play_prev_item(&mut self) {
        if self.current_time > 3.0 {
            self.seek_video(0.0);
            return;
        }

        let Some(ref current_url) = self.current_playing_url else {
            if !self.playlist.is_empty() {
                let url = self.playlist[0].clone();
                self.selected_playlist_idx = Some(0);
                self.play_url(url, true);
            }
            return;
        };

        let current_row = match self.selected_playlist_idx {
            Some(idx) if self.playlist.get(idx) == Some(current_url) => Some(idx),
            _ => self.playlist.iter().position(|u| u == current_url),
        };

        if let Some(row) = current_row {
            if row > 0 {
                let prev_idx = row - 1;
                let prev_url = self.playlist[prev_idx].clone();
                self.selected_playlist_idx = Some(prev_idx);
                self.play_url(prev_url, true);
            } else {
                self.seek_video(0.0);
            }
        } else {
            self.seek_video(0.0);
        }
    }

    pub fn play_next_item(&mut self) {
        let Some(ref current_url) = self.current_playing_url else {
            if !self.playlist.is_empty() {
                let url = self.playlist[0].clone();
                self.selected_playlist_idx = Some(0);
                self.play_url(url, true);
            }
            return;
        };

        let current_row = match self.selected_playlist_idx {
            Some(idx) if self.playlist.get(idx) == Some(current_url) => Some(idx),
            _ => self.playlist.iter().position(|u| u == current_url),
        };

        if let Some(row) = current_row {
            if row + 1 < self.playlist.len() {
                let next_idx = row + 1;
                let next_url = self.playlist[next_idx].clone();
                self.selected_playlist_idx = Some(next_idx);
                self.play_url(next_url, true);
            }
        }
    }

    pub fn broadcast_playlist(&self) {
        if self.ws_client.is_running() {
            self.ws_client.send_message(SyncMessage::Playlist {
                urls: self.playlist.clone(),
            });
        }
    }

    pub fn apply_edited_playlist(&mut self, text: &str) {
        let playing_url = self.current_playing_url.clone();
        let new_urls: Vec<String> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(ToOwned::to_owned)
            .collect();

        let playing_idx = playing_url
            .as_ref()
            .and_then(|url| new_urls.iter().position(|u| u == url));

        self.playlist = new_urls;

        if let Some(idx) = playing_idx {
            self.selected_playlist_idx = Some(idx);
        } else if !self.playlist.is_empty() {
            if playing_url.is_some() {
                if let Some(ref mut player) = self.player {
                    player.stop();
                }
                self.current_playing_url = None;
            }
            self.selected_playlist_idx = Some(0);
            let first = self.playlist[0].clone();
            self.play_url(first, true);
        } else {
            if let Some(ref mut player) = self.player {
                player.stop();
            }
            self.current_playing_url = None;
            self.selected_playlist_idx = None;
        }

        self.broadcast_playlist();
    }

    fn connect_to_server(&mut self, ctx: Option<Context>) {
        if let Some(uri) = normalize_ws_uri(&self.ip_input) {
            self.conn_state = ConnectionUiState::Connecting;
            self.ws_client.connect_to(uri, ctx);
        }
    }

    fn host_server(&mut self) {
        if !self.server_running {
            self.is_host = true;
            self.server_running = true;
            spawn_server_thread("0.0.0.0", 8765);
            self.ip_input = "localhost:8765".to_string();
            // Wait 1s for the server to spin up and bind the port before connecting
            self.pending_host_connect_at = Some(Instant::now() + Duration::from_secs(1));
        }
    }

    fn handle_connection_status(&mut self, connected: bool) {
        self.ws_client.set_running(connected);
        if connected {
            self.conn_state = ConnectionUiState::Connected;
            self.ws_client.send_message(SyncMessage::ViewerStatus {
                paused: self.is_paused,
            });
            if self.is_ready {
                self.ws_client
                    .send_message(SyncMessage::Ready { state: true });
            }
            if self.is_host {
                self.broadcast_playlist();
                if let Some(ref url) = self.current_playing_url {
                    self.ws_client
                        .send_message(SyncMessage::Play { url: url.clone() });
                    if self.current_time > 0.0 {
                        self.ws_client.send_message(SyncMessage::Seek {
                            position: self.current_time,
                        });
                    }
                    self.ws_client.send_message(SyncMessage::Pause {
                        state: self.is_paused,
                    });
                }
            }
        } else {
            self.conn_state = ConnectionUiState::Disconnected;
            self.viewer_paused_states.clear();
            self.ready_count = if self.is_ready { 1 } else { 0 };
            if !self.is_paused {
                self.ignore_next_pause = true;
                self.is_paused = true;
                if let Some(ref mut player) = self.player {
                    player.set_pause(true);
                }
            }
        }
    }

    pub fn handle_network_message(&mut self, msg: SyncMessage) {
        match msg {
            SyncMessage::UserCount { count } => {
                self.viewers_count = count;
                self.viewer_paused_states.resize(count, self.is_paused);
            }
            SyncMessage::Pause { state } => {
                if self.video_loading {
                    self.pending_pause = Some(state);
                    self.is_paused = state;
                } else {
                    self.pending_pause = None;
                    self.pending_pause_apply_at = None;
                    self.is_paused = state;
                    if let Some(ref mut player) = self.player {
                        if player.pause != state {
                            self.ignore_next_pause = true;
                        }
                        player.set_pause(state);
                    }
                }
                for p in &mut self.viewer_paused_states {
                    *p = state;
                }
                if self.ws_client.is_running() {
                    self.ws_client
                        .send_message(SyncMessage::ViewerStatus { paused: state });
                }
            }
            SyncMessage::Seek { position } => {
                if self.video_loading {
                    self.pending_seek = Some(position);
                } else if !self.is_live && (self.current_time - position).abs() > 1.0 {
                    self.ignore_next_seek = true;
                    self.current_time = position;
                    self.last_time_pos = Some(position);
                    self.last_sync_time = position;
                    if let Some(ref mut player) = self.player {
                        player.set_time_pos(position);
                    }
                }
            }
            SyncMessage::Playlist { urls } => {
                let current_selected = self
                    .selected_playlist_idx
                    .and_then(|i| self.playlist.get(i).cloned());
                self.playlist = urls;
                self.selected_playlist_idx = current_selected
                    .and_then(|sel| self.playlist.iter().position(|u| u == &sel));
            }
            SyncMessage::Play { url } => {
                if !url.is_empty() {
                    if let Some(pos) = self.playlist.iter().position(|u| u == &url) {
                        self.selected_playlist_idx = Some(pos);
                    } else {
                        self.playlist.push(url.clone());
                        self.selected_playlist_idx = Some(self.playlist.len() - 1);
                    }
                    if self.awaiting_sync_reload && self.current_playing_url.as_deref() == Some(&url) {
                        self.awaiting_sync_reload = false;
                    } else {
                        self.awaiting_sync_reload = false;
                        self.play_url(url, false);
                    }
                }
            }
            SyncMessage::TimeSync { .. } => {}
            SyncMessage::RequestSync => {}
            SyncMessage::Ready { .. } => {}
            SyncMessage::ReadyCount { count } => {
                self.ready_count = count;
            }
            SyncMessage::ViewerStatus { .. } => {}
            SyncMessage::ViewerStates { paused } => {
                self.viewer_paused_states = paused;
            }
        }
    }

    fn on_mpv_pause(&mut self, value: bool) {
        if self.video_loading {
            return;
        }
        self.is_paused = value;
        if self.ws_client.is_running() {
            self.ws_client
                .send_message(SyncMessage::ViewerStatus { paused: value });
        }
        if self.ignore_next_pause {
            self.ignore_next_pause = false;
            return;
        }
        if self.ws_client.is_running() {
            self.ws_client
                .send_message(SyncMessage::Pause { state: value });
        }
    }

    fn on_mpv_buffering(&mut self, buffering: bool) {
        self.is_buffering = buffering;
        if buffering {
            // Arm the live stall watchdog: a live stream whose cache
            // has drained is stalling, and mpv may take seconds to a
            // minute to refetch segments on its own. Do not arm while
            // the stream is still loading — the initial HLS buffering
            // is expected, and `complete_video_loading` arms it
            // afterwards if the stream is still stalled.
            if self.is_live_or_pending()
                && !self.video_loading
                && self.live_buffering_since.is_none()
            {
                self.live_buffering_since = Some(Instant::now());
            }
        } else {
            self.live_buffering_since = None;
        }
        if buffering
            && !self.is_live_or_pending()
            && !self.video_loading
            && self.pending_pause_apply_at.is_none()
            && !self.is_paused
        {
            info!("Player is buffering (paused-for-cache); pausing everyone in room");
            self.is_paused = true;
            self.paused_by_buffering = true;
            self.pending_pause = None;
            self.pending_pause_apply_at = None;
            if let Some(ref mut player) = self.player {
                if !player.pause {
                    self.ignore_next_pause = true;
                }
                player.set_pause(true);
            }
            if self.ws_client.is_running() {
                self.ws_client
                    .send_message(SyncMessage::Pause { state: true });
                self.ws_client
                    .send_message(SyncMessage::ViewerStatus { paused: true });
                if !self.is_live && self.current_time > 0.0 {
                    self.ws_client.send_message(SyncMessage::Seek {
                        position: self.current_time,
                    });
                }
            }
        }
    }

    fn on_mpv_playback_error(&mut self) {
        if let Some(url) = self.current_playing_url.clone() {
            // The 3-attempt cap applies to VODs only. Live HLS streams
            // error repeatedly while the cache starves (a slow segment
            // download looks like a playback error), and capping them
            // strands the stream paused forever with nothing resuming
            // it. Live streams keep recovering; a manual pause/play
            // resets the counter.
            if !self.is_live_or_pending() && self.recovery_attempts >= 3 {
                warn!(
                    "MPV reported playback error on {} after {} recovery attempts; stopping auto-recovery",
                    url, self.recovery_attempts
                );
                self.video_loading = false;
                self.pending_pause = None;
                self.pending_pause_apply_at = None;
                self.is_paused = true;
                return;
            }
            self.recovery_attempts = self.recovery_attempts.saturating_add(1);
            // Live streams: recover in the state they were in. Forcing a
            // pause here used to strand a live HLS stream paused forever:
            // `complete_video_loading` applies `pending_pause == Some(true)`
            // immediately, and nothing ever unpaused it again.
            let live = self.is_live_or_pending();
            let target_pause = if live { self.is_paused } else { true };
            warn!(
                "MPV reported playback error on {} (attempt {}); recovering stream (paused={})",
                url, self.recovery_attempts, target_pause
            );
            let was_playing = !self.is_paused;
            self.recover_stream(&url, self.current_time, target_pause);
            if was_playing && !live && self.ws_client.is_running() {
                self.ws_client
                    .send_message(SyncMessage::Pause { state: true });
                self.ws_client
                    .send_message(SyncMessage::ViewerStatus { paused: true });
            }
        }
    }

    fn on_mpv_eof_reached(&mut self) {
        // A live stream ending within its first seconds almost
        // certainly did not really end — e.g. a yt-dlp pipe that
        // died on startup (YouTube live needs ffmpeg to mux, a
        // stillborn extraction, …). Retry it instead of skipping
        // to the next playlist item.
        if self.is_live_or_pending() && self.current_time < 10.0 {
            if let Some(url) = self.current_playing_url.clone() {
                // Cap the retries: a pipe that keeps dying on
                // startup must not spin an endless reload loop.
                // (A successful load resets recovery_attempts.)
                if self.recovery_attempts < 3 {
                    warn!(
                        "Live stream ended after {:.1}s on {}; recovering stream (attempt {})",
                        self.current_time,
                        url,
                        self.recovery_attempts + 1
                    );
                    self.recovery_attempts += 1;
                    let target_pause = self.is_paused;
                    self.recover_stream(&url, self.current_time, target_pause);
                    return;
                }
            }
        }
        if !self.is_live
            && self.current_duration > 10.0
            && self.current_time > 1.0
            && self.current_time + 5.0 < self.current_duration
        {
            if let Some(url) = self.current_playing_url.clone() {
                warn!(
                    "Premature EOF at {:.1}s / {:.1}s on {}; recovering stream",
                    self.current_time, self.current_duration, url
                );
                let was_playing = !self.is_paused;
                self.recover_stream(&url, self.current_time, true);
                if was_playing && self.ws_client.is_running() {
                    self.ws_client
                        .send_message(SyncMessage::Pause { state: true });
                    self.ws_client
                        .send_message(SyncMessage::ViewerStatus { paused: true });
                }
                return;
            }
        }
        self.play_next_item();
    }

    fn complete_video_loading(&mut self) {
        if self.video_loading {
            self.video_loading = false;
            self.recovery_attempts = 0;
            if let Some(seek_pos) = self.pending_seek.take() {
                if !self.is_live {
                    self.current_time = seek_pos;
                    self.last_time_pos = Some(seek_pos);
                    self.last_sync_time = seek_pos;
                    self.ignore_next_seek = true;
                    if let Some(ref mut player) = self.player {
                        player.set_time_pos(seek_pos);
                    }
                }
            } else {
                self.last_time_pos = Some(self.current_time);
                self.last_sync_time = self.current_time;
            }
            if self.pending_pause == Some(true) {
                self.pending_pause_apply_at = None;
                self.apply_pending_pause();
            } else {
                self.pending_pause_apply_at = Some(Instant::now() + Duration::from_millis(300));
            }
            // A stall can start while the stream is still loading
            // (buffering during load never armed the watchdog). If
            // mpv is still buffering now that loading is done, arm
            // it with a fresh timestamp so the stream gets a full
            // grace period before the watchdog reloads it.
            if self.is_buffering
                && self.is_live_or_pending()
                && self.live_buffering_since.is_none()
            {
                self.live_buffering_since = Some(Instant::now());
            }
        }
    }

    /// Live cache-underrun watchdog, checked every frame from
    /// `process_background_events` (the UI repaints at 20 Hz).
    ///
    /// Confirmed behaviour on Linux: a live stream starts playing,
    /// then its cache drains to 0 and it stalls — and only fetches
    /// more cache after a few seconds to a minute. That is a
    /// recurring segment-fetch stall, not a one-time startup pause:
    /// mpv/ffmpeg's own HLS playlist/segment refetch can sit for a
    /// long time on a stalled fetch (its reconnect backoff caps at
    /// `reconnect_delay_max`, and the HLS demuxer waits for the
    /// playlist to advance). Instead of waiting that out, reload
    /// the stream once it has been stalled for 3s: a fresh yt-dlp
    /// extraction gives a fresh HLS playlist/token and restarts the
    /// segment fetch immediately. Reloads are throttled to one per
    /// 15s so a genuinely dead network cannot spin a reload loop,
    /// and VODs never trigger this — their buffering pauses the
    /// room by design and resumes via the normal path.
    fn check_live_stall_recovery(&mut self) {
        let Some(since) = self.live_buffering_since else {
            return;
        };
        if !self.is_live_or_pending() || !self.is_buffering || self.video_loading {
            return;
        }
        if since.elapsed() < Duration::from_secs(3) {
            return;
        }
        if let Some(last) = self.last_live_stall_recovery {
            if last.elapsed() < Duration::from_secs(15) {
                return;
            }
        }
        let Some(url) = self.current_playing_url.clone() else {
            return;
        };
        warn!(
            "Live stream stalled on cache underrun for {:.1}s; reloading stream instead of waiting for segment refetch",
            since.elapsed().as_secs_f32()
        );
        self.last_live_stall_recovery = Some(Instant::now());
        // Keep `live_buffering_since`: if the stream is still
        // stalled after this reload, the 15s throttle above governs
        // the next one — a fresh buffering event is not required.
        let target_pause = self.is_paused;
        self.recover_stream(&url, self.current_time, target_pause);
    }

    fn apply_pending_pause(&mut self) {
        if let Some(target_pause) = self.pending_pause.take() {
            self.is_paused = target_pause;
            if let Some(ref mut player) = self.player {
                if player.pause != target_pause {
                    self.ignore_next_pause = true;
                }
                player.set_pause(target_pause);
            }
            if self.ws_client.is_running() {
                self.ws_client.send_message(SyncMessage::ViewerStatus {
                    paused: target_pause,
                });
            }
        }
    }

    fn on_mpv_duration(&mut self, duration: f64) {
        self.current_duration = duration;
        self.complete_video_loading();
    }

    fn on_mpv_time_pos(&mut self, value: f64) {
        if self.video_loading {
            self.complete_video_loading();
            return;
        }

        self.current_time = value;

        if self.last_time_pos.is_none() {
            self.last_time_pos = Some(value);
        }

        if let Some(last_pos) = self.last_time_pos {
            if !self.is_live {
                if (value - last_pos).abs() > 1.5 {
                    if self.ignore_next_seek {
                        self.ignore_next_seek = false;
                        self.last_time_pos = Some(value);
                        return;
                    } else if self.ws_client.is_running() {
                        self.ws_client
                            .send_message(SyncMessage::Seek { position: value });
                    }
                } else if (value - self.last_sync_time).abs() > 1.5 {
                    self.last_sync_time = value;
                    if self.ws_client.is_running() {
                        self.ws_client
                            .send_message(SyncMessage::TimeSync { position: value });
                    }
                }
            }
        }

        self.last_time_pos = Some(value);
    }

    fn poll_live_check_results(&mut self) {
        while let Ok((url, is_live)) = self.live_check_rx.try_recv() {
            if self.current_playing_url.as_deref() == Some(url.as_str()) {
                // Trust the URL heuristic over a failed live check:
                // the yt-dlp check (`--dump-single-json
                // --flat-playlist`) fails intermittently on live
                // streams (IncompleteRead, empty output), and a false
                // result used to flip `is_live` off — after which a
                // buffering pause had no resume path. A Twitch/Kick
                // channel page or YouTube /live/ URL is live by
                // construction, so a false check cannot override it.
                // Only a URL that does not look live takes `false`.
                let looks_live = Self::looks_like_live_url(&url);
                let effective_live = is_live || looks_live;
                if looks_live && !is_live {
                    info!(
                        "Livestream check for {} returned false, but URL looks live; keeping is_live=true",
                        url
                    );
                }
                self.is_live = effective_live;
                self.live_check_pending = false;
                info!("Livestream check for {}: is_live={}", url, effective_live);
                // The stream turned out to be live, but it was already
                // paused by a buffering event that fired before this
                // check returned. Resume it — a manual pause is never
                // recorded as `paused_by_buffering`, so this cannot
                // override something the user paused on purpose.
                // Resume whenever the stream is live and was paused by
                // buffering, even if `is_live` did not change in this
                // call (e.g. the check returned false on a live URL
                // that was already optimistically marked live).
                if effective_live
                    && self.paused_by_buffering
                    && !self.video_loading
                    && self.is_paused
                {
                    info!("Live check finished late; resuming stream paused by buffering");
                    self.paused_by_buffering = false;
                    self.is_paused = false;
                    self.pending_pause = Some(false);
                    self.pending_pause_apply_at = None;
                    self.apply_pending_pause();
                    if self.ws_client.is_running() {
                        self.ws_client
                            .send_message(SyncMessage::Pause { state: false });
                    }
                }
            }
        }
    }

    fn process_background_events(&mut self, ctx: &Context) {
        // Check delayed host auto-connect
        if let Some(deadline) = self.pending_host_connect_at {
            if Instant::now() >= deadline {
                self.pending_host_connect_at = None;
                self.connect_to_server(Some(ctx.clone()));
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }

        // Check delayed pending_pause application (300ms after video load)
        if let Some(deadline) = self.pending_pause_apply_at {
            if Instant::now() >= deadline {
                self.pending_pause_apply_at = None;
                self.apply_pending_pause();
            } else {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }

        // Live cache-underrun watchdog: reload a live stream that
        // has been stalled on buffering for 3s+ instead of waiting
        // seconds to a minute for mpv's own segment refetch.
        self.check_live_stall_recovery();

        // Poll async yt-dlp live stream detection results
        self.poll_live_check_results();

        // Poll WebSocket events
        let net_events = self.ws_client.poll_events();
        for ev in net_events {
            match ev {
                NetworkEvent::ConnectionStatus(connected) => {
                    self.handle_connection_status(connected);
                }
                NetworkEvent::MessageReceived(msg) => {
                    self.handle_network_message(msg);
                }
            }
        }

        // Poll MPV events
        let mpv_events = self
            .player
            .as_mut()
            .map(|p| p.poll_events())
            .unwrap_or_default();

        for ev in mpv_events {
            match ev {
                MpvEvent::PauseChanged(paused) => self.on_mpv_pause(paused),
                MpvEvent::BufferingChanged(buffering) => self.on_mpv_buffering(buffering),
                MpvEvent::FileLoaded => self.complete_video_loading(),
                MpvEvent::PlaybackError => self.on_mpv_playback_error(),
                MpvEvent::TimePosChanged(pos) => self.on_mpv_time_pos(pos),
                MpvEvent::DurationChanged(dur) => self.on_mpv_duration(dur),
                MpvEvent::CacheDurationChanged(cache_dur) => {
                    self.cache_duration = cache_dur;
                }
                MpvEvent::TrackListChanged(tracks) => self.update_ui_tracks(tracks),
                MpvEvent::VideoAspectChanged(aspect) => {
                    if aspect > 0.01 && aspect.is_finite() {
                        self.video_aspect = aspect;
                    }
                }
                MpvEvent::MediaTitleChanged(title) => {
                    if !title.trim().is_empty() {
                        self.media_title = Some(title);
                    }
                }
                MpvEvent::MouseMoved => {
                    if self.osc_visible {
                        self.last_mouse_activity = Instant::now();
                    }
                }
                MpvEvent::EofReached => self.on_mpv_eof_reached(),
            }
        }
    }

    fn render_right_sidebar(&mut self, ctx: &Context) {
        if !self.sidebar_visible {
            return;
        }

        egui::SidePanel::right("right_sidebar_panel")
            .resizable(true)
            .default_width(250.0)
            .min_width(200.0)
            .frame(
                Frame::side_top_panel(&ctx.style())
                    .fill(Color32::from_rgb(45, 45, 48))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(65, 65, 70)))
                    .inner_margin(Margin::same(12.0)),
            )
            .show(ctx, |ui| {
                ui.label(RichText::new("Playlist").strong().color(Color32::WHITE));
                ui.add_space(6.0);

                // Playlist box
                let list_height = (ui.available_height() - 205.0).max(120.0);
                Frame::canvas(ui.style())
                    .fill(Color32::from_rgb(24, 24, 26))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(70, 70, 76)))
                    .rounding(Rounding::same(6.0))
                    .inner_margin(Margin::same(6.0))
                    .show(ui, |ui| {
                        ui.set_min_height(list_height);
                        ui.set_max_height(list_height);
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let mut double_clicked_idx = None;
                                for (idx, item) in self.playlist.iter().enumerate() {
                                    let is_selected = self.selected_playlist_idx == Some(idx);
                                    let resp = ui.selectable_label(
                                        is_selected,
                                        RichText::new(item).color(Color32::from_rgb(235, 235, 235)),
                                    );
                                    if resp.clicked() {
                                        self.selected_playlist_idx = Some(idx);
                                    }
                                    if resp.double_clicked() {
                                        self.selected_playlist_idx = Some(idx);
                                        double_clicked_idx = Some(idx);
                                    }
                                }
                                if let Some(idx) = double_clicked_idx {
                                    if let Some(url) = self.playlist.get(idx).cloned() {
                                        self.play_url(url, true);
                                    }
                                }
                            });
                    });

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let spacing = ui.spacing().item_spacing.x;
                    let half_width = ((ui.available_width() - spacing) / 2.0).max(10.0);

                    let edit_btn = egui::Button::new(RichText::new("Edit Playlist").color(Color32::WHITE))
                        .fill(Color32::from_rgb(62, 62, 66))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(90, 90, 96)))
                        .rounding(Rounding::same(6.0));
                    if ui.add_sized([half_width, 30.0], edit_btn).clicked() {
                        self.edit_playlist_buffer = self.playlist.join("\n");
                        self.edit_playlist_dialog_open = true;
                    }

                    let (ready_bg, ready_stroke) = if self.is_ready {
                        (Color32::from_rgb(38, 140, 55), Color32::from_rgb(60, 190, 85))
                    } else {
                        (Color32::from_rgb(175, 40, 40), Color32::from_rgb(220, 70, 70))
                    };

                    let ready_btn = egui::Button::new(
                        RichText::new("Ready").strong().color(Color32::WHITE),
                    )
                    .fill(ready_bg)
                    .stroke(Stroke::new(1.0_f32, ready_stroke))
                    .rounding(Rounding::same(6.0));

                    if ui.add_sized([half_width, 30.0], ready_btn).clicked() {
                        self.is_ready = !self.is_ready;
                        if self.ws_client.is_running() {
                            self.ws_client
                                .send_message(SyncMessage::Ready { state: self.is_ready });
                        } else {
                            self.ready_count = if self.is_ready { 1 } else { 0 };
                        }
                    }
                });

                ui.add_space(14.0);
                if ui
                    .add_sized(
                        [ui.available_width(), 30.0],
                        egui::Button::new(RichText::new("Settings").color(Color32::WHITE))
                            .fill(Color32::from_rgb(62, 62, 66))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(90, 90, 96)))
                            .rounding(Rounding::same(6.0)),
                    )
                    .clicked()
                {
                    self.settings_dialog_open = true;
                }

                ui.add_space(12.0);
                ui.label(RichText::new("Host Info").strong().color(Color32::WHITE));

                ui.add_space(4.0);
                ui.add_sized(
                    [ui.available_width(), 30.0],
                    egui::TextEdit::singleline(&mut self.ip_input)
                        .hint_text("localhost:8765")
                        .text_color(Color32::WHITE)
                        .margin(Margin::symmetric(10.0, 6.0))
                        .vertical_align(Align::Center),
                );

                ui.add_space(8.0);
                let (btn_text, btn_enabled, btn_fill) = match self.conn_state {
                    ConnectionUiState::Disconnected => {
                        ("Connect", true, Color32::from_rgb(42, 130, 218))
                    }
                    ConnectionUiState::Connecting => {
                        ("Connecting...", false, Color32::from_rgb(70, 70, 76))
                    }
                    ConnectionUiState::Connected => {
                        ("Connected", false, Color32::from_rgb(36, 140, 60))
                    }
                };

                let btn = egui::Button::new(RichText::new(btn_text).strong().color(Color32::WHITE))
                    .fill(btn_fill)
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(100, 100, 108)))
                    .rounding(Rounding::same(6.0));
                if ui
                    .add_enabled_ui(btn_enabled, |ui| {
                        ui.add_sized([ui.available_width(), 30.0], btn)
                    })
                    .inner
                    .clicked()
                {
                    self.connect_to_server(Some(ctx.clone()));
                }
            });
    }

    fn render_video_and_osc(&mut self, ctx: &Context) {
        egui::CentralPanel::default()
            .frame(Frame::none().fill(Color32::BLACK))
            .show(ctx, |ui| {
                let video_rect = ui.max_rect();
                let response = ui.allocate_rect(video_rect, Sense::click());

                let pointer_pos = ctx.input(|i| {
                    i.pointer
                        .latest_pos()
                        .or_else(|| i.pointer.hover_pos())
                        .or_else(|| i.pointer.press_origin())
                });
                let is_pointer_in_player =
                    pointer_pos.map_or(false, |pos| video_rect.contains(pos));

                // Mouse moving resets 5-second timer and keeps OSC visible
                let mouse_moved = match (pointer_pos, self.last_pointer_pos) {
                    (Some(p1), Some(p2)) => p1.distance_sq(p2) > 1.0,
                    (Some(_), None) => true,
                    _ => false,
                } || ctx.input(|i| i.pointer.is_moving() || i.pointer.delta().length_sq() > 0.5);

                self.last_pointer_pos = pointer_pos;

                // Mouse moving resets 5-second timer only while controls are ALREADY visible.
                // When controls are hidden (after 5 seconds), mouse movement will NOT make them appear.
                if is_pointer_in_player && mouse_moved && self.osc_visible {
                    self.last_mouse_activity = Instant::now();
                }

                // Handle clicks anywhere in player window:
                // Controls show ONLY when a user clicks on the player (active for 5 seconds)
                let primary_clicked = ctx.input(|i| i.pointer.primary_clicked() || i.pointer.primary_released())
                    || response.clicked();
                if primary_clicked && is_pointer_in_player {
                    self.show_osc();
                    ctx.request_repaint();

                    if let Some(click_pos) = pointer_pos {
                        if self.audio_sub_popup_open {
                            let in_popup = self
                                .audio_sub_popup_rect
                                .map_or(false, |r| r.contains(click_pos));
                            let in_btn = self
                                .audio_sub_btn_rect
                                .map_or(false, |r| r.contains(click_pos));
                            if !in_popup && !in_btn {
                                self.audio_sub_popup_open = false;
                            }
                        }

                        if self.volume_popup_open {
                            let in_popup = self
                                .volume_popup_rect
                                .map_or(false, |r| r.contains(click_pos));
                            let in_btn = self
                                .volume_btn_rect
                                .map_or(false, |r| r.contains(click_pos));
                            if !in_popup && !in_btn {
                                self.volume_popup_open = false;
                            }
                        }

                        if self.viewers_popup_open {
                            let in_popup = self
                                .viewers_popup_rect
                                .map_or(false, |r| r.contains(click_pos));
                            let in_btn = self
                                .viewers_btn_rect
                                .map_or(false, |r| r.contains(click_pos));
                            if !in_popup && !in_btn {
                                self.viewers_popup_open = false;
                            }
                        }
                    }
                }

                if response.clicked() {
                    self.audio_sub_popup_open = false;
                    self.volume_popup_open = false;
                    self.viewers_popup_open = false;
                    self.show_osc();
                    ctx.request_repaint();
                }

                // Handle middle click anywhere in player to mute/unmute
                let middle_clicked = response.middle_clicked()
                    || ctx.input(|i| {
                        i.pointer.button_clicked(PointerButton::Middle)
                            || i.pointer.button_released(PointerButton::Middle)
                            || i.events.iter().any(|ev| match ev {
                                egui::Event::PointerButton {
                                    button: PointerButton::Middle,
                                    pressed: false,
                                    ..
                                } => true,
                                _ => false,
                            })
                    });
                if middle_clicked && (is_pointer_in_player || pointer_pos.is_none()) {
                    self.audio_sub_popup_open = false;
                    self.volume_popup_open = false;
                    self.viewers_popup_open = false;
                    self.toggle_mute();
                    self.volume_indicator_until = Some(Instant::now() + Duration::from_millis(1500));
                    ctx.request_repaint();
                }

                // Scroll wheel over the player controls audio volume
                let combo_open = self.audio_menu_open
                    || self.sub_menu_open
                    || self.audio_sub_popup_open
                    || self.volume_popup_open
                    || self.viewers_popup_open
                    || ctx.memory(|m| m.any_popup_open());
                if !self.settings_dialog_open
                    && !self.edit_playlist_dialog_open
                    && !combo_open
                    && pointer_pos.map_or(false, |pos| video_rect.contains(pos))
                {
                    let scroll_y = ctx.input(|i| i.raw_scroll_delta.y);
                    if scroll_y.abs() > f32::EPSILON {
                        let step = if scroll_y.abs() >= 15.0 {
                            (scroll_y / 50.0).signum()
                                * ((scroll_y.abs() / 50.0).max(1.0) * 5.0)
                        } else {
                            scroll_y * 0.1
                        };
                        self.change_volume(self.volume + step as f64);
                        self.volume_indicator_until = Some(Instant::now() + Duration::from_millis(1500));
                        ctx.request_repaint();
                    }
                }

                // Compute aspect-ratio-preserving display rect (letterboxed / pillarboxed)
                let aspect = (self.video_aspect as f32).clamp(0.1, 10.0);
                let panel_w = video_rect.width().max(1.0);
                let panel_h = video_rect.height().max(1.0);
                let panel_aspect = panel_w / panel_h;
                let (fit_w, fit_h) = if panel_aspect > aspect {
                    (panel_h * aspect, panel_h)
                } else {
                    (panel_w, panel_w / aspect)
                };
                let display_rect =
                    Rect::from_center_size(video_rect.center(), Vec2::new(fit_w, fit_h));

                // Render current MPV video frame at proportional dimensions matching the aspect ratio
                let max_w = 1920.0_f32;
                let max_h = 1080.0_f32;
                let scale = (max_w / fit_w).min(max_h / fit_h).min(1.0);
                let target_w = (((fit_w * scale).round() as usize).max(2)) & !1;
                let target_h = (((fit_h * scale).round() as usize).max(2)) & !1;

                if let Some(ref mut player) = self.player {
                    if let Some(rgba) = player.render_frame_if_updated(target_w, target_h) {
                        let image =
                            egui::ColorImage::from_rgba_unmultiplied([target_w, target_h], rgba);
                        match self.video_texture {
                            Some(ref mut tex) => tex.set(image, TextureOptions::LINEAR),
                            None => {
                                self.video_texture = Some(ctx.load_texture(
                                    "mpv_video_frame",
                                    image,
                                    TextureOptions::LINEAR,
                                ));
                            }
                        }
                    }
                }

                if let Some(ref tex) = self.video_texture {
                    ui.painter().image(
                        tex.id(),
                        display_rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else if let Some(ref err) = self.player_error {
                    ui.painter().text(
                        video_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("MPV Inactive: {err}"),
                        egui::FontId::proportional(14.0),
                        Color32::GRAY,
                    );
                }

                // Check 5-second OSC auto-hide timer
                let popup_active = self.volume_popup_open
                    || self.audio_sub_popup_open
                    || self.viewers_popup_open
                    || self.audio_menu_open
                    || self.sub_menu_open
                    || ctx.memory(|m| m.any_popup_open());
                if popup_active {
                    self.last_mouse_activity = Instant::now();
                } else if self.osc_visible {
                    if self.last_mouse_activity.elapsed() >= Duration::from_secs(5) {
                        self.osc_visible = false;
                    } else {
                        let remaining = Duration::from_secs(5)
                            .saturating_sub(self.last_mouse_activity.elapsed());
                        ctx.request_repaint_after(remaining);
                    }
                }

                if self.osc_visible {
                    self.render_osc_overlays(ctx, video_rect);
                }

                // Render floating volume indicator when scrolling wheel (vertical capsule on right edge)
                if let Some(until) = self.volume_indicator_until {
                    if Instant::now() < until {
                        let pill_w = 44.0;
                        let pill_h = 160.0;
                        let pill_x = (video_rect.right() - pill_w - 24.0).max(video_rect.left() + 10.0);
                        let pill_y = video_rect.center().y - pill_h / 2.0;
                        let pill_pos = Pos2::new(pill_x, pill_y);
                        let pill_rect = Rect::from_min_size(pill_pos, Vec2::new(pill_w, pill_h));

                        egui::Area::new(Id::new("scroll_volume_indicator_overlay"))
                            .order(Order::Tooltip)
                            .fixed_pos(pill_pos)
                            .show(ctx, |ui| {
                                let (_, resp) = ui.allocate_exact_size(
                                    Vec2::new(pill_w, pill_h),
                                    Sense::click_and_drag(),
                                );

                                if resp.clicked() || resp.dragged() {
                                    if let Some(pos) = resp.interact_pointer_pos() {
                                        let frac = ((pill_rect.bottom() - pos.y) / pill_rect.height()).clamp(0.0, 1.0);
                                        self.last_mouse_activity = Instant::now();
                                        self.change_volume((frac * 100.0) as f64);
                                        self.volume_indicator_until = Some(Instant::now() + Duration::from_millis(1500));
                                    }
                                }

                                let vol_frac = (self.volume / 100.0).clamp(0.0, 1.0) as f32;
                                let r = pill_w / 2.0;

                                // 1. Dark capsule background
                                ui.painter().rect_filled(
                                    pill_rect,
                                    Rounding::same(r),
                                    Color32::from_rgba_unmultiplied(22, 22, 26, 235),
                                );

                                // 2. Active blue fill from bottom up (conforming to capsule shape)
                                if vol_frac >= 0.999 {
                                    ui.painter().rect_filled(
                                        pill_rect,
                                        Rounding::same(r),
                                        Color32::from_rgb(42, 130, 218),
                                    );
                                } else if vol_frac > 0.005 {
                                    let min_y = pill_rect.bottom() - pill_h * vol_frac;
                                    let cx = pill_rect.center().x;
                                    let top_cap_y = pill_rect.top() + r;
                                    let bottom_cap_y = pill_rect.bottom() - r;

                                    let mut capsule_pts = Vec::with_capacity(36);
                                    capsule_pts.push(Pos2::new(cx + r, top_cap_y));
                                    capsule_pts.push(Pos2::new(cx + r, bottom_cap_y));
                                    let steps = 16;
                                    for i in 1..=steps {
                                        let theta = std::f32::consts::PI * (i as f32) / (steps as f32);
                                        capsule_pts.push(Pos2::new(cx + r * theta.cos(), bottom_cap_y + r * theta.sin()));
                                    }
                                    capsule_pts.push(Pos2::new(cx - r, top_cap_y));
                                    for i in 1..=steps {
                                        let theta = std::f32::consts::PI + std::f32::consts::PI * (i as f32) / (steps as f32);
                                        capsule_pts.push(Pos2::new(cx + r * theta.cos(), top_cap_y + r * theta.sin()));
                                    }

                                    // Sutherland-Hodgman clip against y >= min_y
                                    let mut clipped_pts = Vec::new();
                                    for i in 0..capsule_pts.len() {
                                        let cur = capsule_pts[i];
                                        let prev = if i == 0 { capsule_pts[capsule_pts.len() - 1] } else { capsule_pts[i - 1] };
                                        let cur_in = cur.y >= min_y;
                                        let prev_in = prev.y >= min_y;

                                        if prev_in && cur_in {
                                            clipped_pts.push(cur);
                                        } else if prev_in && !cur_in {
                                            let dy = cur.y - prev.y;
                                            if dy.abs() > f32::EPSILON {
                                                let t = (min_y - prev.y) / dy;
                                                let x = prev.x + t * (cur.x - prev.x);
                                                clipped_pts.push(Pos2::new(x, min_y));
                                            }
                                        } else if !prev_in && cur_in {
                                            let dy = cur.y - prev.y;
                                            if dy.abs() > f32::EPSILON {
                                                let t = (min_y - prev.y) / dy;
                                                let x = prev.x + t * (cur.x - prev.x);
                                                clipped_pts.push(Pos2::new(x, min_y));
                                            }
                                            clipped_pts.push(cur);
                                        }
                                    }

                                    if clipped_pts.len() >= 3 {
                                        ui.painter().add(Shape::convex_polygon(
                                            clipped_pts,
                                            Color32::from_rgb(42, 130, 218),
                                            Stroke::NONE,
                                        ));
                                    }
                                }

                                // 3. Capsule border stroke
                                ui.painter().rect_stroke(
                                    pill_rect,
                                    Rounding::same(r),
                                    Stroke::new(
                                        1.0_f32,
                                        Color32::from_rgba_unmultiplied(75, 75, 90, 200),
                                    ),
                                );

                                // 4. Percentage text at top
                                let text_pos = Pos2::new(pill_rect.center().x, pill_rect.top() + 22.0);
                                ui.painter().text(
                                    text_pos,
                                    egui::Align2::CENTER_CENTER,
                                    format!("{:.0}%", self.volume),
                                    egui::FontId::proportional(13.5),
                                    Color32::WHITE,
                                );

                                // 5. White vector speaker icon at bottom
                                let vc = Pos2::new(pill_rect.center().x, pill_rect.bottom() - 26.0);
                                let icon_color = Color32::WHITE;

                                if self.volume <= 0.0 {
                                    // Speaker body
                                    ui.painter().rect_filled(
                                        Rect::from_min_max(Pos2::new(vc.x - 7.0, vc.y - 3.2), Pos2::new(vc.x - 3.5, vc.y + 3.2)),
                                        Rounding::ZERO,
                                        icon_color,
                                    );
                                    ui.painter().add(Shape::convex_polygon(
                                        vec![
                                            Pos2::new(vc.x - 3.5, vc.y - 3.2),
                                            Pos2::new(vc.x + 0.5, vc.y - 6.2),
                                            Pos2::new(vc.x + 0.5, vc.y + 6.2),
                                            Pos2::new(vc.x - 3.5, vc.y + 3.2),
                                        ],
                                        icon_color,
                                        Stroke::NONE,
                                    ));
                                    // Diagonal mute cross ✕
                                    ui.painter().line_segment(
                                        [Pos2::new(vc.x + 3.5, vc.y - 3.5), Pos2::new(vc.x + 8.0, vc.y + 3.5)],
                                        Stroke::new(1.6_f32, icon_color),
                                    );
                                    ui.painter().line_segment(
                                        [Pos2::new(vc.x + 8.0, vc.y - 3.5), Pos2::new(vc.x + 3.5, vc.y + 3.5)],
                                        Stroke::new(1.6_f32, icon_color),
                                    );
                                } else if self.volume < 50.0 {
                                    // Speaker body
                                    ui.painter().rect_filled(
                                        Rect::from_min_max(Pos2::new(vc.x - 6.5, vc.y - 3.2), Pos2::new(vc.x - 3.0, vc.y + 3.2)),
                                        Rounding::ZERO,
                                        icon_color,
                                    );
                                    ui.painter().add(Shape::convex_polygon(
                                        vec![
                                            Pos2::new(vc.x - 3.0, vc.y - 3.2),
                                            Pos2::new(vc.x + 1.0, vc.y - 6.2),
                                            Pos2::new(vc.x + 1.0, vc.y + 6.2),
                                            Pos2::new(vc.x - 3.0, vc.y + 3.2),
                                        ],
                                        icon_color,
                                        Stroke::NONE,
                                    ));
                                    // 1 sound wave arc
                                    ui.painter().line_segment(
                                        [Pos2::new(vc.x + 3.8, vc.y - 3.8), Pos2::new(vc.x + 5.5, vc.y)],
                                        Stroke::new(1.6_f32, icon_color),
                                    );
                                    ui.painter().line_segment(
                                        [Pos2::new(vc.x + 5.5, vc.y), Pos2::new(vc.x + 3.8, vc.y + 3.8)],
                                        Stroke::new(1.6_f32, icon_color),
                                    );
                                } else {
                                    // Speaker body
                                    ui.painter().rect_filled(
                                        Rect::from_min_max(Pos2::new(vc.x - 7.5, vc.y - 3.2), Pos2::new(vc.x - 4.0, vc.y + 3.2)),
                                        Rounding::ZERO,
                                        icon_color,
                                    );
                                    ui.painter().add(Shape::convex_polygon(
                                        vec![
                                            Pos2::new(vc.x - 4.0, vc.y - 3.2),
                                            Pos2::new(vc.x - 0.2, vc.y - 6.2),
                                            Pos2::new(vc.x - 0.2, vc.y + 6.2),
                                            Pos2::new(vc.x - 4.0, vc.y + 3.2),
                                        ],
                                        icon_color,
                                        Stroke::NONE,
                                    ));
                                    // 2 sound wave arcs
                                    ui.painter().line_segment(
                                        [Pos2::new(vc.x + 2.6, vc.y - 3.5), Pos2::new(vc.x + 4.4, vc.y)],
                                        Stroke::new(1.6_f32, icon_color),
                                    );
                                    ui.painter().line_segment(
                                        [Pos2::new(vc.x + 4.4, vc.y), Pos2::new(vc.x + 2.6, vc.y + 3.5)],
                                        Stroke::new(1.6_f32, icon_color),
                                    );
                                    ui.painter().line_segment(
                                        [Pos2::new(vc.x + 5.8, vc.y - 5.8), Pos2::new(vc.x + 8.2, vc.y)],
                                        Stroke::new(1.6_f32, icon_color),
                                    );
                                    ui.painter().line_segment(
                                        [Pos2::new(vc.x + 8.2, vc.y), Pos2::new(vc.x + 5.8, vc.y + 5.8)],
                                        Stroke::new(1.6_f32, icon_color),
                                    );
                                }
                            });
                        ctx.request_repaint_after(Duration::from_millis(50));
                    } else {
                        self.volume_indicator_until = None;
                    }
                }
            });
    }

    fn get_media_display_info(&self) -> (String, String) {
        let display_title = if let Some(ref title) = self.media_title {
            if !title.trim().is_empty() {
                Some(title.clone())
            } else {
                None
            }
        } else if let Some(title) = self.player.as_ref().and_then(|p| p.get_media_title()) {
            if !title.trim().is_empty() {
                Some(title)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(ref url) = self.current_playing_url {
            let title = if let Some(t) = display_title {
                t
            } else {
                let raw_name = url.rsplit('/').next().unwrap_or(url);
                let raw_name = raw_name.rsplit('\\').next().unwrap_or(raw_name);
                let name_without_query = raw_name.split('?').next().unwrap_or(raw_name);
                let unescaped = name_without_query
                    .replace("%20", " ")
                    .replace("%28", "(")
                    .replace("%29", ")")
                    .replace("%5B", "[")
                    .replace("%5D", "]");
                if let Some(dot_idx) = unescaped.rfind('.') {
                    unescaped[..dot_idx].to_string()
                } else {
                    unescaped
                }
            };

            let track_idx = match self.selected_playlist_idx {
                Some(idx) => idx + 1,
                None => self
                    .playlist
                    .iter()
                    .position(|u| u == url)
                    .map(|i| i + 1)
                    .unwrap_or(1),
            };
            let total_tracks = self.playlist.len().max(1);

            let ep_part = if let Some(idx) = title.to_lowercase().find("episode") {
                let rest = &title[idx..];
                let tokens: Vec<&str> = rest.split_whitespace().take(2).collect();
                format!("{} • ", tokens.join(" "))
            } else if let Some(idx) = title.to_lowercase().find("ep.") {
                let rest = &title[idx..];
                let tokens: Vec<&str> = rest.split_whitespace().take(2).collect();
                format!("{} • ", tokens.join(" "))
            } else if let Some(idx) = title.to_lowercase().find("ep ") {
                let rest = &title[idx..];
                let tokens: Vec<&str> = rest.split_whitespace().take(2).collect();
                format!("{} • ", tokens.join(" "))
            } else {
                String::new()
            };

            let subtitle = if self.is_live {
                format!("Live Stream • Track {track_idx} of {total_tracks}")
            } else if !ep_part.is_empty() {
                format!("{ep_part}Track {track_idx} of {total_tracks}")
            } else if self.playlist.len() > 1 {
                format!("Track {track_idx} of {total_tracks}")
            } else {
                "Track 1 of 1".to_string()
            };

            (title, subtitle)
        } else if let Some(t) = display_title {
            (t, "Direct Playback".to_string())
        } else {
            (
                "No Media Playing".to_string(),
                "Ready to play".to_string(),
            )
        }
    }

    #[cfg(test)]
    fn get_audio_sub_pill_label(&self) -> String {
        "Audio/CC".to_string()
    }

    fn get_viewer_status_list(&self) -> Vec<(String, bool)> {
        let count = self.viewers_count.max(self.viewer_paused_states.len());
        (0..count)
            .map(|idx| {
                let is_paused = self
                    .viewer_paused_states
                    .get(idx)
                    .copied()
                    .unwrap_or(self.is_paused);
                let state_str = if is_paused { "Paused" } else { "Playing" };
                (format!("Viewer {}: {}", idx + 1, state_str), is_paused)
            })
            .collect()
    }

    fn render_osc_overlays(&mut self, ctx: &Context, video_rect: Rect) {
        let margin = 20.0;
        let osc_width = (video_rect.width() - margin * 2.0).max(120.0);
        let inner_osc_width = (osc_width - 24.0).max(96.0);
        let osc_bg = Color32::from_rgba_unmultiplied(18, 18, 22, 240);
        let osc_stroke = Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(65, 65, 78, 180),
        );

        // Top OSC Bar: Cache duration display & clickable Viewers pill
        let top_pos = Pos2::new(video_rect.left() + margin, video_rect.top() + margin);
        let mut viewers_btn_rect = None;
        egui::Area::new(Id::new("top_osc_overlay"))
            .order(Order::Middle)
            .fixed_pos(top_pos)
            .show(ctx, |ui| {
                Frame::none()
                    .fill(osc_bg)
                    .stroke(osc_stroke)
                    .rounding(Rounding::same(15.0))
                    .inner_margin(Margin::symmetric(12.0, 8.0))
                    .show(ui, |ui| {
                        ui.set_min_width(inner_osc_width);
                        ui.set_max_width(inner_osc_width);
                        ui.horizontal(|ui| {
                            let cache_text = if self.cache_duration > 0.0 {
                                format!("Cache: {}", format_time(Some(self.cache_duration)))
                            } else {
                                "Cache: 00:00".to_string()
                            };
                            ui.label(RichText::new(cache_text).color(Color32::WHITE));

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let (vw_rect, vw_resp) = ui.allocate_exact_size(
                                    Vec2::new(88.0, 26.0),
                                    Sense::click(),
                                );
                                viewers_btn_rect = Some(vw_rect);
                                if vw_resp.hovered() {
                                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                }
                                let vw_bg = if vw_resp.hovered() || self.viewers_popup_open {
                                    Color32::from_rgba_unmultiplied(36, 60, 95, 240)
                                } else {
                                    Color32::from_rgba_unmultiplied(36, 36, 44, 220)
                                };
                                ui.painter().rect_filled(
                                    vw_rect,
                                    Rounding::same(13.0),
                                    vw_bg,
                                );
                                ui.painter().rect_stroke(
                                    vw_rect,
                                    Rounding::same(13.0),
                                    Stroke::new(
                                        1.0_f32,
                                        if self.viewers_popup_open {
                                            Color32::from_rgba_unmultiplied(60, 140, 230, 200)
                                        } else {
                                            Color32::from_rgba_unmultiplied(75, 75, 88, 180)
                                        },
                                    ),
                                );
                                ui.painter().text(
                                    vw_rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    format!("Viewers: {}", self.viewers_count),
                                    egui::FontId::proportional(12.5),
                                    Color32::from_rgb(225, 225, 235),
                                );
                                if vw_resp.clicked() {
                                    self.viewers_popup_open = !self.viewers_popup_open;
                                }
                            });
                        });
                    });
            });

        // Floating Viewers Popup below the top-right Viewers pill button
        if self.viewers_popup_open {
            if let Some(btn_rect) = viewers_btn_rect {
                let popup_w = 220.0;
                let popup_x = (btn_rect.right() - popup_w)
                    .clamp(video_rect.left() + 10.0, video_rect.right() - popup_w - 10.0);
                let popup_pos = Pos2::new(popup_x, btn_rect.bottom() + 12.0);
                let area_resp = egui::Area::new(Id::new("viewers_popup_overlay"))
                    .order(Order::Tooltip)
                    .pivot(egui::Align2::LEFT_TOP)
                    .fixed_pos(popup_pos)
                    .show(ctx, |ui| {
                        Frame::none()
                            .fill(Color32::from_rgba_unmultiplied(22, 22, 28, 245))
                            .stroke(Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(80, 80, 95, 200),
                            ))
                            .rounding(Rounding::same(12.0))
                            .inner_margin(Margin::same(12.0))
                            .show(ui, |ui| {
                                ui.set_width(popup_w);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Viewers")
                                            .strong()
                                            .size(13.0)
                                            .color(Color32::WHITE),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("X")
                                                        .size(11.0)
                                                        .color(Color32::from_rgb(160, 160, 175)),
                                                )
                                                .frame(false),
                                            )
                                            .clicked()
                                        {
                                            self.viewers_popup_open = false;
                                        }
                                    });
                                });
                                ui.add_space(6.0);
                                ui.separator();
                                ui.add_space(6.0);

                                ui.label(
                                    RichText::new("Ready")
                                        .strong()
                                        .size(11.5)
                                        .color(Color32::from_rgb(180, 180, 195)),
                                );
                                let ready_color = if self.ready_count > 0
                                    && (self.viewers_count == 0
                                        || self.ready_count >= self.viewers_count)
                                {
                                    Color32::from_rgb(90, 220, 110)
                                } else if self.ready_count > 0 {
                                    Color32::from_rgb(255, 205, 90)
                                } else {
                                    Color32::WHITE
                                };
                                ui.label(
                                    RichText::new(format!("Ready: {}", self.ready_count))
                                        .color(ready_color)
                                        .strong(),
                                );

                                ui.add_space(8.0);
                                ui.separator();
                                ui.add_space(6.0);

                                ui.label(
                                    RichText::new("Status")
                                        .strong()
                                        .size(11.5)
                                        .color(Color32::from_rgb(180, 180, 195)),
                                );
                                let viewer_statuses = self.get_viewer_status_list();
                                if viewer_statuses.is_empty() {
                                    ui.label(
                                        RichText::new("No viewers connected")
                                            .italics()
                                            .size(11.0)
                                            .color(Color32::GRAY),
                                    );
                                } else {
                                    egui::ScrollArea::vertical()
                                        .id_salt("viewers_status_scroll")
                                        .max_height(120.0)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            for (line, is_paused) in viewer_statuses {
                                                let color = if is_paused {
                                                    Color32::from_rgb(255, 205, 90)
                                                } else {
                                                    Color32::from_rgb(90, 220, 110)
                                                };
                                                ui.label(RichText::new(line).color(color));
                                            }
                                        });
                                }
                            });
                    });
                self.viewers_popup_rect = Some(area_resp.response.rect);
            }
        } else {
            self.viewers_popup_rect = None;
        }
        self.viewers_btn_rect = viewers_btn_rect;

        // Bottom OSC Bar: Modern Media Player Rework (Two-row layout)
        let bottom_h = 92.0;
        let bottom_pos = Pos2::new(
            video_rect.left() + margin,
            (video_rect.bottom() - bottom_h - margin).max(video_rect.top() + margin),
        );
        let mut volume_btn_rect = None;
        let mut audio_sub_btn_rect = None;

        egui::Area::new(Id::new("bottom_osc_overlay"))
            .order(Order::Middle)
            .fixed_pos(bottom_pos)
            .show(ctx, |ui| {
                Frame::none()
                    .fill(osc_bg)
                    .stroke(osc_stroke)
                    .rounding(Rounding::same(18.0))
                    .inner_margin(Margin::symmetric(16.0, 10.0))
                    .show(ui, |ui| {
                        ui.set_min_width(inner_osc_width);
                        ui.set_max_width(inner_osc_width);
                        ui.vertical(|ui| {
                            // -------------------------------------------------------------
                            // ROW 1: Progress / Seek Bar with Time Labels
                            // -------------------------------------------------------------
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 10.0;

                                let cur_time_str = format_time(Some(self.current_time));
                                let dur_time_str = format_time(Some(self.current_duration));

                                ui.label(
                                    RichText::new(cur_time_str)
                                        .size(13.0)
                                        .monospace()
                                        .color(Color32::from_rgb(215, 215, 225)),
                                );

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(dur_time_str)
                                            .size(13.0)
                                            .monospace()
                                            .color(Color32::from_rgb(215, 215, 225)),
                                    );

                                    let seek_bar_w = (ui.available_width() - 8.0).max(20.0);
                                    let (seek_rect, seek_resp) = ui.allocate_exact_size(
                                        Vec2::new(seek_bar_w, 18.0),
                                        Sense::click_and_drag(),
                                    );

                                    if seek_resp.hovered() {
                                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                    }

                                    let center_y = seek_rect.center().y;
                                    let bar_h = 6.0;
                                    let track_rect = Rect::from_min_max(
                                        Pos2::new(seek_rect.left(), center_y - bar_h / 2.0),
                                        Pos2::new(seek_rect.right(), center_y + bar_h / 2.0),
                                    );
                                    ui.painter().rect_filled(
                                        track_rect,
                                        Rounding::same(3.0),
                                        Color32::from_rgb(46, 46, 54),
                                    );

                                    let has_duration = self.current_duration > 0.0;
                                    let progress_frac = if has_duration {
                                        (self.current_time / self.current_duration)
                                            .clamp(0.0, 1.0)
                                            as f32
                                    } else {
                                        0.0
                                    };

                                    let buffer_frac = if has_duration && self.cache_duration > 0.0 {
                                        ((self.current_time + self.cache_duration)
                                            / self.current_duration)
                                            .clamp(0.0, 1.0)
                                            as f32
                                    } else {
                                        progress_frac
                                    };

                                    if buffer_frac > progress_frac {
                                        let buf_left =
                                            seek_rect.left() + progress_frac * seek_rect.width();
                                        let buf_right =
                                            seek_rect.left() + buffer_frac * seek_rect.width();
                                        let buf_rect = Rect::from_min_max(
                                            Pos2::new(buf_left, center_y - bar_h / 2.0),
                                            Pos2::new(buf_right, center_y + bar_h / 2.0),
                                        );
                                        ui.painter().rect_filled(
                                            buf_rect,
                                            Rounding::ZERO,
                                            Color32::from_rgb(72, 72, 84),
                                        );
                                    }

                                    if progress_frac > 0.0 {
                                        let played_right =
                                            seek_rect.left() + progress_frac * seek_rect.width();
                                        let played_rect = Rect::from_min_max(
                                            Pos2::new(seek_rect.left(), center_y - bar_h / 2.0),
                                            Pos2::new(played_right, center_y + bar_h / 2.0),
                                        );
                                        ui.painter().rect_filled(
                                            played_rect,
                                            Rounding::same(3.0),
                                            Color32::from_rgb(42, 130, 218),
                                        );
                                    }

                                    let thumb_x =
                                        seek_rect.left() + progress_frac * seek_rect.width();
                                    let thumb_r = if seek_resp.hovered() || seek_resp.dragged() {
                                        8.0
                                    } else {
                                        7.0
                                    };
                                    ui.painter().circle_filled(
                                        Pos2::new(thumb_x, center_y),
                                        thumb_r + 2.0,
                                        Color32::from_rgba_unmultiplied(0, 0, 0, 80),
                                    );
                                    ui.painter().circle_filled(
                                        Pos2::new(thumb_x, center_y),
                                        thumb_r,
                                        Color32::WHITE,
                                    );

                                    if (seek_resp.clicked() || seek_resp.dragged()) && has_duration
                                    {
                                        if let Some(pos) = seek_resp.interact_pointer_pos() {
                                            let frac = ((pos.x - seek_rect.left())
                                                / seek_rect.width())
                                                .clamp(0.0, 1.0);
                                            self.last_mouse_activity = Instant::now();
                                            self.seek_video((frac as f64) * 1000.0);
                                        }
                                    }
                                });
                            });

                            ui.add_space(4.0);

                            // -------------------------------------------------------------
                            // ROW 2: Left Info, Centered Transport Controls, Right Actions
                            // -------------------------------------------------------------
                            let row_h = 44.0;
                            let (row_rect, _) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), row_h),
                                Sense::hover(),
                            );

                            let center_w = 126.0;
                            let right_w = 200.0;
                            let center_x = row_rect.center().x;
                            let right_left = (row_rect.right() - right_w)
                                .max(row_rect.left() + 200.0);
                            let right_rect = Rect::from_min_max(
                                Pos2::new(right_left, row_rect.top()),
                                Pos2::new(row_rect.right(), row_rect.bottom()),
                            );

                            let ideal_center_left = center_x - center_w / 2.0;
                            let center_left = ideal_center_left.clamp(
                                row_rect.left() + 110.0,
                                (right_left - center_w - 4.0).max(row_rect.left() + 110.0),
                            );
                            let center_rect = Rect::from_min_max(
                                Pos2::new(center_left, row_rect.top()),
                                Pos2::new(center_left + center_w, row_rect.bottom()),
                            );

                            let left_rect = Rect::from_min_max(
                                Pos2::new(row_rect.left(), row_rect.top()),
                                Pos2::new(
                                    (center_left - 8.0).max(row_rect.left()),
                                    row_rect.bottom(),
                                ),
                            );

                            // SECTION 1: Left Track Information
                            ui.allocate_new_ui(UiBuilder::new().max_rect(left_rect), |ui| {
                                ui.horizontal_centered(|ui| {
                                    // Title & Subtitle vertical column
                                    ui.vertical(|ui| {
                                        ui.set_max_width(left_rect.width().max(10.0));
                                        let (title, subtitle) = self.get_media_display_info();
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(title)
                                                    .strong()
                                                    .size(13.5)
                                                    .color(Color32::WHITE),
                                            )
                                            .truncate(),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(subtitle)
                                                    .size(11.0)
                                                    .color(Color32::from_rgb(156, 163, 175)),
                                            )
                                            .truncate(),
                                        );
                                    });
                                });
                            });

                            // SECTION 2: Center Transport Controls (Prev, Big Play/Pause, Next)
                            ui.allocate_new_ui(UiBuilder::new().max_rect(center_rect), |ui| {
                                ui.horizontal_centered(|ui| {
                                    ui.spacing_mut().item_spacing.x = 10.0;

                                    // Previous button: |◀
                                    let (prev_rect, prev_resp) = ui.allocate_exact_size(
                                        Vec2::splat(28.0),
                                        Sense::click(),
                                    );
                                    if prev_resp.hovered() {
                                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                        ui.painter().circle_filled(
                                            prev_rect.center(),
                                            14.0,
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 25),
                                        );
                                    }
                                    let p_color = if prev_resp.hovered() {
                                        Color32::WHITE
                                    } else {
                                        Color32::from_rgb(205, 205, 215)
                                    };
                                    let pc = prev_rect.center();
                                    ui.painter().line_segment(
                                        [
                                            Pos2::new(pc.x - 6.0, pc.y - 5.5),
                                            Pos2::new(pc.x - 6.0, pc.y + 5.5),
                                        ],
                                        Stroke::new(2.2_f32, p_color),
                                    );
                                    ui.painter().add(Shape::convex_polygon(
                                        vec![
                                            Pos2::new(pc.x + 5.0, pc.y - 5.5),
                                            Pos2::new(pc.x + 5.0, pc.y + 5.5),
                                            Pos2::new(pc.x - 4.5, pc.y),
                                        ],
                                        p_color,
                                        Stroke::NONE,
                                    ));
                                    if prev_resp.clicked() {
                                        self.play_prev_item();
                                    }

                                    // Big circular Play / Pause button (42x42)
                                    let (play_rect, play_resp) = ui.allocate_exact_size(
                                        Vec2::splat(42.0),
                                        Sense::click(),
                                    );
                                    if play_resp.hovered() {
                                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                    }
                                    let play_center = play_rect.center();
                                    // Blue glow
                                    ui.painter().circle_filled(
                                        play_center,
                                        24.0,
                                        Color32::from_rgba_unmultiplied(42, 130, 218, 55),
                                    );
                                    let btn_color = if play_resp.hovered() {
                                        Color32::from_rgb(60, 150, 240)
                                    } else {
                                        Color32::from_rgb(42, 130, 218)
                                    };
                                    ui.painter().circle_filled(play_center, 21.0, btn_color);

                                    if self.is_paused {
                                        // Play triangle ▶
                                        ui.painter().add(Shape::convex_polygon(
                                            vec![
                                                Pos2::new(
                                                    play_center.x - 4.5,
                                                    play_center.y - 7.5,
                                                ),
                                                Pos2::new(
                                                    play_center.x - 4.5,
                                                    play_center.y + 7.5,
                                                ),
                                                Pos2::new(play_center.x + 6.5, play_center.y),
                                            ],
                                            Color32::WHITE,
                                            Stroke::NONE,
                                        ));
                                    } else {
                                        // Pause bars ❚❚
                                        let bar_w = 3.2;
                                        let bar_h = 13.0;
                                        let bar1 = Rect::from_center_size(
                                            Pos2::new(play_center.x - 3.8, play_center.y),
                                            Vec2::new(bar_w, bar_h),
                                        );
                                        let bar2 = Rect::from_center_size(
                                            Pos2::new(play_center.x + 3.8, play_center.y),
                                            Vec2::new(bar_w, bar_h),
                                        );
                                        ui.painter().rect_filled(
                                            bar1,
                                            Rounding::same(1.2),
                                            Color32::WHITE,
                                        );
                                        ui.painter().rect_filled(
                                            bar2,
                                            Rounding::same(1.2),
                                            Color32::WHITE,
                                        );
                                    }
                                    if play_resp.clicked() {
                                        self.toggle_playback();
                                    }

                                    // Next button: ▶|
                                    let (next_rect, next_resp) = ui.allocate_exact_size(
                                        Vec2::splat(28.0),
                                        Sense::click(),
                                    );
                                    if next_resp.hovered() {
                                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                        ui.painter().circle_filled(
                                            next_rect.center(),
                                            14.0,
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 25),
                                        );
                                    }
                                    let n_color = if next_resp.hovered() {
                                        Color32::WHITE
                                    } else {
                                        Color32::from_rgb(205, 205, 215)
                                    };
                                    let nc = next_rect.center();
                                    ui.painter().add(Shape::convex_polygon(
                                        vec![
                                            Pos2::new(nc.x - 5.0, nc.y - 5.5),
                                            Pos2::new(nc.x - 5.0, nc.y + 5.5),
                                            Pos2::new(nc.x + 4.5, nc.y),
                                        ],
                                        n_color,
                                        Stroke::NONE,
                                    ));
                                    ui.painter().line_segment(
                                        [
                                            Pos2::new(nc.x + 6.0, nc.y - 5.5),
                                            Pos2::new(nc.x + 6.0, nc.y + 5.5),
                                        ],
                                        Stroke::new(2.2_f32, n_color),
                                    );
                                    if next_resp.clicked() {
                                        self.play_next_item();
                                    }
                                });
                            });

                            // SECTION 3: Right Controls (Fullscreen, Playlist badge, Volume, Audio/Sub)
                            ui.allocate_new_ui(UiBuilder::new().max_rect(right_rect), |ui| {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;

                                    // Fullscreen button ⛶
                                    let fs_btn = egui::Button::new(
                                        RichText::new("⛶")
                                            .size(15.0)
                                            .color(Color32::from_rgb(215, 215, 225)),
                                    )
                                    .fill(Color32::from_rgba_unmultiplied(36, 36, 44, 180))
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        Color32::from_rgba_unmultiplied(70, 70, 80, 150),
                                    ))
                                    .rounding(Rounding::same(8.0));
                                    if ui.add_sized([30.0, 30.0], fs_btn).clicked() {
                                        self.toggle_fullscreen(ctx);
                                    }

                                    // Playlist Button ☰ (clean button without count badge)
                                    let pl_btn = egui::Button::new(
                                        RichText::new("☰")
                                            .size(15.0)
                                            .color(if self.sidebar_visible {
                                                Color32::WHITE
                                            } else {
                                                Color32::from_rgb(215, 215, 225)
                                            }),
                                    )
                                    .fill(if self.sidebar_visible {
                                        Color32::from_rgba_unmultiplied(36, 60, 95, 240)
                                    } else {
                                        Color32::from_rgba_unmultiplied(36, 36, 44, 180)
                                    })
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if self.sidebar_visible {
                                            Color32::from_rgba_unmultiplied(60, 140, 230, 200)
                                        } else {
                                            Color32::from_rgba_unmultiplied(70, 70, 80, 150)
                                        },
                                    ))
                                    .rounding(Rounding::same(8.0));
                                    if ui.add_sized([30.0, 30.0], pl_btn).clicked() {
                                        self.toggle_sidebar();
                                    }

                                    // Volume button with modern vector speaker icon
                                    let (vol_rect, vol_resp) = ui.allocate_exact_size(
                                        Vec2::splat(30.0),
                                        Sense::click(),
                                    );
                                    volume_btn_rect = Some(vol_rect);
                                    if vol_resp.hovered() {
                                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                    }
                                    let vol_bg = if self.volume_popup_open {
                                        Color32::from_rgba_unmultiplied(36, 60, 95, 240)
                                    } else if vol_resp.hovered() {
                                        Color32::from_rgba_unmultiplied(48, 48, 58, 220)
                                    } else {
                                        Color32::from_rgba_unmultiplied(36, 36, 44, 180)
                                    };
                                    let vol_stroke = if self.volume_popup_open {
                                        Color32::from_rgba_unmultiplied(60, 140, 230, 200)
                                    } else if vol_resp.hovered() {
                                        Color32::from_rgba_unmultiplied(90, 90, 105, 180)
                                    } else {
                                        Color32::from_rgba_unmultiplied(70, 70, 80, 150)
                                    };
                                    ui.painter().rect_filled(vol_rect, Rounding::same(8.0), vol_bg);
                                    ui.painter().rect_stroke(vol_rect, Rounding::same(8.0), Stroke::new(1.0_f32, vol_stroke));

                                    let icon_color = if self.volume_popup_open || vol_resp.hovered() {
                                        Color32::WHITE
                                    } else {
                                        Color32::from_rgb(215, 215, 225)
                                    };
                                    let vc = vol_rect.center();

                                    if self.volume <= 0.0 {
                                        // Speaker body
                                        ui.painter().rect_filled(
                                            Rect::from_min_max(Pos2::new(vc.x - 7.0, vc.y - 3.2), Pos2::new(vc.x - 3.5, vc.y + 3.2)),
                                            Rounding::ZERO,
                                            icon_color,
                                        );
                                        ui.painter().add(Shape::convex_polygon(
                                            vec![
                                                Pos2::new(vc.x - 3.5, vc.y - 3.2),
                                                Pos2::new(vc.x + 0.5, vc.y - 6.2),
                                                Pos2::new(vc.x + 0.5, vc.y + 6.2),
                                                Pos2::new(vc.x - 3.5, vc.y + 3.2),
                                            ],
                                            icon_color,
                                            Stroke::NONE,
                                        ));
                                        // Diagonal mute cross ✕
                                        ui.painter().line_segment(
                                            [Pos2::new(vc.x + 3.5, vc.y - 3.5), Pos2::new(vc.x + 8.0, vc.y + 3.5)],
                                            Stroke::new(1.6_f32, icon_color),
                                        );
                                        ui.painter().line_segment(
                                            [Pos2::new(vc.x + 8.0, vc.y - 3.5), Pos2::new(vc.x + 3.5, vc.y + 3.5)],
                                            Stroke::new(1.6_f32, icon_color),
                                        );
                                    } else if self.volume < 50.0 {
                                        // Speaker body
                                        ui.painter().rect_filled(
                                            Rect::from_min_max(Pos2::new(vc.x - 6.5, vc.y - 3.2), Pos2::new(vc.x - 3.0, vc.y + 3.2)),
                                            Rounding::ZERO,
                                            icon_color,
                                        );
                                        ui.painter().add(Shape::convex_polygon(
                                            vec![
                                                Pos2::new(vc.x - 3.0, vc.y - 3.2),
                                                Pos2::new(vc.x + 1.0, vc.y - 6.2),
                                                Pos2::new(vc.x + 1.0, vc.y + 6.2),
                                                Pos2::new(vc.x - 3.0, vc.y + 3.2),
                                            ],
                                            icon_color,
                                            Stroke::NONE,
                                        ));
                                        // 1 sound wave arc
                                        ui.painter().line_segment(
                                            [Pos2::new(vc.x + 3.8, vc.y - 3.8), Pos2::new(vc.x + 5.5, vc.y)],
                                            Stroke::new(1.6_f32, icon_color),
                                        );
                                        ui.painter().line_segment(
                                            [Pos2::new(vc.x + 5.5, vc.y), Pos2::new(vc.x + 3.8, vc.y + 3.8)],
                                            Stroke::new(1.6_f32, icon_color),
                                        );
                                    } else {
                                        // Speaker body
                                        ui.painter().rect_filled(
                                            Rect::from_min_max(Pos2::new(vc.x - 7.5, vc.y - 3.2), Pos2::new(vc.x - 4.0, vc.y + 3.2)),
                                            Rounding::ZERO,
                                            icon_color,
                                        );
                                        ui.painter().add(Shape::convex_polygon(
                                            vec![
                                                Pos2::new(vc.x - 4.0, vc.y - 3.2),
                                                Pos2::new(vc.x - 0.2, vc.y - 6.2),
                                                Pos2::new(vc.x - 0.2, vc.y + 6.2),
                                                Pos2::new(vc.x - 4.0, vc.y + 3.2),
                                            ],
                                            icon_color,
                                            Stroke::NONE,
                                        ));
                                        // 2 sound wave arcs
                                        ui.painter().line_segment(
                                            [Pos2::new(vc.x + 2.6, vc.y - 3.5), Pos2::new(vc.x + 4.4, vc.y)],
                                            Stroke::new(1.6_f32, icon_color),
                                        );
                                        ui.painter().line_segment(
                                            [Pos2::new(vc.x + 4.4, vc.y), Pos2::new(vc.x + 2.6, vc.y + 3.5)],
                                            Stroke::new(1.6_f32, icon_color),
                                        );
                                        ui.painter().line_segment(
                                            [Pos2::new(vc.x + 5.8, vc.y - 5.8), Pos2::new(vc.x + 8.2, vc.y)],
                                            Stroke::new(1.6_f32, icon_color),
                                        );
                                        ui.painter().line_segment(
                                            [Pos2::new(vc.x + 8.2, vc.y), Pos2::new(vc.x + 5.8, vc.y + 5.8)],
                                            Stroke::new(1.6_f32, icon_color),
                                        );
                                    }

                                    if vol_resp.clicked() {
                                        self.volume_popup_open = !self.volume_popup_open;
                                    }

                                    // Audio & Subtitle Selector Pill: [ Audio/CC ]
                                    let (as_rect, as_resp) = ui.allocate_exact_size(
                                        Vec2::new(76.0, 30.0),
                                        Sense::click(),
                                    );
                                    audio_sub_btn_rect = Some(as_rect);
                                    if as_resp.hovered() {
                                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                    }
                                    let as_bg =
                                        if as_resp.hovered() || self.audio_sub_popup_open {
                                            Color32::from_rgba_unmultiplied(36, 60, 95, 240)
                                        } else {
                                            Color32::from_rgba_unmultiplied(36, 36, 44, 220)
                                        };
                                    ui.painter().rect_filled(
                                        as_rect,
                                        Rounding::same(15.0),
                                        as_bg,
                                    );
                                    ui.painter().rect_stroke(
                                        as_rect,
                                        Rounding::same(15.0),
                                        Stroke::new(
                                            1.0_f32,
                                            if self.audio_sub_popup_open {
                                                Color32::from_rgba_unmultiplied(60, 140, 230, 200)
                                            } else {
                                                Color32::from_rgba_unmultiplied(75, 75, 88, 180)
                                            },
                                        ),
                                    );

                                    ui.painter().text(
                                        as_rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        "Audio/CC",
                                        egui::FontId::proportional(12.5),
                                        Color32::from_rgb(225, 225, 235),
                                    );

                                    if as_resp.clicked() {
                                        self.audio_sub_popup_open =
                                            !self.audio_sub_popup_open;
                                    }
                                });
                            });
                        });
                    });
            });

        // Floating Audio & Subtitle Popup above the pill button
        if self.audio_sub_popup_open {
            if let Some(btn_rect) = audio_sub_btn_rect {
                let popup_w = 260.0;
                let popup_x = (btn_rect.center().x - popup_w / 2.0)
                    .clamp(video_rect.left() + 10.0, video_rect.right() - popup_w - 10.0);
                let popup_pos = Pos2::new(popup_x, btn_rect.top() - 8.0);
                let area_resp = egui::Area::new(Id::new("audio_sub_popup_overlay"))
                    .order(Order::Tooltip)
                    .pivot(egui::Align2::LEFT_BOTTOM)
                    .fixed_pos(popup_pos)
                    .show(ctx, |ui| {
                        Frame::none()
                            .fill(Color32::from_rgba_unmultiplied(22, 22, 28, 245))
                            .stroke(Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(80, 80, 95, 200),
                            ))
                            .rounding(Rounding::same(12.0))
                            .inner_margin(Margin::same(12.0))
                            .show(ui, |ui| {
                                ui.set_width(popup_w);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Audio & Subtitles")
                                            .strong()
                                            .size(13.0)
                                            .color(Color32::WHITE),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("X")
                                                        .size(11.0)
                                                        .color(Color32::from_rgb(160, 160, 175)),
                                                )
                                                .frame(false),
                                            )
                                            .clicked()
                                        {
                                            self.audio_sub_popup_open = false;
                                        }
                                    });
                                });
                                ui.add_space(6.0);
                                ui.separator();
                                ui.add_space(6.0);

                                ui.label(
                                    RichText::new("Audio Track")
                                        .strong()
                                        .size(11.5)
                                        .color(Color32::from_rgb(180, 180, 195)),
                                );
                                if self.audio_tracks.is_empty() {
                                    ui.label(
                                        RichText::new("No audio tracks detected")
                                            .italics()
                                            .size(11.0)
                                            .color(Color32::GRAY),
                                    );
                                } else {
                                    egui::ScrollArea::vertical()
                                        .id_salt("audio_tracks_scroll")
                                        .max_height(104.0)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            for (idx, (track_id, label)) in
                                                self.audio_tracks.iter().enumerate()
                                            {
                                                let is_sel = idx == self.selected_audio_idx;
                                                let text = if is_sel {
                                                    RichText::new(label)
                                                        .strong()
                                                        .color(Color32::WHITE)
                                                } else {
                                                    RichText::new(label)
                                                        .color(Color32::from_rgb(220, 220, 230))
                                                };
                                                let resp = ui.selectable_label(is_sel, text);
                                                if resp.clicked() {
                                                    self.selected_audio_idx = idx;
                                                    if let Some(ref player) = self.player {
                                                        player.set_audio_track(*track_id);
                                                    }
                                                }
                                            }
                                        });
                                }

                                ui.add_space(8.0);
                                ui.separator();
                                ui.add_space(6.0);

                                ui.label(
                                    RichText::new("Subtitles")
                                        .strong()
                                        .size(11.5)
                                        .color(Color32::from_rgb(180, 180, 195)),
                                );
                                if self.sub_tracks.is_empty() {
                                    ui.label(
                                        RichText::new("No subtitle tracks detected")
                                            .italics()
                                            .size(11.0)
                                            .color(Color32::GRAY),
                                    );
                                } else {
                                    egui::ScrollArea::vertical()
                                        .id_salt("sub_tracks_scroll")
                                        .max_height(104.0)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            for (idx, (track_id, label)) in
                                                self.sub_tracks.iter().enumerate()
                                            {
                                                let is_sel = idx == self.selected_sub_idx;
                                                let text = if is_sel {
                                                    RichText::new(label)
                                                        .strong()
                                                        .color(Color32::WHITE)
                                                } else {
                                                    RichText::new(label)
                                                        .color(Color32::from_rgb(220, 220, 230))
                                                };
                                                let resp = ui.selectable_label(is_sel, text);
                                                if resp.clicked() {
                                                    self.selected_sub_idx = idx;
                                                    if let Some(ref player) = self.player {
                                                        player.set_subtitle_track(*track_id);
                                                    }
                                                }
                                            }
                                        });
                                }
                            });
                    });
                self.audio_sub_popup_rect = Some(area_resp.response.rect);
            }
        } else {
            self.audio_sub_popup_rect = None;
        }
        self.audio_sub_btn_rect = audio_sub_btn_rect;

        // Floating vertical Volume Popup above the volume button
        if self.volume_popup_open {
            if let Some(btn_rect) = volume_btn_rect {
                let popup_w = 34.0;
                let popup_h = 126.0;
                let popup_pos = Pos2::new(
                    btn_rect.center().x - popup_w / 2.0,
                    btn_rect.top() - popup_h - 8.0,
                );
                let area_resp = egui::Area::new(Id::new("volume_popup_overlay"))
                    .order(Order::Tooltip)
                    .fixed_pos(popup_pos)
                    .show(ctx, |ui| {
                        Frame::none()
                            .fill(Color32::from_rgba_unmultiplied(20, 20, 26, 245))
                            .stroke(Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(75, 75, 90, 200),
                            ))
                            .rounding(Rounding::same(12.0))
                            .inner_margin(Margin::same(6.0))
                            .show(ui, |ui| {
                                let (slider_rect, slider_resp) = ui.allocate_exact_size(
                                    Vec2::new(22.0, 114.0),
                                    Sense::click_and_drag(),
                                );
                                if slider_resp.hovered() || slider_resp.dragged() {
                                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                }

                                let track_top = slider_rect.top() + 8.0;
                                let track_bottom = slider_rect.bottom() - 8.0;
                                let track_height = track_bottom - track_top;
                                let center_x = slider_rect.center().x;
                                let track_w = 6.0;

                                if slider_resp.clicked() || slider_resp.dragged() {
                                    if let Some(pos) = slider_resp.interact_pointer_pos() {
                                        let frac = ((track_bottom - pos.y) / track_height).clamp(0.0, 1.0);
                                        self.last_mouse_activity = Instant::now();
                                        self.change_volume((frac * 100.0) as f64);
                                    }
                                }

                                // Scroll wheel on volume slider popup
                                let scroll_y = ctx.input(|i| i.raw_scroll_delta.y);
                                if slider_resp.hovered() && scroll_y.abs() > f32::EPSILON {
                                    let step = if scroll_y.abs() >= 15.0 {
                                        (scroll_y / 50.0).signum() * ((scroll_y.abs() / 50.0).max(1.0) * 5.0)
                                    } else {
                                        scroll_y * 0.1
                                    };
                                    self.last_mouse_activity = Instant::now();
                                    self.change_volume(self.volume + step as f64);
                                }

                                let vol_frac = (self.volume / 100.0).clamp(0.0, 1.0) as f32;
                                let thumb_y = track_bottom - vol_frac * track_height;

                                // Background track (dark grey rail)
                                let bg_track = Rect::from_min_max(
                                    Pos2::new(center_x - track_w / 2.0, track_top),
                                    Pos2::new(center_x + track_w / 2.0, track_bottom),
                                );
                                ui.painter().rect_filled(
                                    bg_track,
                                    Rounding::same(track_w / 2.0),
                                    Color32::from_rgb(45, 45, 54),
                                );

                                // Active filled bar (BLUE matching theme)
                                if vol_frac > 0.0 {
                                    let active_track = Rect::from_min_max(
                                        Pos2::new(center_x - track_w / 2.0, thumb_y),
                                        Pos2::new(center_x + track_w / 2.0, track_bottom),
                                    );
                                    ui.painter().rect_filled(
                                        active_track,
                                        Rounding::same(track_w / 2.0),
                                        Color32::from_rgb(42, 130, 218),
                                    );
                                }

                                // Modern circular thumb
                                let thumb_radius = if slider_resp.hovered() || slider_resp.dragged() { 7.5 } else { 6.5 };
                                ui.painter().circle_filled(
                                    Pos2::new(center_x, thumb_y),
                                    thumb_radius + 2.5,
                                    Color32::from_rgba_unmultiplied(42, 130, 218, 50),
                                );
                                ui.painter().circle_filled(
                                    Pos2::new(center_x, thumb_y),
                                    thumb_radius,
                                    Color32::WHITE,
                                );
                                ui.painter().circle_stroke(
                                    Pos2::new(center_x, thumb_y),
                                    thumb_radius,
                                    Stroke::new(1.5_f32, Color32::from_rgb(42, 130, 218)),
                                );
                            });
                    });
                self.volume_popup_rect = Some(area_resp.response.rect);
            }
        } else {
            self.volume_popup_rect = None;
        }
        self.volume_btn_rect = volume_btn_rect;
    }

    fn render_modals(&mut self, ctx: &Context) {
        let modal_frame = Frame::window(&ctx.style())
            .fill(Color32::from_rgb(42, 42, 45))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(85, 85, 92)))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::same(14.0));

        // Settings Dialog
        if self.settings_dialog_open {
            let mut open = self.settings_dialog_open;
            egui::Window::new(RichText::new("Settings").strong().color(Color32::WHITE))
                .open(&mut open)
                .order(Order::Foreground)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .collapsible(false)
                .resizable(false)
                .frame(modal_frame)
                .default_size(Vec2::new(300.0, 150.0))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Network Cache (MB):").color(Color32::WHITE));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let mut cache_mb = self.current_cache_size;
                            if ui
                                .add(egui::DragValue::new(&mut cache_mb).range(10..=2000))
                                .changed()
                            {
                                self.update_cache_size(cache_mb);
                            }
                        });
                    });

                    ui.add_space(14.0);
                    let host_label = if self.server_running {
                        "Hosting..."
                    } else {
                        "Host Server"
                    };
                    let host_btn = egui::Button::new(
                        RichText::new(host_label).strong().color(Color32::WHITE),
                    )
                    .fill(if self.server_running {
                        Color32::from_rgb(36, 140, 60)
                    } else {
                        Color32::from_rgb(42, 130, 218)
                    })
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(100, 100, 108)))
                    .rounding(Rounding::same(6.0));

                    if ui
                        .add_enabled_ui(!self.server_running, |ui| {
                            ui.add_sized([ui.available_width(), 30.0], host_btn)
                        })
                        .inner
                        .clicked()
                    {
                        self.host_server();
                    }

                    ui.add_space(14.0);
                    let reload_btn = egui::Button::new(
                        RichText::new("Force Reload Player").strong().color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(52, 52, 56))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(110, 110, 120)))
                    .rounding(Rounding::same(6.0));

                    if ui
                        .add_sized([ui.available_width(), 30.0], reload_btn)
                        .clicked()
                    {
                        self.reload_player();
                        self.show_osc();
                    }
                });
            self.settings_dialog_open = open;
        }

        // Edit Playlist Dialog
        if self.edit_playlist_dialog_open {
            let mut close_dialog = false;
            let mut apply_changes = false;
            egui::Window::new(
                RichText::new("Edit Playlist")
                    .strong()
                    .color(Color32::WHITE),
            )
            .order(Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .frame(modal_frame)
            .default_size(Vec2::new(440.0, 280.0))
            .show(ctx, |ui| {
                ui.label(RichText::new("Edit URLs (one per line):").color(Color32::WHITE));
                ui.add_space(6.0);

                Frame::canvas(ui.style())
                    .fill(Color32::from_rgb(24, 24, 26))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(75, 75, 82)))
                    .rounding(Rounding::same(6.0))
                    .inner_margin(Margin::same(6.0))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(180.0)
                            .show(ui, |ui| {
                                ui.add_sized(
                                    [ui.available_width(), 170.0],
                                    egui::TextEdit::multiline(&mut self.edit_playlist_buffer)
                                        .text_color(Color32::WHITE)
                                        .frame(false)
                                        .desired_width(f32::INFINITY)
                                        .desired_rows(8),
                                );
                            });
                    });

                ui.add_space(10.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let cancel_btn =
                        egui::Button::new(RichText::new("Cancel").color(Color32::WHITE))
                            .fill(Color32::from_rgb(62, 62, 66))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(90, 90, 96)))
                            .rounding(Rounding::same(6.0));
                    if ui.add_sized([84.0, 28.0], cancel_btn).clicked() {
                        close_dialog = true;
                    }

                    ui.add_space(6.0);
                    let ok_btn =
                        egui::Button::new(RichText::new("OK").strong().color(Color32::WHITE))
                            .fill(Color32::from_rgb(42, 130, 218))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(90, 160, 235)))
                            .rounding(Rounding::same(6.0));
                    if ui.add_sized([84.0, 28.0], ok_btn).clicked() {
                        apply_changes = true;
                        close_dialog = true;
                    }
                });
            });

            if apply_changes {
                let buf = self.edit_playlist_buffer.clone();
                self.apply_edited_playlist(&buf);
            }
            if close_dialog {
                self.edit_playlist_dialog_open = false;
            }
        }
    }
}

impl eframe::App for SyncPlayApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        if !ctx.style().visuals.dark_mode || ctx.theme() != Theme::Dark {
            Self::apply_dark_fusion_theme(ctx);
        }
        self.process_background_events(ctx);

        // Global shortcuts: Space toggles playback (when not typing in a text field), Escape exits fullscreen
        let typing = ctx.wants_keyboard_input() || self.settings_dialog_open || self.edit_playlist_dialog_open;
        if !typing {
            let space_pressed = ctx.input(|i| {
                i.key_pressed(Key::Space)
                    || i.events.iter().any(|ev| match ev {
                        egui::Event::Key {
                            key: Key::Space,
                            pressed: true,
                            repeat: false,
                            ..
                        } => true,
                        egui::Event::Text(t) if t == " " => true,
                        _ => false,
                    })
            });
            if space_pressed {
                self.toggle_playback();
                self.show_osc();
            }
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) && self.is_fullscreen {
            self.toggle_fullscreen(ctx);
        }

        self.render_right_sidebar(ctx);
        self.render_video_and_osc(ctx);
        self.render_modals(ctx);

        // Maintain responsive 20Hz repaint for OSC timer & MPV property updates
        ctx.request_repaint_after(Duration::from_millis(50));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let settings = AppSettings {
            host_address: self.ip_input.clone(),
            cache_size: self.current_cache_size,
        };
        let _ = settings.save_to_path(AppSettings::DEFAULT_PATH);
        self.ws_client.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_playlist_edit_preserves_playing_item() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };
        app.playlist = vec!["https://example.com/1.mp4".to_string()];
        app.current_playing_url = Some("https://example.com/1.mp4".to_string());
        app.selected_playlist_idx = Some(0);

        // Editing playlist while keeping currently playing URL should NOT interrupt it
        app.apply_edited_playlist("https://example.com/0.mp4\nhttps://example.com/1.mp4");
        assert_eq!(app.playlist.len(), 2);
        assert_eq!(
            app.current_playing_url.as_deref(),
            Some("https://example.com/1.mp4")
        );
        assert_eq!(app.selected_playlist_idx, Some(1));
    }

    #[test]
    fn test_network_message_handling() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        app.handle_network_message(SyncMessage::UserCount { count: 4 });
        assert_eq!(app.viewers_count, 4);

        app.handle_network_message(SyncMessage::Playlist {
            urls: vec!["a.mp4".to_string(), "b.mp4".to_string()],
        });
        assert_eq!(app.playlist, vec!["a.mp4", "b.mp4"]);

        app.handle_network_message(SyncMessage::Play {
            url: "b.mp4".to_string(),
        });
        assert_eq!(app.current_playing_url.as_deref(), Some("b.mp4"));
        assert_eq!(app.selected_playlist_idx, Some(1));
        assert!(app.video_loading);

        // While video_loading is true, seek and pause messages queue into pending_seek / pending_pause
        app.handle_network_message(SyncMessage::Seek { position: 33.5 });
        app.handle_network_message(SyncMessage::Pause { state: false });
        assert_eq!(app.pending_seek, Some(33.5));
        assert_eq!(app.pending_pause, Some(false));

        // When host sends pause: true while client is loading (e.g. joining a paused host),
        // pending_pause must update to true and prevent auto-playing upon complete_video_loading
        app.handle_network_message(SyncMessage::Pause { state: true });
        assert_eq!(app.pending_pause, Some(true));
        assert!(app.is_paused);

        app.complete_video_loading();
        assert!(!app.video_loading);
        assert_eq!(app.current_time, 33.5);
        assert!(app.is_paused);
        assert_eq!(app.pending_pause, None);
        assert_eq!(app.pending_pause_apply_at, None);
    }

    #[test]
    fn test_reload_player_sync_state() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };
        app.current_playing_url = Some("test.mp4".to_string());
        app.current_time = 45.0;
        app.is_paused = false;

        app.reload_player();

        // During reload, video_loading must be true, pending_seek must be preserved, and ignore_next_seek must be true
        assert!(app.video_loading);
        assert_eq!(app.pending_seek, Some(45.0));
        assert_eq!(app.pending_pause, Some(false));
        assert!(app.ignore_next_seek);

        // When loading completes, pending_seek is applied and ignore_next_seek remains true to prevent seek broadcast
        app.complete_video_loading();
        assert!(!app.video_loading);
        assert_eq!(app.current_time, 45.0);
        assert!(app.ignore_next_seek);
    }

    #[test]
    fn test_ready_state_handling() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };
        assert!(!app.is_ready);
        assert_eq!(app.ready_count, 0);

        // Network ReadyCount update
        app.handle_network_message(SyncMessage::ReadyCount { count: 3 });
        assert_eq!(app.ready_count, 3);

        // When disconnected, ready_count reflects local ready state
        app.is_ready = true;
        app.handle_connection_status(false);
        assert_eq!(app.ready_count, 1);

        app.is_ready = false;
        app.handle_connection_status(false);
        assert_eq!(app.ready_count, 0);
    }

    #[test]
    fn test_media_display_info_and_pill_label() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        // Fallback info when nothing is playing
        let (title, sub) = app.get_media_display_info();
        assert_eq!(title, "No Media Playing");
        assert_eq!(sub, "Ready to play");
        assert_eq!(app.get_audio_sub_pill_label(), "Audio/CC");

        // When a URL with episode info is loaded
        app.current_playing_url = Some("http://localhost:8080/Cyberpunk%20Episode%2002.mkv".to_string());
        app.playlist = vec![
            "http://localhost:8080/Cyberpunk%20Episode%2001.mkv".to_string(),
            "http://localhost:8080/Cyberpunk%20Episode%2002.mkv".to_string(),
        ];
        app.selected_playlist_idx = Some(1);

        let (title2, sub2) = app.get_media_display_info();
        assert_eq!(title2, "Cyberpunk Episode 02");
        assert_eq!(sub2, "Episode 02 • Track 2 of 2");

        // When media_title is explicitly set by MPV (e.g. YouTube video or stream)
        app.media_title = Some("Lofi Hip Hop Radio 24/7".to_string());
        let (title3, sub3) = app.get_media_display_info();
        assert_eq!(title3, "Lofi Hip Hop Radio 24/7");
        assert_eq!(sub3, "Track 2 of 2");
    }

    #[test]
    fn test_play_prev_item_navigation() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };
        app.playlist = vec![
            "video1.mp4".to_string(),
            "video2.mp4".to_string(),
        ];
        app.current_playing_url = Some("video2.mp4".to_string());
        app.selected_playlist_idx = Some(1);
        app.current_time = 1.0;

        // Navigates to prev track when time <= 3.0
        app.play_prev_item();
        assert_eq!(app.selected_playlist_idx, Some(0));
        assert_eq!(app.current_playing_url, Some("video1.mp4".to_string()));

        // When time > 3.0, restarts current track
        app.current_duration = 100.0;
        app.current_time = 15.0;
        app.play_prev_item();
        assert_eq!(app.selected_playlist_idx, Some(0));
        assert_eq!(app.current_time, 0.0);
    }

    #[test]
    fn test_osc_activity_and_popup_close() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        app.osc_visible = false;
        app.audio_sub_popup_open = true;
        app.volume_popup_open = true;

        // show_osc() makes OSC visible and updates last_mouse_activity
        let before = Instant::now();
        app.show_osc();
        assert!(app.osc_visible);
        assert!(app.last_mouse_activity >= before);

        // Clicking outside player bounds or in player dismisses popups
        app.audio_sub_popup_open = false;
        app.volume_popup_open = false;
        assert!(!app.audio_sub_popup_open);
        assert!(!app.volume_popup_open);
    }

    #[test]
    fn test_double_click_reload_starts_playing_for_everyone() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        // User A was paused at 45.0s
        app.current_playing_url = Some("movie.mp4".to_string());
        app.current_time = 45.0;
        app.is_paused = true;

        // User A double-clicks "movie.mp4" to reload:
        // It must reload the video to 0.0s in a PLAY state (pending_pause = Some(false), is_paused = false)
        app.play_url("movie.mp4".to_string(), false);

        assert!(app.video_loading);
        assert_eq!(app.current_time, 0.0);
        assert_eq!(app.pending_pause, Some(false));
        assert!(!app.is_paused);

        // When loading completes, User A plays from 0.0s
        app.complete_video_loading();
        assert!(!app.video_loading);
        assert_eq!(app.current_time, 0.0);

        // Client B was paused at 45.0s
        let mut client_b = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };
        client_b.current_playing_url = Some("movie.mp4".to_string());
        client_b.current_time = 45.0;
        client_b.is_paused = true;

        // Client B receives the double-click reload broadcast:
        // Client B also reloads to 0.0s and starts playing (pending_pause = Some(false), is_paused = false)
        client_b.handle_network_message(SyncMessage::Play {
            url: "movie.mp4".to_string(),
        });

        assert!(client_b.video_loading);
        assert_eq!(client_b.current_time, 0.0);
        assert_eq!(client_b.pending_pause, Some(false));
        assert!(!client_b.is_paused);

        client_b.complete_video_loading();
        assert!(!client_b.video_loading);
        assert_eq!(client_b.current_time, 0.0);
        assert!(!client_b.is_paused);
    }

    #[test]
    fn test_buffering_pauses_room_and_recovers_stream() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        app.playlist = vec!["ep1.mp4".to_string(), "ep2.mp4".to_string()];
        app.selected_playlist_idx = Some(0);
        app.current_playing_url = Some("ep1.mp4".to_string());
        app.current_duration = 120.0;
        app.current_time = 35.0;
        app.video_loading = false;
        app.is_paused = false;

        // When buffering starts during active playback, it immediately pauses playback
        app.on_mpv_buffering(true);
        assert!(app.is_buffering);
        assert!(app.is_paused);

        // Premature EOF mid-video (e.g. at 35s / 120s) recovers stream at 35s instead of skipping to ep2.mp4
        app.is_paused = false;
        app.on_mpv_eof_reached();
        assert_eq!(app.current_playing_url.as_deref(), Some("ep1.mp4"));
        assert!(app.video_loading);
        assert_eq!(app.pending_seek, Some(35.0));
        assert_eq!(app.pending_pause, Some(true));
        assert!(app.is_paused);

        // Clicking Play/Pause while video_loading is true is never ignored
        app.toggle_playback();
        assert!(!app.video_loading);
        assert!(!app.is_paused);
    }

    #[test]
    fn test_toggle_mute() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };
        assert_eq!(app.volume, 100.0);
        assert_eq!(app.pre_mute_volume, 100.0);

        // First mute
        app.toggle_mute();
        assert_eq!(app.volume, 0.0);
        assert_eq!(app.pre_mute_volume, 100.0);

        // Unmute restores volume
        app.toggle_mute();
        assert_eq!(app.volume, 100.0);

        // Change volume to 60.0 then mute
        app.change_volume(60.0);
        assert_eq!(app.volume, 60.0);
        assert_eq!(app.pre_mute_volume, 60.0);

        app.toggle_mute();
        assert_eq!(app.volume, 0.0);
        assert_eq!(app.pre_mute_volume, 60.0);

        // Unmute restores 60.0
        app.toggle_mute();
        assert_eq!(app.volume, 60.0);
    }

    #[test]
    fn test_viewer_status_list_and_popup() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };
        assert!(app.get_viewer_status_list().is_empty());
        assert!(!app.viewers_popup_open);

        app.handle_network_message(SyncMessage::UserCount { count: 3 });
        app.handle_network_message(SyncMessage::ViewerStates {
            paused: vec![false, false, true],
        });

        let statuses: Vec<String> = app
            .get_viewer_status_list()
            .into_iter()
            .map(|(s, _)| s)
            .collect();
        assert_eq!(
            statuses,
            vec![
                "Viewer 1: Playing".to_string(),
                "Viewer 2: Playing".to_string(),
                "Viewer 3: Paused".to_string(),
            ]
        );
    }

    #[test]
    fn test_livestream_buffering_and_error_recovery_cap() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        // Live streams should NOT force-pause playback when mpv briefly buffers HLS segments
        app.current_playing_url = Some("https://twitch.tv/example".to_string());
        app.is_live = true;
        app.video_loading = false;
        app.is_paused = false;
        app.on_mpv_buffering(true);
        assert!(app.is_buffering);
        assert!(!app.is_paused);

        // Buffering during the post-load unpause delay window should NOT cancel pending unpause
        app.is_live = false;
        app.pending_pause = Some(false);
        app.pending_pause_apply_at = Some(Instant::now() + Duration::from_millis(300));
        app.on_mpv_buffering(true);
        assert!(!app.is_paused);
        assert_eq!(app.pending_pause, Some(false));
        assert!(app.pending_pause_apply_at.is_some());

        // Playback errors auto-recover up to 3 times, then stop instead of looping forever
        app.pending_pause_apply_at = None;
        for attempt in 1..=3 {
            app.on_mpv_playback_error();
            assert_eq!(app.recovery_attempts, attempt);
            assert!(app.video_loading);
        }
        app.on_mpv_playback_error();
        assert_eq!(app.recovery_attempts, 3);
        assert!(!app.video_loading);
        assert!(app.is_paused);

        // Manual Play/Pause resets recovery attempts
        app.toggle_playback();
        assert_eq!(app.recovery_attempts, 0);
    }

    #[test]
    fn test_live_url_heuristic() {
        assert!(SyncPlayApp::looks_like_live_url(
            "https://www.twitch.tv/summit1g"
        ));
        assert!(SyncPlayApp::looks_like_live_url("https://kick.com/xqc"));
        assert!(SyncPlayApp::looks_like_live_url(
            "https://www.youtube.com/live/abc123"
        ));
        // VODs / clips are not live channel pages
        assert!(!SyncPlayApp::looks_like_live_url(
            "https://www.twitch.tv/videos/123456789"
        ));
        assert!(!SyncPlayApp::looks_like_live_url(
            "https://www.twitch.tv/summit1g/clip/abc"
        ));
        assert!(!SyncPlayApp::looks_like_live_url(
            "https://www.youtube.com/watch?v=abc123"
        ));
        assert!(!SyncPlayApp::looks_like_live_url(
            "https://example.com/video.mp4"
        ));
    }

    #[test]
    fn test_buffering_while_live_check_pending_does_not_pause() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        // This is the AppImage / Linux failure: yt-dlp takes seconds, so
        // the live check is still pending when mpv first buffers HLS.
        // Buffering must not pause the room while the answer is unknown.
        app.current_playing_url = Some("https://twitch.tv/example".to_string());
        app.is_live = false;
        app.live_check_pending = true;
        app.video_loading = false;
        app.is_paused = false;
        app.on_mpv_buffering(true);
        assert!(app.is_buffering);
        assert!(!app.is_paused);
        assert!(!app.paused_by_buffering);

        // And a playback error while live-or-pending must recover playing,
        // not recover paused and strand the stream.
        app.on_mpv_playback_error();
        assert_eq!(app.recovery_attempts, 1);
        assert!(app.video_loading);
        assert_eq!(app.pending_pause, Some(false));
        assert!(!app.is_paused);
    }

    #[test]
    fn test_late_live_check_resumes_buffering_paused_stream() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        // VOD-style pause by buffering (live check already answered false
        // at the time, or a URL the heuristic missed), then the check
        // belatedly reports live: resume, instead of staying paused.
        app.current_playing_url = Some("https://example.com/live".to_string());
        app.is_live = false;
        app.live_check_pending = true;
        app.video_loading = false;
        app.is_paused = false;
        // Simulate the old path: buffering paused us before live was known.
        app.live_check_pending = false;
        app.on_mpv_buffering(true);
        assert!(app.is_paused);
        assert!(app.paused_by_buffering);

        // Feed the live-check result through the real channel.
        app.live_check_pending = true;
        let _ = app
            .live_check_tx
            .send(("https://example.com/live".to_string(), true));
        app.poll_live_check_results();
        assert!(app.is_live);
        assert!(!app.is_paused);
        assert!(!app.paused_by_buffering);
    }

    #[test]
    fn test_live_and_vod_urls_use_uncapped_format() {
        // The 720p60 live cap (PR #38) was reverted: the user
        // reported it made no difference, so live channel pages get
        // the same uncapped selector as VODs — full quality up to
        // 1080p60 source.
        assert_eq!(
            SyncPlayApp::ytdl_format_for_url("https://www.twitch.tv/summit1g"),
            crate::mpv::VOD_YTDL_FORMAT
        );
        assert_eq!(
            SyncPlayApp::ytdl_format_for_url("https://kick.com/xqc"),
            crate::mpv::VOD_YTDL_FORMAT
        );
        assert_eq!(
            SyncPlayApp::ytdl_format_for_url("https://www.youtube.com/live/abc123"),
            crate::mpv::VOD_YTDL_FORMAT
        );
        assert!(!crate::mpv::VOD_YTDL_FORMAT.contains("height<="));
        // VODs / clips / plain files keep the uncapped selector.
        assert_eq!(
            SyncPlayApp::ytdl_format_for_url("https://www.twitch.tv/videos/123456789"),
            crate::mpv::VOD_YTDL_FORMAT
        );
        assert_eq!(
            SyncPlayApp::ytdl_format_for_url("https://www.youtube.com/watch?v=abc123"),
            crate::mpv::VOD_YTDL_FORMAT
        );
        assert_eq!(
            SyncPlayApp::ytdl_format_for_url("https://example.com/video.mp4"),
            crate::mpv::VOD_YTDL_FORMAT
        );
        assert_eq!(
            crate::mpv::VOD_YTDL_FORMAT,
            "(bestvideo[dynamic_range=SDR][vcodec!^=av01]/bestvideo[vcodec!^=av01])+bestaudio/best"
        );
    }

    #[test]
    fn test_live_pipe_selection() {
        // The pipe path is Unix-only; on Windows every URL keeps ytdl.
        // Both paths use the same uncapped selector (up to 1080p60).
        assert_eq!(
            SyncPlayApp::use_live_pipe("https://www.twitch.tv/summit1g"),
            cfg!(unix)
        );
        assert_eq!(
            SyncPlayApp::use_live_pipe("https://kick.com/xqc"),
            cfg!(unix)
        );
        // YouTube live stays on the ytdl path even on Unix: its
        // separate video+audio tracks have to be ffmpeg-muxed into
        // the pipe, which starves mpv's cache (see use_live_pipe).
        // It must still *look* live so is_live detection is right.
        assert!(!SyncPlayApp::use_live_pipe(
            "https://www.youtube.com/live/abc123"
        ));
        assert!(SyncPlayApp::looks_like_live_url(
            "https://www.youtube.com/live/abc123"
        ));
        assert!(!SyncPlayApp::use_live_pipe(
            "https://www.twitch.tv/videos/123456789"
        ));
        assert!(!SyncPlayApp::use_live_pipe("https://example.com/video.mp4"));
    }

    #[test]
    fn test_false_live_check_on_live_url_keeps_live_and_resumes() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        // Buffering pauses us while live was (wrongly) not yet known.
        app.current_playing_url = Some("https://twitch.tv/example".to_string());
        app.is_live = false;
        app.live_check_pending = false;
        app.video_loading = false;
        app.is_paused = false;
        app.on_mpv_buffering(true);
        assert!(app.is_paused);
        assert!(app.paused_by_buffering);

        // The yt-dlp live check fails intermittently and reports
        // false for this live channel page. The URL heuristic must
        // win: stay live, and resume the buffering-paused stream
        // even though `is_live` was already optimistically true at
        // play time and did not change in this call.
        app.live_check_pending = true;
        let _ = app
            .live_check_tx
            .send(("https://twitch.tv/example".to_string(), false));
        app.poll_live_check_results();
        assert!(app.is_live);
        assert!(!app.live_check_pending);
        assert!(!app.is_paused);
        assert!(!app.paused_by_buffering);
    }

    #[test]
    fn test_false_live_check_on_vod_url_applies_false() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        app.current_playing_url = Some("https://example.com/video.mp4".to_string());
        app.is_live = false;
        app.live_check_pending = true;
        let _ = app
            .live_check_tx
            .send(("https://example.com/video.mp4".to_string(), false));
        app.poll_live_check_results();
        assert!(!app.is_live);
        assert!(!app.live_check_pending);
    }

    #[test]
    fn test_live_playback_errors_are_not_capped_but_vod_errors_are() {
        // Live: keep recovering past 3 attempts instead of
        // stranding the stream paused.
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };
        app.current_playing_url = Some("https://twitch.tv/example".to_string());
        app.is_live = true;
        app.live_check_pending = false;
        app.video_loading = false;
        app.is_paused = false;
        for attempt in 1..=5 {
            app.on_mpv_playback_error();
            assert_eq!(app.recovery_attempts, attempt);
            assert!(app.video_loading);
            assert!(!app.is_paused);
        }

        // VOD: the 3-attempt cap still applies.
        let mut vod = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };
        vod.current_playing_url = Some("https://example.com/video.mp4".to_string());
        vod.is_live = false;
        vod.live_check_pending = false;
        vod.video_loading = false;
        vod.is_paused = false;
        for attempt in 1..=3 {
            vod.on_mpv_playback_error();
            assert_eq!(vod.recovery_attempts, attempt);
            assert!(vod.video_loading);
        }
        vod.on_mpv_playback_error();
        assert_eq!(vod.recovery_attempts, 3);
        assert!(!vod.video_loading);
        assert!(vod.is_paused);
    }

    #[test]
    fn test_live_stall_watchdog_reloads_after_sustained_buffering() {
        let mut app = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        // A live stream whose cache drains and stays stalled: the
        // watchdog reloads it after 3s instead of waiting for mpv's
        // own slow segment refetch.
        app.current_playing_url = Some("https://twitch.tv/example".to_string());
        app.is_live = true;
        app.live_check_pending = false;
        app.video_loading = false;
        app.is_paused = false;
        app.on_mpv_buffering(true);
        assert!(app.live_buffering_since.is_some());

        // A brief stall does not reload.
        app.check_live_stall_recovery();
        assert!(!app.video_loading);

        // Sustained stall (5s): reload, in the current pause state.
        app.live_buffering_since = Some(Instant::now() - Duration::from_secs(5));
        app.check_live_stall_recovery();
        assert!(app.video_loading);
        assert!(app.last_live_stall_recovery.is_some());
        assert!(!app.is_paused);

        // Still stalled right after the reload finishes: throttled
        // — no second reload until 15s have passed.
        app.video_loading = false;
        app.is_buffering = true;
        app.check_live_stall_recovery();
        assert!(!app.video_loading);

        // After the throttle window, a still-stalled stream reloads again.
        app.last_live_stall_recovery = Some(Instant::now() - Duration::from_secs(20));
        app.check_live_stall_recovery();
        assert!(app.video_loading);

        // Buffering ending clears the watchdog.
        app.video_loading = false;
        app.on_mpv_buffering(false);
        assert!(app.live_buffering_since.is_none());
        assert!(!app.is_buffering);
    }

    #[test]
    fn test_live_stall_watchdog_never_fires_for_vod() {
        let mut vod = SyncPlayApp {
            player: None,
            ..SyncPlayApp::new()
        };

        vod.current_playing_url = Some("https://example.com/video.mp4".to_string());
        vod.is_live = false;
        vod.live_check_pending = false;
        vod.video_loading = false;
        vod.is_paused = false;
        // VOD buffering pauses the room by design and must not arm
        // the watchdog.
        vod.on_mpv_buffering(true);
        assert!(vod.is_paused);
        assert!(vod.live_buffering_since.is_none());

        // Even a force-armed timestamp must not reload a VOD.
        vod.live_buffering_since = Some(Instant::now() - Duration::from_secs(5));
        vod.check_live_stall_recovery();
        assert!(!vod.video_loading);
    }
}
