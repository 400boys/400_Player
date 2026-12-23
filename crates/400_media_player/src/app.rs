//! The application object: owns the engine, the settings and every piece of interface state, and
//! drives one frame (`logic` → `ui`) at a time.

use std::sync::Arc;
use std::time::Duration;

use eframe::egui_wgpu;
use egui::{Context, TextureHandle};
use media_player_400_core::playlist::Playlist;
use media_player_400_core::settings::{History, Settings};
use media_player_400_core::types::MediaInfo;
use media_player_400_engine::{OutputDeviceInfo, PlayState, Player, RgbaImage, Snapshot, SpectrumView, StreamSelection, Thumbnail, VideoFrame};

use crate::actions::Action;
use crate::cli::Cli;
use crate::control::engine_config;
use crate::desktop::{self, Track};
use crate::files::Dialogs;
use crate::i18n;
use crate::state::{AbLoop, ExternalSub, MenuState, Osd, SeekDrag, SubSource, Toast, Windows};
use crate::theme::{self, Palette};
use crate::video::{VideoGpu, ViewState, gpu::supports_16bit};

/// Maximum number of library preview thumbnails cached in VRAM at once.
const MAX_LIBRARY_THUMBS: usize = 128;

/// True LRU cache of library preview thumbnails uploaded as GPU textures.
#[derive(Default)]
pub struct LibraryThumbCache {
    items: std::collections::HashMap<String, (TextureHandle, u64)>,
    access_seq: u64,
    tex_seq: u64,
}

impl LibraryThumbCache {
    pub fn get(&mut self, key: &str) -> Option<&TextureHandle> {
        let entry = self.items.get_mut(key)?;
        self.access_seq = self.access_seq.wrapping_add(1);
        entry.1 = self.access_seq;
        Some(&entry.0)
    }

    pub fn insert(&mut self, ctx: &Context, key: String, img: &RgbaImage) {
        self.insert_with_capacity(ctx, key, img, MAX_LIBRARY_THUMBS);
    }

    fn insert_with_capacity(&mut self, ctx: &Context, key: String, img: &RgbaImage, capacity: usize) {
        if capacity > 0
            && self.items.len() >= capacity
            && !self.items.contains_key(&key)
            && let Some(oldest_key) = self.items.iter().min_by_key(|(_, (_, seq))| *seq).map(|(k, _)| k.clone())
        {
            self.items.remove(&oldest_key);
        }
        self.tex_seq = self.tex_seq.wrapping_add(1);
        self.access_seq = self.access_seq.wrapping_add(1);
        let color_image = egui::ColorImage::from_rgba_unmultiplied([img.width as usize, img.height as usize], &img.data);
        let tex = ctx.load_texture(format!("lib-thumb-{}", self.tex_seq), color_image, egui::TextureOptions::LINEAR);
        self.items.insert(key, (tex, self.access_seq));
    }
}

/// What the GPU is, for the "about" page and the statistics.
#[derive(Clone, Debug, Default)]
pub struct GpuInfo {
    pub adapter: String,
    pub backend: String,
    pub driver: String,
    pub software: bool,
    pub supports_16bit: bool,
}

/// Preview pictures of the seek bar, uploaded once as textures.
#[derive(Default)]
pub struct ThumbCache {
    items: Vec<(u64, TextureHandle)>,
}

impl ThumbCache {
    const CAPACITY: usize = 24;

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn texture(&mut self, ctx: &Context, t: &Thumbnail) -> egui::TextureId {
        if let Some(pos) = self.items.iter().position(|(id, _)| *id == t.id) {
            // Most recently used last.
            let item = self.items.remove(pos);
            let id = item.1.id();
            self.items.push(item);
            return id;
        }
        let img = egui::ColorImage::from_rgba_unmultiplied([t.image.width as usize, t.image.height as usize], &t.image.data);
        let handle = ctx.load_texture(format!("thumb-{}", t.id), img, egui::TextureOptions::LINEAR);
        let id = handle.id();
        self.items.push((t.id, handle));
        if self.items.len() > Self::CAPACITY {
            // Dropping the entry frees its GPU texture.
            drop(self.items.remove(0));
        }
        id
    }
}

/// Bitmap subtitle regions (PGS, VobSub, DVB), uploaded once as GPU textures.
#[derive(Default)]
pub struct SubBitmapCache {
    items: Vec<(u64, TextureHandle)>,
}

impl SubBitmapCache {
    const CAPACITY: usize = 16;

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn texture(&mut self, ctx: &Context, bm: &media_player_400_core::subtitle::BitmapRect) -> egui::TextureId {
        if let Some(pos) = self.items.iter().position(|(id, _)| *id == bm.id) {
            let item = self.items.remove(pos);
            let id = item.1.id();
            self.items.push(item);
            return id;
        }
        let img = egui::ColorImage::from_rgba_unmultiplied([bm.w as usize, bm.h as usize], &bm.rgba);
        let handle = ctx.load_texture(format!("sub-bm-{}", bm.id), img, egui::TextureOptions::LINEAR);
        let id = handle.id();
        self.items.push((bm.id, handle));
        if self.items.len() > Self::CAPACITY {
            drop(self.items.remove(0));
        }
        id
    }
}

/// What the announced track was built from, to notice when it must be built again.
#[derive(Default)]
pub struct TrackKey {
    pub source: Option<String>,
    pub media: Option<usize>,
    pub cover: Option<usize>,
}

/// Result of extracting a media preview in the background.
#[derive(Debug)]
pub struct ThumbResult {
    pub source: String,
    pub image: Option<RgbaImage>,
    pub duration: f64,
    pub title: Option<String>,
    pub generation: u64,
}

/// The player.
pub struct MediaPlayer400App {
    pub ctx: Context,
    pub player: Player,
    pub settings: Settings,
    pub settings_dirty_since: Option<f64>,
    /// Do not read or write anything in the user's profile (screenshots, demos, tests).
    pub ephemeral: bool,
    /// Never open a sound card (CI, containers).
    pub virtual_audio: bool,
    pub awake: crate::power::Awake,
    /// The player on the desktop's bus (media keys, `playerctl`, one window), when it is there.
    pub desktop: Option<desktop::Service>,
    /// What the desktop is told is playing.
    pub track: Arc<Track>,
    pub track_key: TrackKey,
    pub track_counter: u64,
    pub history: History,
    pub history_dirty: bool,
    pub history_saved_at: f64,
    pub playlist: Playlist,
    pub pal: Palette,
    pub gpu: GpuInfo,
    pub render_state: Option<egui_wgpu::RenderState>,

    // --- the media ------------------------------------------------------------------------------
    /// What the user asked to play (path or URL).
    pub source: Option<String>,
    pub media: Option<Arc<MediaInfo>>,
    pub snap: Snapshot,
    /// The picture on screen.
    pub frame: Option<Arc<VideoFrame>>,
    pub cover: Option<TextureHandle>,
    /// The cover as it came from the file (the desktop shows it too).
    pub cover_image: Option<Arc<RgbaImage>>,
    pub view: ViewState,
    pub selection: StreamSelection,
    pub sub_source: SubSource,
    pub ext_sub: Option<ExternalSub>,
    pub sub_delay: f64,
    pub audio_delay: f64,
    pub ab: AbLoop,
    pub ab_cooldown_until: f64,
    pub failures: u32,
    pub last_error: Option<String>,
    pub opening_since: Option<f64>,
    pub pending_start: Option<f64>,
    pub ended_handled: bool,
    pub progress_saved_at: f64,
    pub spectrum: SpectrumView,
    pub spectrum_on: bool,
    /// Seconds between the moment a frame is picked and the moment it reaches the screen.
    pub lookahead: f64,

    // --- the interface --------------------------------------------------------------------------
    pub activity_at: f64,
    pub windows: Windows,
    pub menu: Option<MenuState>,
    pub osd: Option<Osd>,
    pub toasts: Vec<Toast>,
    pub toast_seq: u64,
    pub seek_drag: Option<SeekDrag>,
    pub thumbs: ThumbCache,
    pub sub_bitmaps: SubBitmapCache,
    pub fullscreen: bool,
    pub always_on_top: bool,
    pub window_title: String,
    pub dialogs: Dialogs,
    pub devices: Vec<OutputDeviceInfo>,
    pub scroll_acc: f32,
    pub drop_hover: bool,
    pub boot_paused: bool,
    pub quitting: bool,
    pub automation: Option<crate::automation::Automation>,
    /// Area of the dock on the last frame (subtitles and toasts keep clear of it).
    pub dock_rect: Option<egui::Rect>,
    pub stage_rect: egui::Rect,
    pub playlist_scroll_to_current: bool,
    /// Index of the playlist row being dragged to a new place.
    pub playlist_drag: Option<usize>,
    pub playlist_filter: String,
    /// A click that only closed a menu: nothing underneath may react to it.
    pub swallow_click: bool,
    pub palette_cache: Vec<crate::ui::palette::Entry>,
    pub advanced_tab: crate::ui::advanced::AdvancedTab,
    pub advanced_search: String,
    pub advanced_favorites: std::collections::HashSet<String>,
    pub folder_entries: Vec<media_player_400_core::settings::HistoryEntry>,
    pub current_folder: Option<std::path::PathBuf>,
    pub library_thumbnails: LibraryThumbCache,
    pub thumb_tx: std::sync::mpsc::Sender<ThumbResult>,
    pub thumb_rx: std::sync::mpsc::Receiver<ThumbResult>,
    pub thumb_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub thumb_stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl MediaPlayer400App {
    pub fn new(cc: &eframe::CreationContext<'_>, cli: &Cli, settings: Settings, ephemeral: bool, mut desktop: Option<desktop::Service>) -> Self {
        let ctx = cc.egui_ctx.clone();
        crate::fonts::install(&ctx);
        i18n::set_language(settings.language);
        let system_dark = ctx.system_theme().is_none_or(|t| t == egui::Theme::Dark);
        let pal = Palette::new(settings.theme, settings.accent, system_dark);
        theme::apply(&ctx, &pal, settings.ui_scale);

        // The renderer's pipelines live in egui's callback resources.
        let mut gpu = GpuInfo::default();
        let render_state = cc.wgpu_render_state.clone();
        if let Some(rs) = &render_state {
            let info = rs.adapter.get_info();
            gpu = GpuInfo {
                adapter: info.name.clone(),
                backend: format!("{:?}", info.backend),
                driver: [info.driver.as_str(), info.driver_info.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" "),
                software: info.device_type == eframe::wgpu::DeviceType::Cpu,
                supports_16bit: supports_16bit(rs.device.features()),
            };
            rs.renderer.write().callback_resources.insert(VideoGpu::new(&rs.device, rs.target_format));
            tracing::info!("GPU: {} ({}), 16-bit textures: {}", gpu.adapter, gpu.backend, gpu.supports_16bit);
        } else {
            tracing::error!("no wgpu render state: video cannot be displayed");
        }

        let waker_ctx = ctx.clone();
        let waker: Arc<dyn Fn() + Send + Sync> = Arc::new(move || waker_ctx.request_repaint());
        let cfg = engine_config(&settings, gpu.supports_16bit, cli.virtual_audio);
        if let Some(d) = desktop.as_mut() {
            d.set_waker(waker.clone());
        }
        let player = Player::new(cfg, Some(waker));
        player.set_volume(settings.volume);
        player.set_muted(settings.muted);
        player.set_equalizer(&settings.eq);
        player.set_night_mode(settings.night_mode);
        player.set_deinterlace(settings.deinterlace);

        let history = if ephemeral { History::default() } else { History::load() };
        let mut playlist = Playlist::new();
        playlist.set_repeat(settings.repeat);
        playlist.set_shuffle(settings.shuffle);

        let (thumb_tx, thumb_rx) = std::sync::mpsc::channel();
        let thumb_gen = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let thumb_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let advanced_favorites = settings.favorites.iter().cloned().collect();

        let mut app = Self {
            dialogs: Dialogs::new(ctx.clone()),
            ctx,
            player,
            settings,
            settings_dirty_since: None,
            ephemeral,
            virtual_audio: cli.virtual_audio,
            awake: crate::power::Awake::default(),
            desktop,
            track: Arc::new(Track::default()),
            track_key: TrackKey::default(),
            track_counter: 0,
            history,
            history_dirty: false,
            history_saved_at: 0.0,
            playlist,
            pal,
            gpu,
            render_state,
            source: None,
            media: None,
            snap: Snapshot::default(),
            frame: None,
            cover: None,
            cover_image: None,
            view: ViewState::default(),
            selection: StreamSelection::default(),
            sub_source: SubSource::Off,
            ext_sub: None,
            sub_delay: 0.0,
            audio_delay: 0.0,
            ab: AbLoop::Off,
            ab_cooldown_until: 0.0,
            failures: 0,
            last_error: None,
            opening_since: None,
            pending_start: None,
            ended_handled: false,
            progress_saved_at: 0.0,
            spectrum: SpectrumView::default(),
            spectrum_on: false,
            lookahead: 1.0 / 60.0,
            activity_at: 0.0,
            windows: Windows::default(),
            menu: None,
            osd: None,
            toasts: Vec::new(),
            toast_seq: 0,
            seek_drag: None,
            thumbs: ThumbCache::default(),
            sub_bitmaps: SubBitmapCache::default(),
            fullscreen: false,
            always_on_top: false,
            window_title: String::new(),
            devices: Vec::new(),
            scroll_acc: 0.0,
            drop_hover: false,
            boot_paused: cli.paused,
            quitting: false,
            automation: None,
            dock_rect: None,
            stage_rect: egui::Rect::ZERO,
            playlist_scroll_to_current: false,
            playlist_drag: None,
            playlist_filter: String::new(),
            swallow_click: false,
            palette_cache: Vec::new(),
            advanced_tab: crate::ui::advanced::AdvancedTab::Home,
            advanced_search: String::new(),
            advanced_favorites,
            folder_entries: Vec::new(),
            current_folder: None,
            library_thumbnails: LibraryThumbCache::default(),
            thumb_tx,
            thumb_rx,
            thumb_gen,
            thumb_stop,
        };

        if let Some(path) = &cli.automation {
            match crate::automation::Automation::load(path) {
                Ok(a) => app.automation = Some(a),
                Err(e) => tracing::error!("cannot load the automation script: {e}"),
            }
        }
        app.apply_cli(cli, false);
        if app.settings.advanced_mode
            && app.source.is_none()
            && cli.inputs.is_empty()
            && let Some(last_dir) = app.settings.last_dir.clone()
        {
            app.dialogs.scan_startup_folder(std::path::PathBuf::from(last_dir));
        }
        app.update_title();
        app
    }

    /// Everything that happens before the interface is drawn, once per frame.
    fn frame_logic(&mut self, ctx: &Context) {
        let now = ctx.input(|i| i.time);
        self.fullscreen = ctx.input(|i| i.viewport().fullscreen).unwrap_or(self.fullscreen);
        self.track_window(ctx);
        self.pump();
        self.handle_answers();
        self.poll_thumbnails(ctx);
        self.expire_messages(now);
        if let Some(mut a) = self.automation.take() {
            a.step(ctx, self, now);
            self.automation = Some(a);
        }
        self.schedule_repaint(ctx, now);
    }

    /// Remembers the window geometry (written to disk at exit).
    fn track_window(&mut self, ctx: &Context) {
        let (inner, outer, maximized, fullscreen, minimized) = ctx.input(|i| {
            let v = i.viewport();
            (v.inner_rect, v.outer_rect, v.maximized.unwrap_or(false), v.fullscreen.unwrap_or(false), v.minimized.unwrap_or(false))
        });
        if minimized {
            return;
        }
        let prev = self.settings.window.clone();
        let w = &mut self.settings.window;
        w.maximized = maximized;
        if !maximized && !fullscreen {
            if let Some(r) = inner
                && r.width() >= 480.0
                && r.height() >= 320.0
            {
                w.width = r.width();
                w.height = r.height();
            }
            if let Some(r) = outer
                && r.min.x.is_finite()
                && r.min.y.is_finite()
                && (-16384.0..=16384.0).contains(&r.min.x)
                && (-16384.0..=16384.0).contains(&r.min.y)
            {
                w.x = Some(r.min.x);
                w.y = Some(r.min.y);
            }
        }
        if *w != prev {
            self.touch_settings();
        }
    }

    fn expire_messages(&mut self, now: f64) {
        self.toasts.retain(|t| now - t.born < t.ttl);
        if let Some(o) = &self.osd
            && now - o.born > crate::ui::osd::OSD_LIFETIME
        {
            self.osd = None;
        }
    }

    /// Pulls generated folder thumbnails and metadata from the background worker.
    pub fn poll_thumbnails(&mut self, ctx: &Context) {
        let current_gen = self.thumb_gen.load(std::sync::atomic::Ordering::SeqCst);
        let mut repainted = false;
        while let Ok(res) = self.thumb_rx.try_recv() {
            if res.generation != current_gen {
                continue;
            }
            if let Some(img) = res.image {
                self.library_thumbnails.insert(ctx, res.source.clone(), &img);
            }
            for entry in &mut self.folder_entries {
                if entry.source == res.source {
                    if entry.duration <= 0.0 && res.duration > 0.0 {
                        entry.duration = res.duration;
                    }
                    if entry.title.is_none() && res.title.is_some() {
                        entry.title = res.title.clone();
                    }
                }
            }
            repainted = true;
        }
        if repainted {
            ctx.request_repaint();
        }
    }

    /// Asks egui for the next frame only when something will have changed by then.
    fn schedule_repaint(&mut self, ctx: &Context, now: f64) {
        let mut next: Option<f64> = None;
        let mut want = |secs: f64| {
            next = Some(next.map_or(secs, |n: f64| n.min(secs)));
        };
        match self.snap.state {
            PlayState::Playing => {
                let has_picture = self.media.as_ref().is_some_and(|m| m.has_video());
                if has_picture {
                    match self.player.next_frame_in() {
                        // Wake up just before the frame is due, so it can go out with the next refresh.
                        Some(dt) => want((dt - self.lookahead).max(0.001)),
                        None => want(0.008),
                    }
                    // The clock and the seek bar move continuously.
                    want(1.0 / 30.0);
                } else {
                    want(1.0 / 60.0);
                }
            }
            PlayState::Opening | PlayState::Buffering => want(1.0 / 30.0),
            _ => {}
        }
        // Controls fading out.
        let idle_for = now - self.activity_at;
        let timeout = f64::from(self.settings.controls_timeout);
        if self.snap.state == PlayState::Playing && idle_for < timeout + 0.6 {
            want(0.05);
        }
        if let Some(o) = &self.osd {
            want((crate::ui::osd::OSD_LIFETIME - (now - o.born)).clamp(0.016, 0.05));
        }
        if let Some(t) = self.toasts.iter().map(|t| t.ttl - (now - t.born)).fold(None, |m: Option<f64>, v| Some(m.map_or(v, |x| x.min(v)))) {
            want(t.clamp(0.016, 0.1));
        }
        if let Some(secs) = next {
            ctx.request_repaint_after(Duration::from_secs_f64(secs.clamp(0.001, 0.5)));
        }
    }

    /// Final housekeeping: remember where we stopped, write settings and history.
    fn shutdown(&mut self) {
        // Leave the bus first: a launch from now on starts a window of its own instead of handing
        // its files to one that is closing.
        self.desktop = None;
        self.thumb_stop.store(true, std::sync::atomic::Ordering::Release);
        self.record_history(false);
        self.save_history_now();
        self.settings.volume = self.settings.volume.clamp(0.0, 2.0);
        self.save_settings_now();
        self.player.stop();
    }

    /// The command a menu or button asked for, applied after the frame's drawing is done.
    pub fn dispatch(&mut self, actions: Vec<Action>) {
        for a in actions {
            self.run(a);
        }
    }
}

impl eframe::App for MediaPlayer400App {
    fn logic(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.frame_logic(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.pal.video_bg.to_normalized_gamma_f32()
    }

    fn raw_input_hook(&mut self, ctx: &Context, raw: &mut egui::RawInput) {
        if let Some(mut a) = self.automation.take() {
            a.inject(ctx, raw);
            self.automation = Some(a);
        }
    }

    fn on_exit(&mut self) {
        self.quitting = true;
        self.shutdown();
    }
}

impl Drop for MediaPlayer400App {
    fn drop(&mut self) {
        if !self.quitting {
            self.quitting = true;
            self.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_thumb_cache_evicts_least_recently_used() {
        let ctx = Context::default();
        let img = RgbaImage { width: 2, height: 2, data: vec![255; 16] };
        let mut cache = LibraryThumbCache::default();
        cache.insert_with_capacity(&ctx, "a".into(), &img, 2);
        cache.insert_with_capacity(&ctx, "b".into(), &img, 2);
        // Touch "a" so "b" becomes the least recently used.
        assert!(cache.get("a").is_some());
        cache.insert_with_capacity(&ctx, "c".into(), &img, 2);
        assert!(cache.get("a").is_some(), "recently accessed entry stays");
        assert!(cache.get("c").is_some(), "newly inserted entry stays");
        assert!(cache.get("b").is_none(), "least recently used entry is evicted");
    }
}
