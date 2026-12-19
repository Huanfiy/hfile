//! A press opens the menu immediately. Keep the pointer grab on the original
//! header until release; a popover grab would break drag-through selection.
use super::{tab_groups, Browser, DropZone, Page, Part};
use crate::config::shorten_home;
use gtk4::{
    self as gtk, gdk,
    prelude::*,
    Orientation::{Horizontal, Vertical},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const WIDTH: i32 = 292;
const INSET: i32 = 6; // group-menu padding + border
const ROW: i32 = 36;
const VISIBLE: i32 = 9;

#[derive(PartialEq, Debug, Clone, Copy)]
pub(super) enum Motion {
    Press,
    Slide,
    Sort,
}
impl Motion {
    pub(super) fn classify(header: bool, dx: f64, dy: f64) -> Self {
        if !header {
            return if dx.hypot(dy) >= 7. {
                Self::Sort
            } else {
                Self::Press
            };
        }
        if dy >= 8. && dy >= dx.abs() * 0.58 {
            Self::Slide
        } else if dx.abs() >= 13. && dx.abs() > 1.7 * dy.abs() {
            Self::Sort
        } else {
            Self::Press
        }
    }
}

struct Row {
    id: u64,
    widget: gtk::Box,
}

pub(super) struct Menu {
    pub(super) header: Cell<Option<u64>>,
    panel: gtk::ScrolledWindow,
    list: gtk::Box,
    rows: RefCell<Vec<Row>>,
    selected: Cell<Option<usize>>,
    pressed: Cell<Option<usize>>,
}

impl Menu {
    pub(super) fn new(overlay: &gtk::Overlay) -> Self {
        let list = gtk::Box::new(Vertical, 0);
        let panel = gtk::ScrolledWindow::builder()
            .child(&list)
            .visible(false)
            .focusable(false)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .width_request(WIDTH)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(ROW * VISIBLE)
            .build();
        panel.add_css_class("group-menu");
        overlay.add_overlay(&panel);
        Self {
            header: Cell::new(None),
            panel,
            list,
            rows: RefCell::default(),
            selected: Cell::new(None),
            pressed: Cell::new(None),
        }
    }

    fn point(&self, index: Option<usize>) {
        if index == self.selected.get() {
            return;
        }
        let rows = self.rows.borrow();
        if let Some(i) = self.selected.replace(index) {
            rows[i].widget.remove_css_class("pick");
        }
        if let Some(i) = index {
            rows[i].widget.add_css_class("pick");
        }
    }

    fn at(&self, x: f64, y: f64) -> Option<usize> {
        let scroll = self.panel.vadjustment();
        let height = (self.rows.borrow().len() as i32).min(VISIBLE) * ROW;
        if !(0.0..(WIDTH - 2 * INSET) as f64).contains(&x) || !(0.0..height as f64).contains(&y) {
            return None;
        }
        let i = ((y + scroll.value()) / ROW as f64) as usize;
        (i < self.rows.borrow().len()).then_some(i)
    }

    fn detached(&self, x: f64, y: f64) -> bool {
        x < -8. || x > WIDTH as f64 || y > self.panel.height() as f64 + 8.
    }

    fn mark(&self, index: Option<usize>, class: &str) {
        for (i, row) in self.rows.borrow().iter().enumerate() {
            for c in ["insert-above", "insert-below"] {
                row.widget.remove_css_class(c);
            }
            if Some(i) == index {
                row.widget.add_css_class(class);
            }
        }
    }
}

impl Browser {
    pub(super) fn hide_menu(&self) -> bool {
        let menu = &self.grouping.menu;
        let Some(id) = menu.header.take() else {
            return false;
        };
        if let Some(hit) = self
            .grouping
            .hits
            .borrow()
            .iter()
            .find(|h| h.part == Part::Header(id))
        {
            hit.widget.remove_css_class("open");
            if let Some(arrow) = hit.widget.last_child().and_downcast::<gtk::Image>() {
                arrow.set_icon_name(Some("pan-down-symbolic"));
            }
        }
        menu.panel.set_visible(false);
        menu.selected.set(None);
        menu.pressed.set(None);
        menu.rows.borrow_mut().clear();
        while let Some(child) = menu.list.first_child() {
            menu.list.remove(&child);
        }
        self.grouping.hint.set_visible(false);
        true
    }

    pub(super) fn open_menu(self: &Rc<Self>, id: u64) {
        let menu = &self.grouping.menu;
        if menu.header.get() == Some(id) {
            return;
        }
        self.hide_menu();
        let current = self.current();
        current.dismiss_peek();
        if current.jump_open() {
            current.dismiss_jump();
        }
        if let Some(ql) = self.preview.get().filter(|q| q.is_open()) {
            ql.close();
        }
        let hits = self.grouping.hits.borrow();
        let Some(hit) = hits.iter().find(|h| h.part == Part::Header(id)) else {
            return;
        };
        let Some(bounds) = hit.widget.compute_bounds(&self.overlay) else {
            return;
        };
        let pages = self.pages.borrow();
        let Some(first) = pages.iter().find(|p| p.id == id) else {
            return;
        };
        let slots = first.slot();
        let members: Vec<_> = pages
            .iter()
            .filter(|p| p.slot().same_group(&slots))
            .collect();
        if members.len() < 2 {
            return;
        }
        let x = (bounds.x() + (bounds.width() - WIDTH as f32) / 2.).round() as i32;
        menu.panel
            .set_margin_start(x.clamp(4, (self.overlay.width() - WIDTH - 4).max(4)));
        menu.header.set(Some(id));
        hit.widget.add_css_class("open");
        if let Some(arrow) = hit.widget.last_child().and_downcast::<gtk::Image>() {
            arrow.set_icon_name(Some("pan-up-symbolic"));
        }
        for member in members {
            let row = self.member_row(member);
            menu.list.append(&row.widget);
            menu.rows.borrow_mut().push(row);
        }
        menu.panel.vadjustment().set_value(0.);
        menu.panel.set_visible(true);
    }

    fn member_row(self: &Rc<Self>, page: &Page) -> Row {
        let id = page.id;
        let widget = gtk::Box::new(Horizontal, 8);
        widget.add_css_class("group-row");
        widget.set_height_request(ROW);
        widget.set_cursor_from_name(Some("pointer"));
        let active = id == self.active.get();
        if active {
            widget.add_css_class("current");
        }
        let icon = gtk::Image::from_icon_name(if active {
            "object-select-symbolic"
        } else {
            "folder-symbolic"
        });
        icon.set_pixel_size(16);
        widget.append(&icon);
        let name = gtk::Label::builder()
            .label(page.label.label())
            .single_line_mode(true)
            .xalign(0.)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        widget.append(&name);
        // Labels and paths are already available, including for unvisited bookmarks.
        let path = page.display_path();
        let parent = gtk::Label::builder()
            .label(path.parent().map(shorten_home).unwrap_or_default())
            .single_line_mode(true)
            .xalign(1.)
            .max_width_chars(15)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        parent.add_css_class("parent-path");
        widget.append(&parent);
        widget.set_tooltip_text(Some(&path.to_string_lossy()));
        let action = gtk::Button::from_icon_name(if page.pin.is_some() {
            "starred-symbolic"
        } else {
            "window-close-symbolic"
        });
        action.add_css_class("tab-close-btn");
        action.set_focusable(false);
        if page.pin.is_some() {
            action.add_css_class("starred");
        }
        action.set_tooltip_text(page.action.tooltip_text().as_deref());
        let weak = Rc::downgrade(self);
        action.connect_clicked(move |_| {
            if let Some(browser) = weak.upgrade() {
                browser.hide_menu();
                if let Some(path) = browser.pin_path(id) {
                    browser.set_pin(path, false);
                } else {
                    browser.close(id);
                }
            }
        });
        widget.append(&action);
        Row { id, widget }
    }

    pub(super) fn slide_to(&self, x: f64, y: f64) {
        let menu = &self.grouping.menu;
        // A quick flick can finish before GTK allocates the panel. Use the same
        // geometry as the rows rather than stale widget bounds from the last group.
        let Some(point) = self.strip.compute_point(
            &self.overlay,
            &gtk::graphene::Point::new(x as f32, y as f32),
        ) else {
            return;
        };
        menu.point(menu.at(
            point.x() as f64 - (menu.panel.margin_start() + INSET) as f64,
            point.y() as f64 - INSET as f64,
        ));
    }

    pub(super) fn choose_member(self: &Rc<Self>) {
        let menu = &self.grouping.menu;
        let id = menu.selected.get().map(|i| menu.rows.borrow()[i].id);
        self.hide_menu();
        if let Some(id) = id {
            self.click_tab(id);
        }
    }

    pub(in crate::ui::window) fn menu_key(self: &Rc<Self>, key: gdk::Key, modified: bool) -> bool {
        let menu = &self.grouping.menu;
        if menu.header.get().is_none() {
            return false;
        }
        if self.grouping.drag.borrow().is_some() {
            return false;
        }
        if !modified
            && matches!(
                key,
                gdk::Key::Up | gdk::Key::Down | gdk::Key::Return | gdk::Key::KP_Enter
            )
        {
            let rows = menu.rows.borrow();
            let n = rows.len();
            let index = menu
                .selected
                .get()
                .or_else(|| rows.iter().position(|r| r.id == self.active.get()));
            drop(rows);
            if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter) {
                menu.point(Some(index.unwrap_or(0)));
                self.choose_member();
            } else {
                let i = if key == gdk::Key::Up {
                    (index.unwrap_or(0) + n - 1) % n
                } else {
                    (index.unwrap_or(n - 1) + 1) % n
                };
                menu.point(Some(i));
                let top = i as f64 * ROW as f64;
                menu.panel.vadjustment().clamp_page(top, top + ROW as f64);
            }
            return true;
        }
        self.hide_menu();
        false
    }

    pub(super) fn wire_slide(self: &Rc<Self>) {
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_, x, _| {
            let Some(b) = weak.upgrade() else { return };
            if b.grouping.menu.header.get().is_some()
                && b.grouping.drag.borrow().is_none()
                && b.grouping.menu.pressed.get().is_none()
            {
                if let Some((Part::Header(id), _, _)) = b.hit(x) {
                    b.open_menu(id);
                }
            }
        });
        self.strip.add_controller(motion);
        let outside = gtk::GestureClick::new();
        outside.set_button(0);
        outside.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        outside.connect_pressed(move |_, _, x, y| {
            let Some(b) = weak.upgrade() else { return };
            let menu = &b.grouping.menu;
            if menu.header.get().is_none() {
                return;
            }
            let Some(win) = b.window.upgrade() else {
                return;
            };
            let point = gtk::graphene::Point::new(x as f32, y as f32);
            if ![b.strip.upcast_ref::<gtk::Widget>(), menu.panel.upcast_ref()]
                .iter()
                .any(|w| {
                    w.compute_bounds(&win)
                        .is_some_and(|r| r.contains_point(&point))
                })
            {
                b.hide_menu();
            }
        });
        self.window.upgrade().unwrap().add_controller(outside);
        let panel = &self.grouping.menu.panel;
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            if let Some(b) = weak.upgrade() {
                let m = &b.grouping.menu;
                if m.pressed.get().is_none() && b.grouping.drag.borrow().is_none() {
                    m.point(m.at(x, y));
                }
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(b) = weak.upgrade() {
                if b.grouping.drag.borrow().is_none() {
                    b.grouping.menu.point(None);
                }
            }
        });
        panel.add_controller(motion);
        let middle = gtk::GestureClick::new();
        middle.set_button(2);
        let weak = Rc::downgrade(self);
        // Do not unparent the pressed row while GTK still owns the button grab.
        middle.connect_released(move |_, _, x, y| {
            if let Some(b) = weak.upgrade() {
                let m = &b.grouping.menu;
                if let Some(i) = m.at(x, y) {
                    let id = m.rows.borrow()[i].id;
                    b.hide_menu();
                    b.close(id);
                }
            }
        });
        panel.add_controller(middle);
        // A second press on a row is distinct from the original header grab:
        // the user can still reorder members or pull a tab out of its group.
        let drag = gtk::GestureDrag::new();
        drag.set_button(1);
        drag.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        drag.connect_drag_begin(move |gesture, x, y| {
            let Some(b) = weak.upgrade() else { return };
            let m = &b.grouping.menu;
            let Some(i) = m.at(x, y) else { return };
            if m.rows.borrow()[i]
                .widget
                .last_child()
                .and_then(|w| w.compute_bounds(&m.panel))
                .is_some_and(|r| r.contains_point(&gtk::graphene::Point::new(x as f32, y as f32)))
            {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
            m.pressed.set(Some(i));
            m.point(Some(i));
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |gesture, dx, dy| {
            let Some(b) = weak.upgrade() else { return };
            let m = &b.grouping.menu;
            let Some(i) = m.pressed.get() else { return };
            let Some((x, y)) = gesture.start_point() else {
                return;
            };
            let (x, y) = (x + dx, y + dy);
            let target = m.at(x, y);
            if m.detached(x, y) {
                b.highlight(&m.list, "moving-out", "松开移出分组");
            } else {
                b.grouping.hint.set_visible(false);
            }
            m.mark(
                target.filter(|j| *j != i),
                if dy < 0. {
                    "insert-above"
                } else {
                    "insert-below"
                },
            );
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_end(move |gesture, dx, dy| {
            let Some(b) = weak.upgrade() else { return };
            let m = &b.grouping.menu;
            let Some(i) = m.pressed.take() else { return };
            let Some((x, y)) = gesture.start_point() else {
                return;
            };
            let (x, y) = (x + dx, y + dy);
            let target = m.at(x, y);
            if target == Some(i) && dx.hypot(dy) < 7. {
                m.point(Some(i));
                b.choose_member();
                return;
            }
            let id = m.rows.borrow()[i].id;
            let (dest, zone) = if m.detached(x, y) {
                (id, DropZone::Detach)
            } else if let Some(j) = target {
                (
                    m.rows.borrow()[j].id,
                    if j < i {
                        DropZone::Before
                    } else {
                        DropZone::After
                    },
                )
            } else {
                b.hide_menu();
                return;
            };
            b.hide_menu();
            let pinned = b.pin_path(id).is_some();
            let mut slots = b.slots(pinned);
            if tab_groups::move_tabs(&mut slots, Part::Tab(id), Part::Tab(dest), zone, 0) {
                b.commit_layout(pinned, slots);
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_cancel(move |_, _| {
            if let Some(b) = weak.upgrade() {
                b.grouping.menu.pressed.set(None);
            }
        });
        panel.add_controller(drag);
    }
}

#[cfg(test)]
mod tests {
    use super::Motion::*;
    #[test]
    fn jitter_and_diagonal_slide_do_not_start_sorting() {
        for (dx, dy, expected) in [
            (5., 4., Press),
            (0., 9., Slide),
            (18., 20., Slide),
            (-40., 4., Sort),
            (30., 100., Slide),
        ] {
            assert_eq!(super::Motion::classify(true, dx, dy), expected);
        }
    }
}
