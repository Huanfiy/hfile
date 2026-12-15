use crate::fs_ops::{FileMeta, MediaKind};
use crate::thumb::make_cache_key;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::OnceLock;

mod imp {
    use super::*;
    use gtk4::glib::subclass::Signal;

    #[derive(Default)]
    pub struct FileItem {
        pub meta: RefCell<Option<FileMeta>>,
        pub cache_key: RefCell<String>,
        pub texture: glib::WeakRef<gdk::Texture>,
        pub duration_ms: RefCell<u32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FileItem {
        const NAME: &'static str = "HFileItem";
        type Type = super::FileItem;
    }

    impl ObjectImpl for FileItem {
        fn signals() -> &'static [Signal] {
            static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
            SIGNALS.get_or_init(|| vec![Signal::builder("thumb-updated").build()])
        }
    }
}

glib::wrapper! {
    pub struct FileItem(ObjectSubclass<imp::FileItem>);
}

impl FileItem {
    pub fn new(meta: FileMeta) -> Self {
        let obj: Self = glib::Object::new();
        let key = make_cache_key(&meta.path, meta.size, meta.mtime_secs, meta.mtime_nanos);
        obj.imp().meta.replace(Some(meta));
        obj.imp().cache_key.replace(key);
        obj
    }

    pub fn meta(&self) -> FileMeta {
        self.imp()
            .meta
            .borrow()
            .as_ref()
            .expect("FileItem always initialized with FileMeta")
            .clone()
    }

    pub fn path(&self) -> PathBuf {
        self.imp()
            .meta
            .borrow()
            .as_ref()
            .map(|m| m.path.clone())
            .unwrap_or_default()
    }

    pub fn name(&self) -> String {
        self.imp()
            .meta
            .borrow()
            .as_ref()
            .map(|m| m.name.clone())
            .unwrap_or_default()
    }

    pub fn ext_lower(&self) -> String {
        self.imp()
            .meta
            .borrow()
            .as_ref()
            .map(|m| m.ext_lower.clone())
            .unwrap_or_default()
    }

    pub fn kind(&self) -> MediaKind {
        self.imp()
            .meta
            .borrow()
            .as_ref()
            .map(|m| m.kind)
            .unwrap_or(MediaKind::Other)
    }

    pub fn is_dir(&self) -> bool {
        self.imp()
            .meta
            .borrow()
            .as_ref()
            .map(|m| m.is_dir)
            .unwrap_or(false)
    }

    pub fn size(&self) -> u64 {
        self.imp()
            .meta
            .borrow()
            .as_ref()
            .map(|m| m.size)
            .unwrap_or(0)
    }

    pub fn mtime_secs(&self) -> i64 {
        self.imp()
            .meta
            .borrow()
            .as_ref()
            .map(|m| m.mtime_secs)
            .unwrap_or(0)
    }

    pub fn mtime_nanos(&self) -> u32 {
        self.imp()
            .meta
            .borrow()
            .as_ref()
            .map(|m| m.mtime_nanos)
            .unwrap_or(0)
    }

    pub fn supports_thumb(&self) -> bool {
        self.imp()
            .meta
            .borrow()
            .as_ref()
            .map(|m| m.supports_thumb())
            .unwrap_or(false)
    }

    pub fn cache_key(&self) -> String {
        self.imp().cache_key.borrow().clone()
    }

    pub fn texture(&self) -> Option<gdk::Texture> {
        self.imp().texture.upgrade()
    }

    pub fn duration_ms(&self) -> u32 {
        *self.imp().duration_ms.borrow()
    }

    pub fn set_thumb(&self, texture: gdk::Texture, duration_ms: u32) {
        // Visible pictures and the bounded LRU own textures, not the entire directory.
        self.imp().texture.set(Some(&texture));
        if duration_ms > 0 {
            self.imp().duration_ms.replace(duration_ms);
        }
        self.emit_by_name::<()>("thumb-updated", &[]);
    }
}
