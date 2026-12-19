//! Each side of the bookmark divider is a flat ordered list. A group is a
//! contiguous run sharing one identity, even if two names and colors match.
use serde::{Deserialize, Serialize};
use std::{ops::Range, rc::Rc};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub name: String,
    pub color: u8,
    pub folded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub start: usize,
    pub len: usize,
    #[serde(flatten)]
    pub group: Group,
}

// Stable page IDs belong to one window only. Persist offsets into pinned_paths
// or the ordered ordinary tabs, never paths (ordinary tabs may be duplicates).
#[derive(Clone)]
pub struct Slot {
    pub id: u64,
    pub group: Option<Rc<Group>>,
}

impl Slot {
    pub fn same_group(&self, other: &Self) -> bool {
        self.group
            .as_ref()
            .zip(other.group.as_ref())
            .is_some_and(|(a, b)| Rc::ptr_eq(a, b))
    }
}

pub fn runs(slots: &[Slot]) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start >= slots.len() {
            return None;
        }
        let first = start;
        start += 1;
        while start < slots.len() && slots[first].same_group(&slots[start]) {
            start += 1;
        }
        Some(first..start)
    })
}

pub fn spans(slots: &[Slot]) -> Vec<Span> {
    runs(slots)
        .filter(|r| r.len() >= 2)
        .map(|r| Span {
            start: r.start,
            len: r.len(),
            group: (**slots[r.start].group.as_ref().unwrap()).clone(),
        })
        .collect()
}

pub fn restore(slots: &mut [Slot], saved: &[Span]) {
    let mut end = 0;
    for span in saved {
        if span.len < 2 || span.start < end || span.start.saturating_add(span.len) > slots.len() {
            continue;
        }
        end = span.start + span.len;
        let group = Rc::new(span.group.clone());
        for s in &mut slots[span.start..end] {
            s.group = Some(group.clone());
        }
    }
}

pub fn remove_pin(groups: &mut Vec<Span>, index: usize) {
    groups.retain_mut(|s| {
        if index < s.start {
            s.start -= 1;
        } else if index - s.start < s.len {
            s.len -= 1;
        }
        s.len >= 2
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Tab(u64),
    Header(u64),
}
impl Part {
    pub fn id(self) -> u64 {
        match self {
            Self::Tab(id) | Self::Header(id) => id,
        }
    }
    pub fn header(self) -> bool {
        matches!(self, Self::Header(_))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropZone {
    Before,
    After,
    Join,
    Detach,
}

pub fn move_tabs(
    slots: &mut Vec<Slot>,
    source: Part,
    target: Part,
    zone: DropZone,
    color: u8,
) -> bool {
    let Some(src) = slots.iter().position(|s| s.id == source.id()) else {
        return false;
    };
    let Some(dst) = slots.iter().position(|s| s.id == target.id()) else {
        return false;
    };
    let block = |i| runs(slots).find(|r| r.contains(&i)).unwrap();
    let from = if source.header() {
        block(src)
    } else {
        src..src + 1
    };
    let to = block(dst);
    let same = slots[src].same_group(&slots[dst]);
    if source.header() && (same || matches!(zone, DropZone::Join | DropZone::Detach)) {
        return false;
    }
    let mut group = None;
    let at = match zone {
        DropZone::Detach => {
            if slots[src].group.is_none() {
                return false;
            }
            block(src).end
        }
        DropZone::Join => {
            if same || src == dst {
                return false;
            }
            if slots[dst].group.is_none() {
                slots[dst].group = Some(Rc::new(Group {
                    name: "新分组".into(),
                    color,
                    folded: false,
                }));
            }
            if slots[dst].group.as_ref().is_some_and(|g| g.folded) {
                let mut expanded = (**slots[dst].group.as_ref().unwrap()).clone();
                expanded.folded = false;
                let expanded = Rc::new(expanded);
                for slot in &mut slots[to.clone()] {
                    slot.group = Some(expanded.clone());
                }
            }
            group = slots[dst].group.clone();
            if target.header() {
                to.end
            } else {
                dst + 1
            }
        }
        DropZone::Before | DropZone::After => {
            let after = zone == DropZone::After;
            if source.header() || target.header() {
                if after {
                    to.end
                } else {
                    to.start
                }
            } else {
                if src == dst {
                    return false;
                }
                let gap = dst + usize::from(after);
                if same || (gap > to.start && gap < to.end) {
                    group = slots[dst].group.clone();
                }
                gap
            }
        }
    };
    let index = if at >= from.end { at - from.len() } else { at };
    let mut moved: Vec<_> = slots.drain(from).collect();
    if !source.header() {
        moved[0].group = group;
    }
    slots.splice(index..index, moved);
    dissolve_singles(slots);
    true
}

pub fn dissolve_singles(slots: &mut [Slot]) {
    for i in 0..slots.len() {
        if slots[i].group.is_some()
            && !(i > 0 && slots[i].same_group(&slots[i - 1]))
            && !(i + 1 < slots.len() && slots[i].same_group(&slots[i + 1]))
        {
            slots[i].group = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DropZone::*, Part::*, *};

    fn tabs() -> Vec<Slot> {
        (1..=5).map(|id| Slot { id, group: None }).collect()
    }

    fn ids(slots: &[Slot]) -> Vec<u64> {
        slots.iter().map(|s| s.id).collect()
    }

    #[test]
    fn group_move_never_splits_the_target_and_preserves_member_order() {
        let mut v = tabs();
        move_tabs(&mut v, Tab(2), Tab(1), Join, 0);
        move_tabs(&mut v, Tab(4), Tab(3), Join, 0);
        move_tabs(&mut v, Header(1), Tab(3), After, 0);
        assert_eq!(ids(&v), [3, 4, 1, 2, 5]);
        let saved = spans(&v);
        assert_eq!(saved.len(), 2);
        let mut restored = tabs();
        restore(&mut restored, &saved);
        assert_eq!(spans(&restored), saved);
        assert!(!restored[1].same_group(&restored[2]));
    }

    #[test]
    fn move_between_groups_reorder_and_detach_dissolve_singletons() {
        let mut v = tabs();
        move_tabs(&mut v, Tab(2), Tab(1), Join, 0);
        move_tabs(&mut v, Tab(4), Tab(3), Join, 1);
        move_tabs(&mut v, Tab(1), Header(3), Join, 0);
        assert_eq!(ids(&v), [2, 3, 4, 1, 5]);
        assert!(v[0].group.is_none());
        move_tabs(&mut v, Tab(1), Tab(3), Before, 0);
        assert_eq!(ids(&v), [2, 1, 3, 4, 5]);
        assert_eq!(spans(&v)[0].len, 3);
        move_tabs(&mut v, Tab(3), Tab(3), Detach, 0);
        assert_eq!(ids(&v), [2, 1, 4, 3, 5]);
        assert_eq!(spans(&v)[0].len, 2);
        assert!(v[3].group.is_none());
    }

    #[test]
    fn unpin_updates_later_offsets_and_folded_group_accepts_a_tab() {
        let mut v = tabs();
        move_tabs(&mut v, Tab(2), Tab(1), Join, 0);
        move_tabs(&mut v, Tab(4), Tab(3), Join, 1);
        let mut saved = spans(&v);
        remove_pin(&mut saved, 1);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].start, 1);
        saved[0].group.folded = true;
        let mut v = tabs();
        restore(&mut v, &saved);
        move_tabs(&mut v, Tab(5), Header(2), Join, 0);
        assert_eq!(ids(&v), [1, 2, 3, 5, 4]);
        assert_eq!(spans(&v)[0].len, 3);
        assert!(!spans(&v)[0].group.folded);
    }
}
