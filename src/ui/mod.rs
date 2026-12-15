mod history_buttons;
pub mod quicklook;
pub mod tab;
pub mod window;

use crate::config::{Config, Theme};
use crate::thumb::ThumbEngine;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

const MAX_MEM_THUMBS: usize = 420;
const MAX_MEM_STRIPS: usize = 8;
const MAX_THUMB_BYTES: usize = 24 * 1024 * 1024;

fn texture_bytes(texture: &gdk::Texture) -> usize {
    texture.width() as usize * texture.height() as usize * 4
}

const STYLE_TEMPLATE: &str = include_str!("../../assets/style.css");

pub struct MemThumbCache {
    thumbs: HashMap<String, (gdk::Texture, u32)>,
    thumb_order: VecDeque<String>,
    thumb_bytes: usize,
    strips: HashMap<String, Vec<gdk::Texture>>,
    strip_order: VecDeque<String>,
}

impl MemThumbCache {
    pub fn new() -> Self {
        Self {
            thumbs: HashMap::with_capacity(256),
            thumb_order: VecDeque::with_capacity(256),
            thumb_bytes: 0,
            strips: HashMap::with_capacity(32),
            strip_order: VecDeque::with_capacity(32),
        }
    }

    pub fn get_thumb(&mut self, key: &str) -> Option<(gdk::Texture, u32)> {
        let hit = self.thumbs.get(key)?;
        touch(&mut self.thumb_order, key);
        Some(hit.clone())
    }

    pub fn insert_thumb(&mut self, key: String, tex: gdk::Texture, duration_ms: u32) {
        // A full-width 4K texture can exceed the entire LRU. The visible
        // picture already owns it; don't evict every other entry to insert it.
        let bytes = texture_bytes(&tex);
        if bytes > MAX_THUMB_BYTES {
            return;
        }
        self.thumb_bytes += bytes;
        if let Some((previous, _)) = self.thumbs.insert(key.clone(), (tex, duration_ms)) {
            self.thumb_bytes -= texture_bytes(&previous);
            touch(&mut self.thumb_order, &key);
        } else {
            self.thumb_order.push_back(key);
        }
        while self.thumbs.len() > MAX_MEM_THUMBS || self.thumb_bytes > MAX_THUMB_BYTES {
            let oldest = self.thumb_order.pop_front().unwrap();
            let (removed, _) = self.thumbs.remove(&oldest).unwrap();
            self.thumb_bytes -= texture_bytes(&removed);
        }
    }

    pub fn get_strip(&mut self, key: &str) -> Option<Vec<gdk::Texture>> {
        let hit = self.strips.get(key)?;
        touch(&mut self.strip_order, key);
        Some(hit.clone())
    }

    pub fn insert_strip(&mut self, key: String, frames: Vec<gdk::Texture>) {
        if !self.strips.contains_key(&key) {
            self.strip_order.push_back(key.clone());
        }
        self.strips.insert(key, frames);
        while self.strips.len() > MAX_MEM_STRIPS {
            if let Some(old) = self.strip_order.pop_front() {
                self.strips.remove(&old);
            } else {
                break;
            }
        }
    }

    pub fn clear(&mut self) {
        self.thumbs.clear();
        self.thumb_order.clear();
        self.thumb_bytes = 0;
        self.strips.clear();
        self.strip_order.clear();
    }
}

fn touch(order: &mut VecDeque<String>, key: &str) {
    if let Some(i) = order.iter().position(|k| k == key) {
        let entry = order.remove(i).unwrap();
        order.push_back(entry);
    }
}

// Only the sender crosses threads. The callback and all GTK objects stay on the main loop.
fn worker_reply<T: Send + 'static>(apply: impl FnOnce(T) + 'static) -> impl FnOnce(T) + Send {
    let (tx, rx) = futures_channel::oneshot::channel();
    glib::spawn_future_local(async move {
        if let Ok(value) = rx.await {
            apply(value);
        }
    });
    move |value| {
        let _ = tx.send(value);
    }
}

fn background<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
    apply: impl FnOnce(T) + 'static,
) {
    glib::spawn_future_local(async move {
        if let Ok(value) = gtk4::gio::spawn_blocking(job).await {
            apply(value);
        }
    });
}

pub struct AppState {
    pub config: RefCell<Config>,
    pub thumb_engine: Arc<ThumbEngine>,
    pub mem_cache: RefCell<MemThumbCache>,
    pub css_provider: gtk4::CssProvider,
}

impl AppState {
    pub fn new(config: Config) -> Rc<Self> {
        let css_provider = gtk4::CssProvider::new();
        let state = Rc::new(Self {
            config: RefCell::new(config),
            thumb_engine: ThumbEngine::new(),
            mem_cache: RefCell::new(MemThumbCache::new()),
            css_provider,
        });
        state.apply_theme();
        state
    }

    pub fn apply_theme(&self) {
        let dark = self.config.borrow().theme == Theme::Dark;
        gtk4::Settings::default()
            .unwrap()
            .set_gtk_application_prefer_dark_theme(dark);
        self.apply_theme_css();
    }

    pub fn apply_theme_css(&self) {
        let cfg = self.config.borrow();
        let win_a = cfg.effective_opacity();
        let bar_a = (win_a + 0.06).min(0.98);
        let bar_top_a = (win_a + 0.10).min(0.99);
        let surf_a = (win_a + 0.02).min(0.96);
        let card_a = if cfg.glass_enabled {
            (win_a - 0.12).clamp(0.42, 0.86)
        } else {
            0.94
        };
        let palette = match cfg.theme {
            Theme::Light => include_str!("../../assets/light.css"),
            Theme::Dark => include_str!("../../assets/dark.css"),
        };
        let css = format!("{palette}\n{STYLE_TEMPLATE}")
            .replace("__WIN_ALPHA__", &format!("{:.3}", win_a))
            .replace("__BAR_ALPHA__", &format!("{:.3}", bar_a))
            .replace("__BAR_ALPHA_TOP__", &format!("{:.3}", bar_top_a))
            .replace("__SURFACE_ALPHA__", &format!("{:.3}", surf_a))
            .replace("__CARD_ALPHA__", &format!("{:.3}", card_a));
        self.css_provider.load_from_string(&css);
    }

    pub fn save_config(&self) {
        let _ = self.config.borrow().save();
    }
}

pub fn rgba_to_texture(w: u32, h: u32, rgba: Vec<u8>) -> gdk::Texture {
    let bytes = glib::Bytes::from_owned(rgba);
    gdk::MemoryTexture::new(
        w as i32,
        h as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        (w as usize) * 4,
    )
    .upcast()
}
