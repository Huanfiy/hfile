use super::{Browser, Page};
use crate::{
    config::Config,
    tab_groups::{self, DropZone, Group, Part, Slot},
};
use gtk4::{
    self as gtk, gdk, glib,
    prelude::*,
    Orientation::{Horizontal, Vertical},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

struct Hit {
    part: Part,
    widget: gtk::Box,
    container: Option<gtk::Box>,
    pinned: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct Target {
    part: Part,
    zone: DropZone,
    blocked: bool,
}

struct Drag {
    source: Part,
    pinned: bool,
    origin: f64,
    moving: bool,
    target: Option<Target>,
    armed: bool,
    dwell: Option<glib::SourceId>,
}

pub(super) struct Grouping {
    hits: RefCell<Vec<Hit>>,
    drag: RefCell<Option<Drag>>,
    click: RefCell<Option<(u64, glib::SourceId)>>,
    hint: gtk::Label,
}

impl Grouping {
    pub(super) fn new(overlay: &gtk::Overlay) -> Self {
        let hint = gtk::Label::builder()
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .can_target(false)
            .visible(false)
            .margin_top(2)
            .build();
        hint.add_css_class("drop-hint");
        overlay.add_overlay(&hint);
        Self {
            hits: RefCell::default(),
            drag: RefCell::default(),
            click: RefCell::default(),
            hint,
        }
    }
}

impl Page {
    pub(super) fn slot(&self) -> Slot {
        Slot {
            id: self.id,
            group: self.group.clone(),
        }
    }
}

impl Browser {
    pub(super) fn slots(&self, pinned: bool) -> Vec<Slot> {
        self.pages
            .borrow()
            .iter()
            .filter(|p| p.pin.is_some() == pinned)
            .map(Page::slot)
            .collect()
    }

    // Compute edits on IDs, not widgets. Commit shared changes under the config
    // lock before moving any live page; a stale window reloads instead of clobbering.
    fn commit_layout(self: &Rc<Self>, pinned: bool, slots: Vec<Slot>) {
        if pinned {
            let pages = self.pages.borrow();
            let paths = slots
                .iter()
                .map(|s| {
                    pages
                        .iter()
                        .find(|p| p.id == s.id)
                        .unwrap()
                        .pin
                        .clone()
                        .unwrap()
                })
                .collect();
            drop(pages);
            let result = self
                .state
                .config
                .borrow_mut()
                .set_pin_layout(paths, tab_groups::spans(&slots));
            if let Err(e) = result {
                self.refresh_pins(Config::load());
                self.notify(&format!("无法保存收藏布局：{e}"));
                return;
            }
        }
        let mut pages = self.pages.borrow_mut();
        let first = if pinned { 0 } else { pages.len() - slots.len() };
        for (index, slot) in slots.into_iter().enumerate() {
            let dest = first + index;
            let src = pages.iter().position(|p| p.id == slot.id).unwrap();
            pages.swap(src, dest);
            pages[dest].group = slot.group;
        }
        drop(pages);
        self.render_strip();
        self.schedule_save();
    }

    pub(super) fn change_group(self: &Rc<Self>, id: u64, edit: impl FnOnce(&mut Group) -> bool) {
        let pinned = self.pin_path(id).is_some();
        let mut slots = self.slots(pinned);
        let Some(old) = slots
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.group.clone())
        else {
            return;
        };
        let mut next = (*old).clone();
        let value = edit(&mut next).then(|| Rc::new(next));
        for slot in &mut slots {
            if slot.group.as_ref().is_some_and(|g| Rc::ptr_eq(g, &old)) {
                slot.group = value.clone();
            }
        }
        self.commit_layout(pinned, slots);
    }

    // Only the title strip is rebuilt. Page IDs, TabViews and lazy bookmarks stay intact.
    pub(super) fn render_strip(self: &Rc<Self>) {
        self.cancel_drag();
        if let Some((_, timer)) = self.grouping.click.take() {
            timer.remove();
        }
        let mut hits = self.grouping.hits.borrow_mut();
        hits.clear();
        let pages = self.pages.borrow();
        for p in pages.iter() {
            if let Some(parent) = p.pill.parent().and_downcast::<gtk::Box>() {
                parent.remove(&p.pill);
            }
        }
        while let Some(child) = self.strip.first_child() {
            self.strip.remove(&child);
        }
        let slots: Vec<_> = pages.iter().map(Page::slot).collect();
        for r in tab_groups::runs(&slots) {
            let first = &pages[r.start];
            let pinned = first.pin.is_some();
            if r.start > 0 && !pinned && pages[r.start - 1].pin.is_some() {
                let line = gtk::Separator::new(Vertical);
                line.set_valign(gtk::Align::Center);
                line.set_height_request(17);
                line.add_css_class("tab-divider");
                self.strip.append(&line);
            }
            let members = &pages[r];
            let mut container = None;
            if members.len() > 1 {
                let g = first.group.as_ref().unwrap();
                let bundle = gtk::Box::new(Horizontal, 1);
                bundle.add_css_class("tab-bundle");
                bundle.add_css_class(&format!("tone-{}", g.color % 4));
                let head = gtk::Box::new(Horizontal, 6);
                head.add_css_class("group-head");
                head.set_cursor_from_name(Some("pointer"));
                let dot = gtk::Box::new(Horizontal, 0);
                dot.set_valign(gtk::Align::Center);
                dot.add_css_class("group-dot");
                head.append(&dot);
                let name = gtk::Label::builder()
                    .label(&g.name)
                    .single_line_mode(true)
                    .max_width_chars(10)
                    .ellipsize(if g.name.chars().count() <= 5 {
                        gtk::pango::EllipsizeMode::None
                    } else {
                        gtk::pango::EllipsizeMode::End
                    })
                    .build();
                head.append(&name);
                if g.folded {
                    let count = gtk::Label::new(Some(&members.len().to_string()));
                    count.add_css_class("group-count");
                    count.set_valign(gtk::Align::Center);
                    head.append(&count);
                    if let Some(active) = members.iter().find(|p| p.id == self.active.get()) {
                        let current = gtk::Label::builder()
                            .label(active.label.label())
                            .width_chars(5)
                            .max_width_chars(12)
                            .single_line_mode(true)
                            .ellipsize(gtk::pango::EllipsizeMode::Middle)
                            .valign(gtk::Align::Center)
                            .build();
                        current.add_css_class("group-current");
                        head.append(&current);
                        self.reveal(&head);
                    }
                }
                let arrow = gtk::Image::from_icon_name(if g.folded {
                    "pan-end-symbolic"
                } else {
                    "pan-down-symbolic"
                });
                arrow.set_pixel_size(11);
                head.append(&arrow);
                let id = first.id;
                let right = gtk::GestureClick::new();
                right.set_button(3);
                let weak = Rc::downgrade(self);
                right.connect_pressed(move |gesture, _, _, _| {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    if let Some(browser) = weak.upgrade() {
                        browser.edit_group(id);
                    }
                });
                head.add_controller(right);
                bundle.append(&head);
                self.strip.append(&bundle);
                hits.push(Hit {
                    part: Part::Header(id),
                    widget: head,
                    container: Some(bundle.clone()),
                    pinned,
                });
                if g.folded {
                    continue;
                }
                container = Some(bundle);
            }
            for p in members {
                container.as_ref().unwrap_or(&self.strip).append(&p.pill);
                if p.id == self.active.get() {
                    p.pill.add_css_class("active");
                    self.reveal(&p.pill);
                } else {
                    p.pill.remove_css_class("active");
                }
                hits.push(Hit {
                    part: Part::Tab(p.id),
                    widget: p.pill.clone(),
                    container: container.clone(),
                    pinned,
                });
            }
        }
    }

    fn edit_group(self: &Rc<Self>, id: u64) {
        if let Some((_, timer)) = self.grouping.click.take() {
            timer.remove();
        }
        let Some(g) = self
            .pages
            .borrow()
            .iter()
            .find(|p| p.id == id)
            .and_then(|p| p.group.clone())
        else {
            return;
        };
        let Some(rect) = self
            .grouping
            .hits
            .borrow()
            .iter()
            .find(|h| h.part == Part::Header(id))
            .and_then(|h| h.widget.compute_bounds(&self.overlay))
        else {
            return;
        };
        let pop = gtk::Popover::new();
        pop.set_has_arrow(false);
        pop.add_css_class("glass-popover");
        pop.set_parent(&self.overlay);
        pop.set_pointing_to(Some(&gdk::Rectangle::new(
            (rect.x() + rect.width() / 2.) as i32,
            0,
            1,
            1,
        )));
        let panel = gtk::Box::new(Vertical, 9);
        let entry = gtk::Entry::builder()
            .text(&g.name)
            .width_chars(16)
            .max_length(40)
            .build();
        entry.add_css_class("glass-entry");
        panel.append(&entry);
        let colors = gtk::Box::new(Horizontal, 9);
        panel.append(&colors);
        let color = Rc::new(Cell::new(g.color));
        for i in 0..4 {
            let button = gtk::Button::new();
            button.add_css_class("group-color");
            button.add_css_class(&format!("tone-{i}"));
            let weak = pop.downgrade();
            let color = color.clone();
            button.connect_clicked(move |_| {
                color.set(i);
                if let Some(pop) = weak.upgrade() {
                    pop.popdown();
                }
            });
            colors.append(&button);
        }
        let ungroup = gtk::Button::with_label("取消分组");
        panel.append(&ungroup);
        let keep = Rc::new(Cell::new(true));
        let keep_click = keep.clone();
        let weak = pop.downgrade();
        ungroup.connect_clicked(move |_| {
            keep_click.set(false);
            if let Some(pop) = weak.upgrade() {
                pop.popdown();
            }
        });
        let weak = pop.downgrade();
        entry.connect_activate(move |_| {
            if let Some(pop) = weak.upgrade() {
                pop.popdown();
            }
        });
        let weak = Rc::downgrade(self);
        let input = entry.clone();
        let cancel = Rc::new(Cell::new(false));
        let esc = cancel.clone();
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                esc.set(true);
            }
            glib::Propagation::Proceed
        });
        pop.add_controller(keys);
        pop.connect_closed(move |pop| {
            pop.unparent();
            let Some(browser) = weak.upgrade() else {
                return;
            };
            let name = input.text();
            let name = name.trim();
            if cancel.get()
                || (keep.get() && (name.is_empty() || name == g.name) && color.get() == g.color)
            {
                return;
            }
            browser.change_group(id, |next| {
                if !name.is_empty() {
                    next.name = name.to_owned();
                }
                next.color = color.get();
                keep.get()
            });
        });
        pop.set_child(Some(&panel));
        pop.popup();
        entry.grab_focus();
        entry.select_region(0, -1);
    }

    fn click_part(self: &Rc<Self>, part: Part) {
        let id = part.id();
        if let Some((old, timer)) = self.grouping.click.take() {
            timer.remove();
            if old == id && part.header() {
                self.edit_group(id);
                return;
            }
        }
        if !part.header() {
            if self.active.get() == id {
                if let Some(root) = self.pin_path(id) {
                    self.current().show_dir(root, true);
                }
            }
            self.activate(id);
            return;
        }
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(Duration::from_millis(215), move || {
            if let Some(browser) = weak.upgrade() {
                browser.grouping.click.take();
                browser.change_group(id, |g| {
                    g.folded = !g.folded;
                    true
                });
            }
        });
        self.grouping.click.replace(Some((id, timer)));
    }

    fn hit(&self, x: f64, whole: bool) -> Option<(Part, bool, f64)> {
        self.grouping.hits.borrow().iter().find_map(|h| {
            // A moving group cannot split its neighbour. Measure against the
            // entire destination, not the particular member under the pointer.
            let widget = if whole {
                h.container.as_ref().unwrap_or(&h.widget)
            } else {
                &h.widget
            };
            let rect = widget.compute_bounds(&self.strip)?;
            let fraction = (x - rect.x() as f64) / rect.width() as f64;
            (0.0..1.0)
                .contains(&fraction)
                .then_some((h.part, h.pinned, fraction))
        })
    }

    pub(super) fn wire_strip(self: &Rc<Self>) {
        let gesture = gtk::GestureDrag::new();
        gesture.set_button(1);
        gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        gesture.connect_drag_begin(move |gesture, x, y| {
            let Some(browser) = weak.upgrade() else {
                return;
            };
            let Some((source, pinned, _)) = browser.hit(x, false) else {
                return;
            };
            if !source.header()
                && browser
                    .pages
                    .borrow()
                    .iter()
                    .find(|p| p.id == source.id())
                    .and_then(|p| p.action.compute_bounds(&browser.strip))
                    .is_some_and(|r| {
                        r.contains_point(&gtk::graphene::Point::new(x as f32, y as f32))
                    })
            {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
            browser.grouping.drag.replace(Some(Drag {
                source,
                pinned,
                origin: x,
                moving: false,
                target: None,
                armed: false,
                dwell: None,
            }));
        });
        let weak = Rc::downgrade(self);
        gesture.connect_drag_update(move |_, dx, dy| {
            if let Some(browser) = weak.upgrade() {
                browser.drag_motion(dx, dy);
            }
        });
        let weak = Rc::downgrade(self);
        gesture.connect_drag_end(move |_, dx, dy| {
            let Some(browser) = weak.upgrade() else {
                return;
            };
            let Some(mut drag) = browser.grouping.drag.take() else {
                return;
            };
            browser.clear_feedback(&mut drag, true);
            if !drag.moving {
                if dx.hypot(dy) < 7. {
                    browser.click_part(drag.source);
                }
                return;
            }
            let Some(target) = drag.target else { return };
            if target.blocked || (target.zone == DropZone::Join && !drag.armed) {
                return;
            }
            let mut slots = browser.slots(drag.pinned);
            let color = browser
                .grouping
                .hits
                .borrow()
                .iter()
                .filter(|h| h.part.header())
                .count() as u8
                % 4;
            if tab_groups::move_tabs(&mut slots, drag.source, target.part, target.zone, color) {
                browser.commit_layout(drag.pinned, slots);
            }
        });
        let weak = Rc::downgrade(self);
        gesture.connect_cancel(move |_, _| {
            if let Some(browser) = weak.upgrade() {
                browser.cancel_drag();
            }
        });
        self.strip.add_controller(gesture);
    }

    fn clear_feedback(&self, drag: &mut Drag, finish: bool) {
        if let Some(timer) = drag.dwell.take() {
            timer.remove();
        }
        self.grouping.hint.set_visible(false);
        for hit in self.grouping.hits.borrow().iter() {
            for widget in std::iter::once(&hit.widget).chain(hit.container.iter()) {
                for class in [
                    "drop-left",
                    "drop-right",
                    "drop-wait",
                    "drop-ready",
                    "drop-blocked",
                ] {
                    widget.remove_css_class(class);
                }
                if finish {
                    widget.remove_css_class("drag-source");
                }
            }
        }
    }

    pub(super) fn cancel_drag(&self) -> bool {
        if let Some(mut drag) = self.grouping.drag.take() {
            self.clear_feedback(&mut drag, true);
            true
        } else {
            false
        }
    }

    fn highlight(&self, w: &gtk::Box, class: &str, text: &str) {
        w.add_css_class(class);
        let hint = &self.grouping.hint;
        hint.set_label(text);
        hint.set_margin_start(0);
        hint.set_visible(true);
        if let Some(r) = w.compute_bounds(&self.overlay) {
            let width = hint.measure(Horizontal, -1).1;
            hint.set_margin_start(
                ((r.x() + r.width() / 2.) as i32 - width / 2)
                    .clamp(0, (self.overlay.width() - width).max(0)),
            );
        }
    }

    fn drag_motion(self: &Rc<Self>, dx: f64, dy: f64) {
        let mut state = self.grouping.drag.borrow_mut();
        let Some(drag) = state.as_mut() else { return };
        if !drag.moving {
            if dx.hypot(dy) < 7. {
                return;
            }
            drag.moving = true;
            if let Some((_, timer)) = self.grouping.click.take() {
                timer.remove();
            }
            let hits = self.grouping.hits.borrow();
            let Some(hit) = hits.iter().find(|h| h.part == drag.source) else {
                return;
            };
            let widget = if drag.source.header() {
                hit.container.as_ref().unwrap()
            } else {
                &hit.widget
            };
            widget.add_css_class("drag-source");
        }
        let pages = self.pages.borrow();
        let page = |id| pages.iter().find(|p| p.id == id).unwrap();
        let src = page(drag.source.id());
        let target = if !drag.source.header() && src.group.is_some() && (17.0..=80.0).contains(&dy)
        {
            Some(Target {
                part: drag.source,
                zone: DropZone::Detach,
                blocked: false,
            })
        } else if dy.abs() > 42. {
            None
        } else {
            self.hit(drag.origin + dx, drag.source.header())
                .and_then(|(part, pinned, fraction)| {
                    let same = src.slot().same_group(&page(part.id()).slot());
                    if part == drag.source || (drag.source.header() && same) {
                        return None;
                    }
                    let zone =
                        if !drag.source.header() && !same && (0.25..=0.75).contains(&fraction) {
                            DropZone::Join
                        } else if fraction < 0.5 {
                            DropZone::Before
                        } else {
                            DropZone::After
                        };
                    Some(Target {
                        part,
                        zone,
                        blocked: pinned != drag.pinned,
                    })
                })
        };
        if target == drag.target {
            return;
        }
        self.clear_feedback(drag, false);
        drag.armed = false;
        drag.target = target;
        let Some(target) = target else { return };
        let hits = self.grouping.hits.borrow();
        let hit = hits.iter().find(|h| h.part == target.part).unwrap();
        let bundle = hit.container.as_ref().unwrap_or(&hit.widget);
        if target.blocked {
            self.highlight(&hit.widget, "drop-blocked", "收藏与普通标签分区排列");
            return;
        }
        match target.zone {
            DropZone::Detach => self.highlight(bundle, "drop-right", "松开移出分组"),
            DropZone::Before | DropZone::After => {
                let left = target.zone == DropZone::Before;
                let widget = if drag.source.header() || target.part.header() {
                    bundle
                } else {
                    &hit.widget
                };
                if left {
                    self.highlight(widget, "drop-left", "移到左侧");
                } else {
                    self.highlight(widget, "drop-right", "移到右侧");
                }
            }
            DropZone::Join => {
                let action = page(target.part.id())
                    .group
                    .as_ref()
                    .map_or_else(|| "创建分组".to_owned(), |g| format!("加入「{}」", g.name));
                self.highlight(bundle, "drop-wait", &format!("停留以{action}"));
                let widget = bundle.clone();
                let weak = Rc::downgrade(self);
                drag.dwell = Some(glib::timeout_add_local_once(
                    Duration::from_millis(300),
                    move || {
                        let Some(browser) = weak.upgrade() else {
                            return;
                        };
                        if let Some(drag) = browser.grouping.drag.borrow_mut().as_mut() {
                            drag.dwell.take();
                            drag.armed = true;
                            widget.remove_css_class("drop-wait");
                            browser.highlight(&widget, "drop-ready", &format!("松开{action}"));
                        };
                    },
                ));
            }
        }
    }
}
