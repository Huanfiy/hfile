use super::{Browser, Page, PageState};
use crate::session::{Owner, Session, TabSnapshot};
use crate::tab_groups::{self, Group, Slot};
use gtk4::{self as gtk, glib, prelude::*};
use std::{cell::RefCell, collections::VecDeque, path::PathBuf, rc::Rc, time::Duration};

const CLOSED_LIMIT: usize = 20;

struct Closed {
    id: u64,
    position: usize,
    saved: TabSnapshot,
    // Surviving neighbour lets undo rebuild a two-tab group that dissolved.
    peer: Option<(u64, bool, Rc<Group>)>,
}

pub(super) struct Workspace {
    owner: Option<Owner>,
    timer: RefCell<Option<glib::SourceId>>,
    closed: RefCell<VecDeque<Closed>>,
}

impl Workspace {
    pub(super) fn new(owner: Option<Owner>) -> Self {
        Self {
            owner,
            timer: RefCell::default(),
            closed: RefCell::default(),
        }
    }

    pub(super) fn remember_closed(&self, pages: &[Page], index: usize) {
        let page = &pages[index];
        let position = pages[..index].iter().filter(|p| p.pin.is_none()).count();
        let peer = page
            .group
            .as_ref()
            .filter(|_| page.pin.is_none())
            .and_then(|group| {
                [index.checked_sub(1), Some(index + 1)]
                    .into_iter()
                    .flatten()
                    .find_map(|i| {
                        let p = pages.get(i)?;
                        Rc::ptr_eq(p.group.as_ref()?, group)
                            .then(|| (p.id, i < index, group.clone()))
                    })
            });
        self.push_closed(Closed {
            id: page.id,
            position,
            saved: page.snapshot().unwrap(),
            peer,
        });
    }

    fn push_closed(&self, entry: Closed) {
        let mut closed = self.closed.borrow_mut();
        closed.push_front(entry);
        closed.truncate(CLOSED_LIMIT);
    }

    fn cancel_timer(&self) {
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
    }
}

impl Page {
    pub(super) fn snapshot(&self) -> Option<TabSnapshot> {
        let mut saved = match &self.state {
            PageState::Bookmark => return None,
            PageState::Pending(saved) => saved.clone(),
            PageState::Loaded(tab) => tab.snapshot(),
        };
        saved.pin = self.pin.clone();
        Some(saved)
    }
}

impl Browser {
    fn session_owner(&self) -> Option<&Owner> {
        self.workspace
            .owner
            .as_ref()
            .filter(|_| self.state.config.borrow().restore_session)
    }

    pub(super) fn start_workspace(self: &Rc<Self>, dir: PathBuf) {
        if let Some(owner) = self.session_owner() {
            match owner.load() {
                Ok(Some(session)) => {
                    let mut active = 0;
                    let mut ordinary = Vec::new();
                    for (index, saved) in session.tabs.into_iter().enumerate() {
                        let regular = saved.pin.is_none();
                        let id = self.insert_tab(saved, None);
                        if regular {
                            ordinary.push(Slot { id, group: None });
                        }
                        if index == session.active {
                            active = id;
                        }
                    }
                    tab_groups::restore(&mut ordinary, &session.groups);
                    let mut pages = self.pages.borrow_mut();
                    for slot in ordinary {
                        pages.iter_mut().find(|p| p.id == slot.id).unwrap().group = slot.group;
                    }
                    drop(pages);
                    self.activate(active);
                    return;
                }
                Ok(None) => (),
                Err(e) => self.notify(&format!("无法恢复会话：{e}")),
            }
        }
        if let Some(id) = self.pin_id(&dir) {
            self.activate(id);
        } else {
            self.open(dir);
        }
    }

    // Position counts ordinary tabs only; the current bookmark order always wins.
    // If the pin disappeared or has been reopened, keep its old work as a normal tab.
    pub(super) fn insert_tab(
        self: &Rc<Self>,
        mut saved: TabSnapshot,
        position: Option<usize>,
    ) -> u64 {
        let mut pages = self.pages.borrow_mut();
        if let Some(root) = saved.pin.take() {
            if let Some(page) = pages
                .iter_mut()
                .find(|p| p.pin.as_ref() == Some(&root) && !p.is_open())
            {
                page.state = PageState::Pending(saved);
                return page.id;
            }
        }
        let mut page = self.new_page(None);
        let id = page.id;
        page.state = PageState::Pending(saved);
        page.update();
        let index = position.map_or(pages.len(), |pos| {
            let pins = pages.iter().take_while(|p| p.pin.is_some()).count();
            let mut i = (pins + pos).min(pages.len());
            // A new group may now straddle the archived gap. Never split it.
            while i > 0 && i < pages.len() && pages[i].slot().same_group(&pages[i - 1].slot()) {
                i += 1;
            }
            i
        });
        pages.insert(index, page);
        id
    }

    pub(super) fn reopen_closed(self: &Rc<Self>) {
        let Some(Closed {
            id: old_id,
            position,
            saved,
            peer,
        }) = self.workspace.closed.borrow_mut().pop_front()
        else {
            self.notify("没有可恢复的标签页");
            return;
        };
        let id = self.insert_tab(saved, Some(position));
        // Reopening allocates a fresh ID. Older undo entries can still refer to
        // this neighbour when multiple members were closed consecutively.
        for entry in self.workspace.closed.borrow_mut().iter_mut() {
            if let Some((peer, _, _)) = &mut entry.peer {
                if *peer == old_id {
                    *peer = id;
                }
            }
        }
        if let Some((peer, after, group)) = peer {
            let mut pages = self.pages.borrow_mut();
            if pages.iter().any(|p| {
                p.id == peer
                    && p.pin.is_none()
                    && p.group.as_ref().is_none_or(|g| Rc::ptr_eq(g, &group))
            }) {
                let i = pages.iter().position(|p| p.id == id).unwrap();
                let mut page = pages.remove(i);
                let j = pages.iter().position(|p| p.id == peer).unwrap();
                pages[j].group = Some(group.clone());
                page.group = Some(group);
                pages.insert(j + usize::from(after), page);
            }
        }
        self.activate(id);
    }

    pub(super) fn schedule_save(self: &Rc<Self>) {
        self.workspace.cancel_timer();
        if self.session_owner().is_none() {
            return;
        }
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(Duration::from_millis(500), move || {
            if let Some(browser) = weak.upgrade() {
                browser.workspace.timer.take();
                browser.save_workspace();
            }
        });
        self.workspace.timer.replace(Some(timer));
    }

    pub(super) fn save_workspace(self: &Rc<Self>) {
        self.workspace.cancel_timer();
        let Some(owner) = self.session_owner() else {
            return;
        };
        let mut tabs = Vec::new();
        let mut active = 0;
        for page in self.pages.borrow().iter() {
            if page.id == self.active.get() {
                active = tabs.len();
            }
            if let Some(saved) = page.snapshot() {
                tabs.push(saved);
            }
        }
        let groups = tab_groups::spans(&self.slots(false));
        if let Err(e) = owner.save(&Session {
            active,
            tabs,
            groups,
        }) {
            eprintln!("无法保存会话：{e}");
            self.notify(&format!("无法保存会话：{e}"));
        }
    }

    pub(super) fn toggle_restore(self: &Rc<Self>, button: &gtk::CheckButton) {
        let enabled = button.is_active();
        if self.state.config.borrow().restore_session == enabled {
            return;
        }
        let result = self.state.config.borrow_mut().set_restore_session(enabled);
        if let Err(e) = result {
            button.set_active(!enabled);
            self.notify(&format!("无法保存会话设置：{e}"));
            return;
        }
        self.schedule_save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_window_undo_is_local_bounded_and_newest_first() {
        let workspace = Workspace::new(None);
        for n in 0..25 {
            workspace.push_closed(Closed {
                id: n as u64,
                position: n,
                saved: TabSnapshot::new(format!("/{n}").into(), &[], &[]),
                peer: None,
            });
        }
        let closed = workspace.closed.into_inner();
        assert_eq!(closed.len(), 20);
        assert_eq!(closed.front().unwrap().position, 24);
        assert_eq!(closed.back().unwrap().position, 5);
    }
}
