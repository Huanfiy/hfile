use super::{background, shorten_home, user_home, TabView};
use crate::{
    config::Config,
    dir_jump::{self, Directories},
};
use gtk4::{self as gtk, gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
};

pub(super) struct Jump {
    panel: gtk::ScrolledWindow,
    rows: gtk::Box,
    generation: Cell<u64>,
    dirs: RefCell<Option<Directories>>,
    matches: RefCell<Vec<PathBuf>>,
    selected: Cell<usize>,
}

impl Jump {
    pub(super) fn new(content: &gtk::Overlay, bar: &gtk::Stack) -> Self {
        let rows = gtk::Box::new(gtk::Orientation::Vertical, 1);
        let panel = gtk::ScrolledWindow::builder()
            .child(&rows)
            .visible(false)
            .focusable(false)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .build();
        panel.add_css_class("dir-jump");
        content.add_overlay(&panel);
        let bar = bar.clone();
        content.connect_get_child_position(move |overlay, child| {
            let bounds = bar.compute_bounds(overlay)?;
            let w = (bounds.width() as i32).max(320).min(overlay.width());
            let x = (bounds.x() as i32).min(overlay.width() - w);
            let h = child
                .measure(gtk::Orientation::Vertical, w)
                .1
                .min(overlay.height());
            Some(gdk::Rectangle::new(x, 0, w, h))
        });
        Self {
            panel,
            rows,
            generation: Cell::default(),
            dirs: RefCell::default(),
            matches: RefCell::default(),
            selected: Cell::default(),
        }
    }

    fn select(&self, index: usize) {
        self.selected.set(index);
        let mut row = self.rows.first_child();
        let mut i = 0;
        while let Some(widget) = row {
            if i == index {
                widget.add_css_class("selected");
                if let Some(bounds) = widget.compute_bounds(&self.rows) {
                    self.panel
                        .vadjustment()
                        .clamp_page(bounds.y() as f64, (bounds.y() + bounds.height()) as f64);
                }
            } else {
                widget.remove_css_class("selected");
            }
            row = widget.next_sibling();
            i += 1;
        }
    }
}

impl TabView {
    pub(super) fn record_visit(&self) {
        let dir = self.current_dir();
        background(
            move || dir_jump::remember(&Config::home_dir(), &dir),
            |result| {
                if let Err(e) = result {
                    eprintln!("无法保存最近访问：{e}");
                }
            },
        );
    }

    pub fn jump_open(&self) -> bool {
        self.path_stack.visible_child_name().as_deref() == Some("entry")
    }

    pub(in crate::ui) fn dismiss_jump(&self) {
        if self.jump_open() {
            self.jump.panel.set_visible(false);
            self.jump.dirs.take();
            self.path_stack.set_visible_child_name("crumbs");
        }
    }

    pub fn focus_path_entry(self: &Rc<Self>) {
        self.open_jump(&shorten_home(&self.current_dir()));
    }

    pub(super) fn open_jump(self: &Rc<Self>, initial: &str) {
        self.peek.hide();
        self.path_entry.set_text(initial);
        self.path_stack.set_visible_child_name("entry");
        self.path_entry.grab_focus();
        self.path_entry.select_region(0, -1);
        self.scan_jump();
    }

    pub fn scan_jump(self: &Rc<Self>) {
        let gen = self.jump.generation.get() + 1;
        self.jump.generation.set(gen);
        self.jump.dirs.take();
        self.render_jump();
        let cfg = self.state.config.borrow();
        let pins = cfg.pinned_paths.clone();
        let hidden = cfg.show_hidden;
        let weak = Rc::downgrade(self);
        background(
            move || Directories::scan(&user_home(), &Config::home_dir(), &pins, hidden),
            move |dirs| {
                let Some(tab) = weak.upgrade() else { return };
                if tab.jump_open() && tab.jump.generation.get() == gen {
                    tab.jump.dirs.replace(Some(dirs));
                    tab.render_jump();
                }
            },
        );
    }

    fn render_jump(self: &Rc<Self>) {
        if !self.jump_open() {
            return;
        }
        let jump = &self.jump;
        jump.matches.take();
        let text = self.path_entry.text();
        let current = self.current_dir();
        if dir_jump::explicit_path(&text, &user_home(), &current).is_some() {
            jump.panel.set_visible(false);
            return;
        }
        while let Some(row) = jump.rows.first_child() {
            jump.rows.remove(&row);
        }
        let dirs = jump.dirs.borrow();
        let paths = dirs
            .as_ref()
            .map(|d| d.results(&text, &current))
            .unwrap_or_default();
        let recent = text.trim().is_empty();
        if paths.is_empty() {
            let hint = if dirs.is_none() {
                "正在查找目录…"
            } else if recent {
                "暂无最近访问"
            } else {
                "未找到目录"
            };
            let label = gtk::Label::new(Some(hint));
            label.add_css_class("status-text");
            jump.rows.append(&label);
        }
        for (index, path) in paths.iter().enumerate() {
            let row = gtk::Button::builder()
                .focusable(false)
                .focus_on_click(false)
                .build();
            row.set_tooltip_text(Some(&path.to_string_lossy()));
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            let icon = if recent {
                "document-open-recent-symbolic"
            } else {
                "folder-symbolic"
            };
            line.append(&gtk::Image::from_icon_name(icon));
            let name = gtk::Label::new(Some(&Self::folder_title(path)));
            name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            name.set_xalign(0.0);
            name.set_hexpand(true);
            line.append(&name);
            let parent = path.parent().map(shorten_home).unwrap_or_default();
            let label = gtk::Label::new(Some(&parent));
            label.add_css_class("status-text");
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            label.set_max_width_chars(48);
            label.set_xalign(1.0);
            line.append(&label);
            row.set_child(Some(&line));
            let weak = Rc::downgrade(self);
            row.connect_clicked(move |_| {
                if let Some(tab) = weak.upgrade() {
                    tab.choose_jump(index, false);
                }
            });
            let middle = gtk::GestureClick::new();
            middle.set_button(2);
            let weak = Rc::downgrade(self);
            middle.connect_released(move |_, _, _, _| {
                if let Some(tab) = weak.upgrade() {
                    tab.choose_jump(index, true);
                }
            });
            row.add_controller(middle);
            jump.rows.append(&row);
        }
        jump.matches.replace(paths);
        jump.panel.vadjustment().set_value(0.);
        jump.select(0);
        jump.panel.set_visible(true);
    }

    fn choose_jump(self: &Rc<Self>, index: usize, new_tab: bool) {
        let Some(path) = self.jump.matches.borrow().get(index).cloned() else {
            return;
        };
        // A stale directory must never launch a file that replaced it.
        if !path.is_dir() {
            (self.callbacks.on_toast)(format!("目录已不可用：{}", path.display()));
            self.scan_jump();
            return;
        }
        if new_tab {
            self.dismiss_jump();
            (self.callbacks.on_open_new_tab)(path);
        } else {
            self.show_dir(path, true);
            self.focus_content();
        }
    }

    pub(super) fn wire_jump(self: &Rc<Self>, edit: &gtk::Button) {
        let weak = Rc::downgrade(self);
        let click = gtk::GestureClick::new();
        click.set_button(1);
        click.connect_released(move |_, _, x, y| {
            let Some(tab) = weak.upgrade() else { return };
            if tab
                .crumb_box
                .pick(x, y, gtk::PickFlags::DEFAULT)
                .is_some_and(|w| w == tab.crumb_box)
            {
                tab.open_jump("");
            }
        });
        self.crumb_box.add_controller(click);
        edit.set_focus_on_click(false);
        let weak = Rc::downgrade(self);
        edit.connect_clicked(move |_| {
            let Some(tab) = weak.upgrade() else { return };
            if tab.jump_open() {
                tab.dismiss_jump();
                tab.focus_content();
            } else {
                tab.focus_path_entry();
            }
        });
        let weak = Rc::downgrade(self);
        self.path_entry.connect_changed(move |_| {
            if let Some(tab) = weak.upgrade() {
                tab.render_jump();
            }
        });
        let weak = Rc::downgrade(self);
        self.path_entry.connect_activate(move |entry| {
            let Some(tab) = weak.upgrade() else { return };
            if let Some(path) =
                dir_jump::explicit_path(&entry.text(), &user_home(), &tab.current_dir())
            {
                // Resolve '..' only on activation, never while typing or matching.
                let path = path.canonicalize().unwrap_or(path);
                tab.navigate_to(path, true);
                tab.focus_content();
            } else {
                tab.choose_jump(tab.jump.selected.get(), false);
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            let Some(tab) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let jump = &tab.jump;
            let count = jump.matches.borrow().len();
            match key {
                gdk::Key::Escape => {
                    tab.dismiss_jump();
                    tab.focus_content();
                }
                gdk::Key::Down if count > 0 => jump.select((jump.selected.get() + 1) % count),
                gdk::Key::Up if count > 0 => jump.select((jump.selected.get() + count - 1) % count),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.path_entry.add_controller(keys);
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        focus.connect_leave(move |_| {
            if let Some(tab) = weak.upgrade() {
                tab.dismiss_jump();
            }
        });
        self.path_entry.add_controller(focus);
    }
}
