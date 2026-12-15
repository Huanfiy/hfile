use super::background;
use crate::fs_ops::{
    format_duration, format_mtime, format_size, open_with_default_app, FileMeta, MediaKind,
};
use crate::ui::{rgba_to_texture, AppState};
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use image::{ImageDecoder, ImageReader};
use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub struct QuickLook {
    pub root: gtk4::Box,
    title_label: gtk4::Label,
    meta_label: gtk4::Label,
    index_label: gtk4::Label,
    zoom_label: gtk4::Label,
    stage_stack: gtk4::Stack,
    image_scroll: gtk4::ScrolledWindow,
    image_picture: gtk4::Picture,
    video_box: gtk4::Box,
    video_picture: gtk4::Picture,
    video_scale: gtk4::Scale,
    video_time_label: gtk4::Label,
    video_play_btn: gtk4::Button,
    video_mute_btn: gtk4::Button,
    text_view: gtk4::TextView,
    info_icon: gtk4::Image,
    info_title: gtk4::Label,
    info_details: gtk4::Label,
    prev_btn: gtk4::Button,
    next_btn: gtk4::Button,
    state: Rc<AppState>,
    items: RefCell<Vec<FileMeta>>,
    current_idx: Cell<usize>,
    zoom: Cell<f64>,
    img_natural_size: Cell<(i32, i32)>,
    load_gen: Arc<AtomicU64>,
    active_media: RefCell<Option<gtk4::MediaFile>>,
    video_timer: RefCell<Option<glib::SourceId>>,
    updating_scale: Cell<bool>,
    on_close_focus: RefCell<Option<Box<dyn Fn()>>>,
}

impl QuickLook {
    pub fn new(state: Rc<AppState>) -> Rc<Self> {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.add_css_class("quicklook-backdrop");
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.set_visible(false);

        // Top HUD bar
        let hud = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        hud.add_css_class("quicklook-hud");

        let title_label = gtk4::Label::new(None);
        title_label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        title_label.set_xalign(0.0);
        title_label.add_css_class("list-name");
        title_label.set_hexpand(true);

        let meta_label = gtk4::Label::new(None);
        meta_label.add_css_class("status-text");

        let zoom_label = gtk4::Label::new(None);
        zoom_label.add_css_class("kind-badge");
        zoom_label.set_visible(false);

        let index_label = gtk4::Label::new(None);
        index_label.add_css_class("status-text");

        let open_btn = gtk4::Button::with_label("默认打开");
        open_btn.add_css_class("glass-btn");

        let close_btn = gtk4::Button::from_icon_name("window-close-symbolic");
        close_btn.add_css_class("glass-btn");
        close_btn.set_tooltip_text(Some("关闭预览 (Space / Esc)"));

        hud.append(&title_label);
        hud.append(&meta_label);
        hud.append(&zoom_label);
        hud.append(&index_label);
        hud.append(&open_btn);
        hud.append(&close_btn);

        // Center overlay with nav arrows
        let center_overlay = gtk4::Overlay::new();
        center_overlay.set_hexpand(true);
        center_overlay.set_vexpand(true);
        center_overlay.set_margin_start(18);
        center_overlay.set_margin_end(18);
        center_overlay.set_margin_bottom(18);

        let stage_stack = gtk4::Stack::new();
        stage_stack.set_hexpand(true);
        stage_stack.set_vexpand(true);
        stage_stack.set_hhomogeneous(false);
        stage_stack.set_vhomogeneous(false);

        // 1) Image view
        let image_picture = gtk4::Picture::new();
        image_picture.set_can_shrink(true);
        image_picture.set_content_fit(gtk4::ContentFit::Contain);
        image_picture.set_halign(gtk4::Align::Center);
        image_picture.set_valign(gtk4::Align::Center);
        image_picture.set_hexpand(true);
        image_picture.set_vexpand(true);

        let image_scroll = gtk4::ScrolledWindow::new();
        image_scroll.add_css_class("quicklook-stage");
        image_scroll.set_hexpand(true);
        image_scroll.set_vexpand(true);
        image_scroll.set_child(Some(&image_picture));
        stage_stack.add_named(&image_scroll, Some("image"));

        // 2) Video light preview view (muted auto-loop + lightweight scrub bar)
        let video_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        video_box.add_css_class("quicklook-stage");
        video_box.set_hexpand(true);
        video_box.set_vexpand(true);

        let video_picture = gtk4::Picture::new();
        video_picture.set_can_shrink(true);
        video_picture.set_content_fit(gtk4::ContentFit::Contain);
        video_picture.set_hexpand(true);
        video_picture.set_vexpand(true);

        let video_controls = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        video_controls.set_margin_start(10);
        video_controls.set_margin_end(10);
        video_controls.set_margin_bottom(6);

        let video_play_btn = gtk4::Button::from_icon_name("media-playback-pause-symbolic");
        video_play_btn.add_css_class("glass-btn");
        video_play_btn.set_tooltip_text(Some("播放 / 暂停"));

        let video_mute_btn = gtk4::Button::from_icon_name("audio-volume-muted-symbolic");
        video_mute_btn.add_css_class("glass-btn");
        video_mute_btn.set_tooltip_text(Some("静音 / 取消静音（默认静音速览）"));

        let video_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 0.0, 1.0, 0.005);
        video_scale.add_css_class("glass-scale");
        video_scale.set_draw_value(false);
        video_scale.set_hexpand(true);

        let video_time_label = gtk4::Label::new(Some("00:00 / 00:00"));
        video_time_label.add_css_class("list-col");

        video_controls.append(&video_play_btn);
        video_controls.append(&video_mute_btn);
        video_controls.append(&video_scale);
        video_controls.append(&video_time_label);

        video_box.append(&video_picture);
        video_box.append(&video_controls);
        stage_stack.add_named(&video_box, Some("video"));

        // 3) Text/code preview
        let text_view = gtk4::TextView::new();
        text_view.set_editable(false);
        text_view.set_monospace(true);
        text_view.set_wrap_mode(gtk4::WrapMode::WordChar);
        text_view.set_left_margin(16);
        text_view.set_right_margin(16);
        text_view.set_top_margin(14);
        text_view.set_bottom_margin(14);
        let text_scroll = gtk4::ScrolledWindow::new();
        text_scroll.add_css_class("quicklook-stage");
        text_scroll.set_hexpand(true);
        text_scroll.set_vexpand(true);
        text_scroll.set_child(Some(&text_view));
        stage_stack.add_named(&text_scroll, Some("text"));

        // 4) Generic file info card
        let info_box = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        info_box.add_css_class("quicklook-stage");
        info_box.set_halign(gtk4::Align::Center);
        info_box.set_valign(gtk4::Align::Center);
        info_box.set_margin_top(24);
        info_box.set_margin_bottom(24);
        info_box.set_size_request(380, 240);

        let info_icon = gtk4::Image::new();
        info_icon.set_pixel_size(72);
        info_icon.set_margin_top(24);
        let info_title = gtk4::Label::new(None);
        info_title.add_css_class("empty-state-title");
        info_title.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        info_title.set_max_width_chars(42);
        let info_details = gtk4::Label::new(None);
        info_details.add_css_class("empty-state-sub");
        info_details.set_justify(gtk4::Justification::Center);
        info_details.set_margin_bottom(20);

        info_box.append(&info_icon);
        info_box.append(&info_title);
        info_box.append(&info_details);
        stage_stack.add_named(&info_box, Some("info"));

        center_overlay.set_child(Some(&stage_stack));

        let prev_btn = gtk4::Button::from_icon_name("go-previous-symbolic");
        prev_btn.add_css_class("quicklook-nav-btn");
        prev_btn.set_halign(gtk4::Align::Start);
        prev_btn.set_valign(gtk4::Align::Center);
        prev_btn.set_tooltip_text(Some("上一个 (←)"));
        center_overlay.add_overlay(&prev_btn);

        let next_btn = gtk4::Button::from_icon_name("go-next-symbolic");
        next_btn.add_css_class("quicklook-nav-btn");
        next_btn.set_halign(gtk4::Align::End);
        next_btn.set_valign(gtk4::Align::Center);
        next_btn.set_tooltip_text(Some("下一个 (→)"));
        center_overlay.add_overlay(&next_btn);

        root.append(&hud);
        root.append(&center_overlay);

        let ql = Rc::new(Self {
            root,
            title_label,
            meta_label,
            index_label,
            zoom_label,
            stage_stack,
            image_scroll,
            image_picture,
            video_box,
            video_picture,
            video_scale,
            video_time_label,
            video_play_btn,
            video_mute_btn,
            text_view,
            info_icon,
            info_title,
            info_details,
            prev_btn,
            next_btn,
            state,
            items: RefCell::new(Vec::new()),
            current_idx: Cell::new(0),
            zoom: Cell::new(1.0),
            img_natural_size: Cell::new((0, 0)),
            load_gen: Arc::new(AtomicU64::new(1)),
            active_media: RefCell::new(None),
            video_timer: RefCell::new(None),
            updating_scale: Cell::new(false),
            on_close_focus: RefCell::new(None),
        });

        // Wire buttons
        {
            let ql_ref = Rc::clone(&ql);
            close_btn.connect_clicked(move |_| ql_ref.close());
        }
        {
            let ql_ref = Rc::clone(&ql);
            open_btn.connect_clicked(move |_| {
                if let Some(meta) = ql_ref.current_meta() {
                    let _ = open_with_default_app(&meta.path);
                }
            });
        }
        {
            let ql_ref = Rc::clone(&ql);
            ql.prev_btn.connect_clicked(move |_| ql_ref.step(-1));
        }
        {
            let ql_ref = Rc::clone(&ql);
            ql.next_btn.connect_clicked(move |_| ql_ref.step(1));
        }
        {
            let ql_ref = Rc::clone(&ql);
            ql.video_play_btn
                .connect_clicked(move |_| ql_ref.toggle_video_play());
        }
        {
            let ql_ref = Rc::clone(&ql);
            ql.video_mute_btn
                .connect_clicked(move |_| ql_ref.toggle_video_mute());
        }
        {
            let ql_ref = Rc::clone(&ql);
            ql.video_scale.connect_value_changed(move |scale| {
                if ql_ref.updating_scale.get() {
                    return;
                }
                if let Some(media) = ql_ref.active_media.borrow().as_ref() {
                    let dur = media.duration();
                    if dur > 0 {
                        let target = ((dur as f64) * scale.value()) as i64;
                        media.seek(target);
                    }
                }
            });
        }

        // Scroll wheel zoom on image preview
        {
            let ql_ref = Rc::clone(&ql);
            let scroll_ctrl =
                gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::VERTICAL);
            scroll_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
            scroll_ctrl.connect_scroll(move |_, _dx, dy| {
                if ql_ref.stage_stack.visible_child_name().as_deref() != Some("image") {
                    return glib::Propagation::Proceed;
                }
                ql_ref.adjust_zoom(if dy < 0.0 { 1.18 } else { 1.0 / 1.18 });
                glib::Propagation::Stop
            });
            ql.image_scroll.add_controller(scroll_ctrl);
        }

        // Double click stage to open with default app
        {
            let ql_ref = Rc::clone(&ql);
            let click = gtk4::GestureClick::new();
            click.connect_pressed(move |_, n_press, _, _| {
                if n_press == 2 {
                    if let Some(meta) = ql_ref.current_meta() {
                        let _ = open_with_default_app(&meta.path);
                    }
                }
            });
            ql.video_box.add_controller(click);
        }

        ql
    }

    pub fn set_on_close_focus<F: Fn() + 'static>(&self, cb: F) {
        self.on_close_focus.replace(Some(Box::new(cb)));
    }

    pub fn is_open(&self) -> bool {
        self.root.is_visible()
    }

    pub fn open(self: &Rc<Self>, items: Vec<FileMeta>, start_idx: usize) {
        if items.is_empty() {
            return;
        }
        let idx = start_idx.min(items.len() - 1);
        self.items.replace(items);
        self.current_idx.set(idx);
        self.root.set_visible(true);
        self.root.set_focusable(true);
        self.root.grab_focus();
        self.show_current();
    }

    pub fn close(&self) {
        if !self.root.is_visible() {
            return;
        }
        self.stop_video();
        self.load_gen.fetch_add(1, Ordering::SeqCst);
        self.image_picture.set_paintable(gdk::Paintable::NONE);
        self.items.borrow_mut().clear();
        self.root.set_visible(false);
        if let Some(cb) = self.on_close_focus.borrow().as_ref() {
            cb();
        }
    }

    pub fn step(self: &Rc<Self>, delta: isize) {
        let len = self.items.borrow().len();
        if len == 0 {
            return;
        }
        let cur = self.current_idx.get() as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.current_idx.set(next);
        self.show_current();
    }

    pub fn zoom_in(&self) {
        self.adjust_zoom(1.25);
    }

    pub fn zoom_out(&self) {
        self.adjust_zoom(1.0 / 1.25);
    }

    pub fn zoom_reset(&self) {
        self.zoom.set(1.0);
        self.apply_image_zoom();
    }

    pub fn toggle_video_play(&self) {
        if let Some(media) = self.active_media.borrow().as_ref() {
            let playing = media.is_playing();
            media.set_playing(!playing);
            self.video_play_btn.set_icon_name(if !playing {
                "media-playback-pause-symbolic"
            } else {
                "media-playback-start-symbolic"
            });
        }
    }

    pub fn toggle_video_mute(&self) {
        if let Some(media) = self.active_media.borrow().as_ref() {
            let muted = media.is_muted();
            media.set_muted(!muted);
            self.video_mute_btn.set_icon_name(if !muted {
                "audio-volume-muted-symbolic"
            } else {
                "audio-volume-high-symbolic"
            });
        }
    }

    fn current_meta(&self) -> Option<FileMeta> {
        self.items.borrow().get(self.current_idx.get()).cloned()
    }

    fn stop_video(&self) {
        if let Some(src_id) = self.video_timer.borrow_mut().take() {
            src_id.remove();
        }
        if let Some(media) = self.active_media.borrow_mut().take() {
            media.set_playing(false);
            media.clear();
        }
        self.video_picture.set_paintable(gdk::Paintable::NONE);
    }

    fn adjust_zoom(&self, factor: f64) {
        if self.stage_stack.visible_child_name().as_deref() != Some("image") {
            return;
        }
        let next = (self.zoom.get() * factor).clamp(0.25, 6.0);
        self.zoom.set(next);
        self.apply_image_zoom();
    }

    fn apply_image_zoom(&self) {
        let z = self.zoom.get();
        let (nw, nh) = self.img_natural_size.get();
        self.image_picture.set_can_shrink(true);
        if (z - 1.0).abs() < 0.02 || nw <= 0 || nh <= 0 {
            self.image_scroll
                .set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Never);
            self.image_picture.set_size_request(-1, -1);
            self.zoom_label.set_label("适应");
        } else {
            self.image_scroll
                .set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
            let fit = (self.image_scroll.width() as f64 / nw as f64)
                .min(self.image_scroll.height() as f64 / nh as f64);
            self.image_picture.set_size_request(
                (nw as f64 * fit * z).round() as i32,
                (nh as f64 * fit * z).round() as i32,
            );
            self.zoom_label
                .set_label(&format!("{}%", (z * 100.0).round() as i32));
        }
    }

    fn show_current(self: &Rc<Self>) {
        self.stop_video();
        let gen = self.load_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let items = self.items.borrow();
        let total = items.len();
        let idx = self.current_idx.get();
        let Some(meta) = items.get(idx).cloned() else {
            return;
        };
        drop(items);

        self.prev_btn.set_visible(total > 1);
        self.next_btn.set_visible(total > 1);
        self.title_label.set_label(&meta.name);
        self.index_label
            .set_label(&format!("{} / {}", idx + 1, total));
        self.meta_label.set_label(&format!(
            "{}  ·  {}",
            format_size(meta.size),
            format_mtime(meta.mtime_secs)
        ));
        self.zoom.set(1.0);
        self.img_natural_size.set((0, 0));
        self.image_picture.set_paintable(gdk::Paintable::NONE);
        self.apply_image_zoom();

        if MediaKind::is_svg(&meta.ext_lower) {
            self.zoom_label.set_visible(true);
            self.zoom_label.set_label("SVG");
            self.stage_stack.set_visible_child_name("image");
            if let Ok(tex) = gdk::Texture::from_filename(&meta.path) {
                self.img_natural_size.set((tex.width(), tex.height()));
                self.image_picture.set_paintable(Some(&tex));
                self.apply_image_zoom();
            }
            return;
        }

        if MediaKind::is_raster_image(&meta.ext_lower) {
            self.zoom_label.set_visible(true);
            self.zoom_label.set_label("适应");
            self.stage_stack.set_visible_child_name("image");
            self.image_picture.set_can_shrink(true);
            self.image_picture.set_size_request(-1, -1);

            // Instant cached thumb placeholder while full-res decodes in background
            let key = crate::thumb::make_cache_key(
                &meta.path,
                meta.size,
                meta.mtime_secs,
                meta.mtime_nanos,
            );
            if let Some((thumb_tex, _)) = self.state.mem_cache.borrow_mut().get_thumb(&key) {
                self.image_picture.set_paintable(Some(&thumb_tex));
            } else {
                self.image_picture.set_paintable(gdk::Paintable::NONE);
            }

            let path = meta.path.clone();
            let size = meta.size;
            let mtime = meta.mtime_secs;
            let load_gen = Arc::clone(&self.load_gen);
            let ql_weak = Rc::downgrade(self);

            background(
                move || {
                    if load_gen.load(Ordering::Relaxed) != gen {
                        return None;
                    }
                    decode_full_image(&path)
                },
                move |decoded| {
                    if let Some((w, h, rgba)) = decoded {
                        let Some(ql) = ql_weak.upgrade() else {
                            return;
                        };
                        if ql.load_gen.load(Ordering::Relaxed) != gen || !ql.is_open() {
                            return;
                        }
                        let tex = rgba_to_texture(w, h, rgba);
                        ql.img_natural_size.set((w as i32, h as i32));
                        ql.image_picture.set_paintable(Some(&tex));
                        ql.meta_label.set_label(&format!(
                            "{}×{}  ·  {}  ·  {}",
                            w,
                            h,
                            format_size(size),
                            format_mtime(mtime)
                        ));
                        ql.apply_image_zoom();
                    }
                },
            );
            return;
        }

        if MediaKind::is_video(&meta.ext_lower) {
            self.zoom_label.set_visible(false);
            self.stage_stack.set_visible_child_name("video");
            self.video_time_label.set_label("00:00 / 00:00");
            self.video_scale.set_value(0.0);
            let file = gio::File::for_path(&meta.path);
            let media = gtk4::MediaFile::for_file(&file);
            let status = self.video_time_label.clone();
            media.connect_error_notify(move |stream| {
                if let Some(err) = stream.error() {
                    status.set_label("无法播放，请用默认播放器打开");
                    status.set_tooltip_text(Some(&err.to_string()));
                }
            });
            media.set_muted(true);
            media.set_loop(true);
            media.play();

            self.video_play_btn
                .set_icon_name("media-playback-pause-symbolic");
            self.video_mute_btn
                .set_icon_name("audio-volume-muted-symbolic");
            self.video_picture.set_paintable(Some(&media));
            self.active_media.replace(Some(media));

            let ql_weak = Rc::downgrade(self);
            let timer = glib::timeout_add_local(std::time::Duration::from_millis(120), move || {
                let Some(ql) = ql_weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if !ql.is_open() {
                    return glib::ControlFlow::Break;
                }
                if let Some(media) = ql.active_media.borrow().as_ref() {
                    let dur = media.duration();
                    let ts = media.timestamp();
                    if dur > 0 {
                        ql.updating_scale.set(true);
                        ql.video_scale
                            .set_value((ts as f64 / dur as f64).clamp(0.0, 1.0));
                        ql.updating_scale.set(false);
                        let cur_ms = (ts / 1000).max(0) as u32;
                        let dur_ms = (dur / 1000).max(0) as u32;
                        ql.video_time_label.set_label(&format!(
                            "{} / {}",
                            format_duration(cur_ms).if_empty_zero(),
                            format_duration(dur_ms).if_empty_zero()
                        ));
                    }
                }
                glib::ControlFlow::Continue
            });
            self.video_timer.replace(Some(timer));
            return;
        }

        // Text / code fast preview (first 32 KB)
        self.zoom_label.set_visible(false);
        if matches!(
            meta.kind,
            MediaKind::Code | MediaKind::Document | MediaKind::Other
        ) && meta.path.is_file()
        {
            if let Ok(bytes) = read_head(&meta.path, 32 * 1024) {
                if !bytes.contains(&0) {
                    if let Some(text) = utf8_prefix(&bytes) {
                        self.text_view.buffer().set_text(text);
                        self.stage_stack.set_visible_child_name("text");
                        return;
                    }
                }
            }
        }

        // Fallback info card
        self.info_icon.set_icon_name(Some(meta.kind.icon_name()));
        self.info_title.set_label(&meta.name);
        self.info_details.set_label(&format!(
            "类型：{}\n大小：{}\n修改时间：{}\n路径：{}",
            meta.kind.label(),
            format_size(meta.size),
            format_mtime(meta.mtime_secs),
            meta.path.display()
        ));
        self.stage_stack.set_visible_child_name("info");
    }
}

trait StrExt {
    fn if_empty_zero(self) -> String;
}

impl StrExt for String {
    fn if_empty_zero(self) -> String {
        if self.is_empty() {
            "00:00".to_string()
        } else {
            self
        }
    }
}

fn utf8_prefix(bytes: &[u8]) -> Option<&str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok(),
        Err(_) => None,
    }
}

fn read_head(path: &PathBuf, limit: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut buf = vec![0u8; limit];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

fn decode_full_image(path: &PathBuf) -> Option<(u32, u32, Vec<u8>)> {
    let reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
    img.apply_orientation(orientation);
    let rgba = img.into_rgba8();
    Some((rgba.width(), rgba.height(), rgba.into_raw()))
}
