//! Select existing GuideView controls, not cursor positions. All actions stay
//! in this Slint component, without a second UI or emulated pointer events.
use crate::input::{self, Direction, PadFrame, Rect};
use i_slint_core::accessibility::{AccessibilityAction, SupportedAccessibilityAction};
use i_slint_core::item_tree::ParentItemTraversalMode;
use i_slint_core::{
    item_tree::ItemRc,
    items::{Flickable, TextInput, TouchArea},
    lengths::LogicalRect,
    window::WindowInner,
};
use slint::Model;
use std::time::{Duration, Instant};

fn bounds(item: &ItemRc) -> LogicalRect {
    let mut r = item.geometry();
    r.origin = item.map_to_window(r.origin);
    r
}
struct Target {
    item: ItemRc,
    area: LogicalRect,
    list: Option<ItemRc>,
    editor: bool,
    person: Option<(i32, usize)>,
}
fn editor(item: &ItemRc) -> bool {
    let Some(parent) = item.parent_item(ParentItemTraversalMode::StopAtPopups) else {
        return false;
    };
    let mut next = parent.first_child();
    while let Some(node) = next {
        if node.downcast::<TextInput>().is_some() {
            return true;
        }
        next = node.next_sibling();
    }
    false
}
fn rect(r: LogicalRect) -> Rect {
    Rect::new(r.min_x(), r.min_y(), r.width(), r.height())
}
fn scan(window: &slint::Window, lists: &mut Vec<ItemRc>) -> Vec<Target> {
    fn visit(
        item: ItemRc,
        list: Option<&ItemRc>,
        out: &mut Vec<Target>,
        height: f32,
        lists: &mut Vec<ItemRc>,
    ) {
        let list = if item.downcast::<Flickable>().is_some() {
            if !item.is_visible() {
                return;
            }
            lists.push(item.clone());
            Some(&item)
        } else {
            list
        };
        if let Some(hit) = item.downcast::<TouchArea>() {
            let area = bounds(&item);
            if area.height() > height * 0.9 && item.is_visible() {
                // The game picker puts a full-card input shield before its controls.
                out.clear();
                lists.clear();
            } else if area.width() > 4.
                && area.height() > 4.
                && TouchArea::FIELD_OFFSETS
                    .enabled()
                    .apply_pin(hit.as_pin_ref())
                    .get()
                && (item.is_visible()
                    || list.is_some_and(|l| {
                        let v = bounds(l);
                        area.max_y() <= v.min_y() || area.min_y() >= v.max_y()
                    }))
            {
                out.push(Target {
                    item: item.clone(),
                    area,
                    list: list.cloned(),
                    editor: list.is_none() && editor(&item),
                    person: None,
                });
            }
        }
        let mut next = item.first_child();
        while let Some(child) = next {
            next = child.next_sibling();
            visit(child, list, out, height, lists);
        }
    }
    let mut out = Vec::new();
    if let Some(root) = WindowInner::from_pub(window).window_item_rc() {
        // A fresh model need not have seen a mouse event or rendered yet.
        i_slint_core::item_tree::ensure_item_tree_instantiated(root.item_tree());
        visit(root, None, &mut out, window.size().height as f32, lists);
    }
    out
}
impl Target {
    fn reveal(&self) -> Option<LogicalRect> {
        if let Some(list) = &self.list {
            let v = bounds(list);
            let area = self.area;
            let shift = (v.min_y() - area.min_y()).max(0.) + (v.max_y() - area.max_y()).min(0.);
            if shift != 0. {
                let f = list.downcast::<Flickable>()?;
                let y = Flickable::FIELD_OFFSETS
                    .content_y()
                    .apply_pin(f.as_pin_ref());
                let h = Flickable::FIELD_OFFSETS
                    .content_height()
                    .apply_pin(f.as_pin_ref())
                    .get()
                    .get();
                y.set(i_slint_core::lengths::LogicalLength::new(
                    (y.get().get() + shift).clamp((v.height() - h).min(0.), 0.),
                ));
            }
        }
        let r = bounds(&self.item);
        (self.item.is_visible()
            && self
                .list
                .as_ref()
                .is_none_or(|l| bounds(l).contains(r.center())))
        .then_some(r)
    }
}
fn targets(window: &slint::Window) -> Vec<Target> {
    scan(window, &mut Vec::new())
}
#[derive(Default, Clone, PartialEq, Eq)]
enum Page {
    #[default]
    Friends,
    Chat(i32),
    Inbox,
    Directory(i32),
    Recipient(i32),
    Profile,
    Party,
    Game(slint::SharedString),
}
#[derive(Default)]
pub(super) struct Navigation {
    previous: Option<Instant>,
    armed: bool,
    focus: Option<(ItemRc, LogicalRect)>,
    repeat: Option<(usize, Instant)>,
    stick: Option<usize>,
    page: Page,
    people: Vec<i32>,
    remembered: Option<(i32, usize)>,
    restore_friend: bool,
    prefer_editor: bool,
    roster_right: bool,
    refresh: bool,
}
#[derive(Debug, PartialEq)]
pub(super) enum Effect {
    Idle,
    Changed,
    Escape,
}
fn axis(value: f32) -> f32 {
    if !value.is_finite() || value.abs() <= input::SCROLL_DEADZONE {
        return 0.;
    }
    value.signum()
        * ((value.abs().min(1.) - input::SCROLL_DEADZONE) / (1. - input::SCROLL_DEADZONE)).powi(2)
}
pub(super) fn back(view: &super::GuideView) -> bool {
    if !view.get_game_request().is_empty() {
        if view.get_game_enabled() {
            view.invoke_game_pick(view.get_game_request(), -1);
        }
    } else if view.get_relationship_confirm_token() > 0 {
        view.invoke_confirm_relationship(view.get_relationship_confirm_token(), false);
    } else if view.get_profile_open() {
        view.invoke_close_profile();
    } else if view.get_recipient_visit() > 0 {
        view.invoke_cancel_new_chat(view.get_recipient_visit());
    } else if view.get_party_open() {
        view.invoke_show_party(false);
    } else if view.get_chat_open() {
        if !view.get_sending() {
            view.invoke_close_chat();
        }
    } else if view.get_inbox_open() {
        view.invoke_show_friends();
    } else if view.get_directory_index() > 0 {
        view.invoke_choose_directory(0);
    } else {
        return false;
    }
    true
}
impl Navigation {
    // Route changes are distinct from background presence, picture and message
    // updates. Never replay a press or open the keyboard merely by selecting.
    pub fn panel(&mut self, v: &super::GuideView) {
        let page = if !v.get_game_request().is_empty() {
            Page::Game(v.get_game_request())
        } else if v.get_profile_open() {
            Page::Profile
        } else if v.get_recipient_visit() > 0 {
            Page::Recipient(v.get_recipient_visit())
        } else if v.get_party_open() || v.get_inputs_open() {
            Page::Party
        } else if v.get_chat_open() {
            Page::Chat(v.get_peer().token)
        } else if v.get_inbox_open() {
            Page::Inbox
        } else if v.get_directory_index() > 0 {
            Page::Directory(v.get_directory_index())
        } else {
            Page::Friends
        };
        self.roster_right = v.get_roster_right();
        let people = if matches!(page, Page::Friends | Page::Chat(_))
            && !v.get_inbox_open()
            && v.get_directory_index() == 0
        {
            v.get_people().iter().map(|p| p.token).collect()
        } else {
            Vec::new()
        };
        let changed = page != self.page;
        if changed || people != self.people {
            self.invalidate();
            self.prefer_editor = matches!(page, Page::Chat(_) | Page::Recipient(_));
            self.restore_friend = page == Page::Friends && self.remembered.is_some();
        }
        self.people = people;
        self.page = page;
        self.refresh = true;
    }
    fn controls(&self, w: &slint::Window, lists: &mut Vec<ItemRc>) -> Vec<Target> {
        let mut all = scan(w, lists);
        if self.people.is_empty() {
            return all;
        }
        // Match a whole roster, never a partial or filtered set. Its primary
        // targets occupy the leading edge and its actions share their centre Y.
        for list in lists.iter() {
            let v = bounds(list);
            let rows: Vec<_> = all
                .iter()
                .filter(|t| {
                    t.list.as_ref() == Some(list)
                        && (t.area.min_x() - v.min_x()).abs() < 1.
                        && t.area.width() > v.width() * 0.35
                        && t.area.height() > 39.
                })
                .map(|t| t.area.center().y)
                .collect();
            if rows.len() != self.people.len() {
                continue;
            }
            let mut row = 0;
            for t in all.iter_mut().filter(|t| t.list.as_ref() == Some(list)) {
                while row < rows.len() && t.area.center().y > rows[row] + 2. {
                    row += 1;
                }
                if row < rows.len() && (rows[row] - t.area.center().y).abs() <= 2. {
                    // Disabled actions are absent, so enumeration order cannot
                    // distinguish the chat icon from the trailing plus/invite.
                    let col = if (t.area.min_x() - v.min_x()).abs() < 1. {
                        0
                    } else if v.max_x() - t.area.max_x() < 8. {
                        2
                    } else {
                        1
                    };
                    t.person = Some((self.people[row], col));
                }
            }
            break;
        }
        all
    }
    fn friend<'a>(&self, all: &'a [Target]) -> Option<&'a Target> {
        let (token, col) = self.remembered?;
        all.iter()
            .find(|t| t.person == Some((token, col)))
            .or_else(|| all.iter().find(|t| t.person == Some((token, 0))))
    }
    fn select(&mut self, chosen: Option<&Target>) -> Effect {
        let Some((t, r)) = chosen.and_then(|t| Some((t, t.reveal()?))) else {
            return Effect::Idle;
        };
        if let Some(person) = t.person {
            self.remembered = Some(person);
        }
        self.focus = Some((t.item.clone(), r));
        self.prefer_editor = false;
        self.restore_friend = false;
        self.refresh = false;
        Effect::Changed
    }
    pub fn typing(&mut self, s: &PadFrame, at: Instant) -> Effect {
        self.prefer_editor = true;
        self.focus = None;
        self.repeat = None;
        self.stick = None;
        let fresh = self
            .previous
            .replace(at)
            .is_some_and(|t| at.saturating_duration_since(t) < Duration::from_millis(150));
        let count = s.buttons.iter().filter(|b| **b).count();
        let leave = fresh && self.armed && count == 1 && (s.buttons[1] || s.buttons[9]);
        self.armed = count == 0;
        if leave {
            Effect::Escape
        } else {
            Effect::Idle
        }
    }
    pub fn invalidate(&mut self) {
        self.focus = None;
        self.stick = None;
        self.armed = false;
        self.repeat = None;
    }
    fn step(&mut self, dir: usize, window: &slint::Window) -> Effect {
        let all = self.controls(window, &mut Vec::new());
        let from = self
            .focus
            .as_ref()
            .and_then(|(id, _)| all.iter().find(|t| t.item == *id));
        let Some(current) = from else {
            let editor = self
                .prefer_editor
                .then(|| all.iter().find(|t| t.editor))
                .flatten();
            let friend = self.restore_friend.then(|| self.friend(&all)).flatten();
            let first = all.iter().filter(|t| t.item.is_visible()).min_by_key(|t| {
                (
                    t.list.is_none(),
                    t.area.min_y() as i32,
                    t.area.min_x() as i32,
                )
            });
            return self.select(editor.or(friend).or(first));
        };
        let direction = match dir {
            12 => Direction::Up,
            13 => Direction::Down,
            14 => Direction::Left,
            _ => Direction::Right,
        };
        let vertical = dir <= 13;
        let a = current.area;
        let mut group = Vec::new();
        let mut outside = Vec::new();
        for (i, t) in all.iter().enumerate() {
            if current.item == t.item {
                continue;
            }
            let b = t.area;
            let forward = match dir {
                12 => b.max_y() <= a.min_y() + 1.,
                13 => b.min_y() >= a.max_y() - 1.,
                14 => b.max_x() <= a.min_x() + 1.,
                _ => b.min_x() >= a.max_x() - 1.,
            };
            if !forward {
                continue;
            }
            if current.list == t.list && current.list.is_some() {
                group.push((i, rect(b)));
            } else if t.item.is_visible() {
                outside.push((i, rect(b)));
            }
        }
        let r = rect(a);
        let inside = if vertical {
            let adjacent = input::grid_navigation_target(r, &group, direction);
            adjacent.map(|i| {
                let Some((_, col)) = current.person else {
                    return i;
                };
                let Some((next, _)) = all[i].person else {
                    return i;
                };
                group
                    .iter()
                    .find_map(|(j, _)| (all[*j].person == Some((next, col))).then_some(*j))
                    .unwrap_or(i)
            })
        } else {
            input::navigation_target(r, &group, direction)
        };
        if let Some(i) = inside {
            return self.select(Some(&all[i]));
        }
        let editor = all.iter().find(|t| t.editor);
        if !vertical && matches!(self.page, Page::Chat(_)) {
            let toward_roster = (dir == 15) == self.roster_right;
            if current.person.is_some() && !toward_roster && editor.is_some() {
                return self.select(editor);
            }
            if current.editor
                && toward_roster
                && !outside.iter().any(|(i, _)| {
                    all[*i].list.is_none() && (all[*i].area.center().y - a.center().y).abs() < 4.
                })
            {
                let roster = self
                    .friend(&all)
                    .or_else(|| all.iter().find(|t| t.person.is_some()));
                if roster.is_some() {
                    return self.select(roster);
                }
            }
        }
        let next = input::navigation_target(r, &outside, direction)
            .or_else(|| input::navigation_beam(r, &outside, direction, true));
        // At a region boundary allow the nearest adjacent row, but do not
        // escape diagonally into a different list on a horizontal edge.
        let next = next.or_else(|| {
            if vertical && !matches!(self.page, Page::Chat(_)) {
                input::grid_navigation_target(r, &outside, direction)
            } else {
                None
            }
        });
        self.select(next.map(|i| &all[i]))
    }
    pub fn paint(&self, bytes: &mut [u8], w: u32, h: u32) {
        if let Some((_, r)) = &self.focus {
            let x0 = r.min_x().max(0.) as u32;
            let x1 = (r.max_x() as u32).min(w);
            let y0 = r.min_y().max(0.) as u32;
            let y1 = (r.max_y() as u32).min(h);
            for y in y0..y1 {
                for x in x0..x1 {
                    let edge = (x - x0).min(x1 - 1 - x).min(y - y0).min(y1 - 1 - y);
                    if edge < 3 {
                        let i = ((y * w + x) * 4) as usize;
                        bytes[i..i + 4].copy_from_slice(
                            &if edge == 2 { 0xff083422u32 } else { 0xff8affbd }.to_ne_bytes(),
                        );
                    }
                }
            }
        }
    }
    #[cfg(test)]
    pub fn selected(&self) -> Option<LogicalRect> {
        self.focus.as_ref().map(|(_, r)| *r)
    }
    fn activate(&mut self, window: &slint::Window) -> Effect {
        let Some((id, r)) = &self.focus else {
            return Effect::Idle;
        };
        let Some(t) = targets(window).into_iter().find(|t| {
            t.item == *id
                && t.area == *r
                && id.is_visible()
                && t.list
                    .as_ref()
                    .is_none_or(|l| bounds(l).contains(r.center()))
        }) else {
            self.invalidate();
            return Effect::Changed;
        };
        let mut ancestor = Some(t.item.clone());
        while let Some(node) = ancestor {
            if node
                .supported_accessibility_actions()
                .contains(SupportedAccessibilityAction::Default)
            {
                node.accessible_action(&AccessibilityAction::Default);
                return Effect::Changed;
            }
            ancestor = node.parent_item(ParentItemTraversalMode::StopAtPopups);
        }
        // Composer, peer header and recipient rows have only a clicked callback.
        if let Some(hit) = t.item.downcast::<TouchArea>() {
            TouchArea::FIELD_OFFSETS
                .clicked()
                .apply_pin(hit.as_pin_ref())
                .call(&());
        }
        Effect::Changed
    }
    fn scroll(&mut self, window: &slint::Window, distance: f32) -> Effect {
        let mut lists = Vec::new();
        let all = self.controls(window, &mut lists);
        let selected = self
            .focus
            .as_ref()
            .and_then(|(id, _)| all.iter().find(|t| t.item == *id));
        let list = selected
            .and_then(|t| t.list.as_ref())
            .or_else(|| {
                selected.and_then(|t| {
                    lists
                        .iter()
                        .filter(|l| {
                            let v = bounds(l);
                            v.min_x() <= t.area.center().x && v.max_x() >= t.area.center().x
                        })
                        .min_by_key(|l| (bounds(l).center().y - t.area.center().y).abs() as i32)
                })
            })
            .or_else(|| lists.first());
        let Some(list) = list else {
            return Effect::Idle;
        };
        let v = bounds(list);
        let f = list.downcast::<Flickable>().unwrap();
        let y = Flickable::FIELD_OFFSETS
            .content_y()
            .apply_pin(f.as_pin_ref());
        let h = Flickable::FIELD_OFFSETS
            .content_height()
            .apply_pin(f.as_pin_ref())
            .get()
            .get();
        let new = (y.get().get() + distance).clamp((v.height() - h).min(0.), 0.);
        if new == y.get().get() {
            return Effect::Idle;
        }
        y.set(i_slint_core::lengths::LogicalLength::new(new));
        Flickable::FIELD_OFFSETS
            .flicked()
            .apply_pin(f.as_pin_ref())
            .call(&());
        if selected.is_some_and(|t| t.list.is_none()) {
            return Effect::Changed;
        }
        let point = selected.map_or(v.center(), |t| t.area.center());
        self.focus = all
            .iter()
            .filter(|t| t.list.as_ref() == Some(list))
            .filter_map(|t| {
                let r = bounds(&t.item);
                let d = r.center() - point;
                (t.item.is_visible() && v.contains_rect(&r)).then_some((
                    d.square_length(),
                    t.item.clone(),
                    r,
                ))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, id, r)| (id, r));
        if let Some((id, _)) = &self.focus {
            if let Some(person) = all.iter().find(|t| t.item == *id).and_then(|t| t.person) {
                self.remembered = Some(person);
            }
        }
        Effect::Changed
    }
    pub fn input(
        &mut self,
        pad: &PadFrame,
        now: Instant,
        visible: bool,
        window: &slint::Window,
    ) -> Effect {
        let dt = self
            .previous
            .replace(now)
            .map(|p| now.saturating_duration_since(p))
            .unwrap_or_default();
        if dt > Duration::from_millis(150) || pad.buttons[16] {
            self.armed = false;
            self.repeat = None;
        }
        let b = pad.buttons;
        let count = b.iter().filter(|on| **on).count();
        let x = pad.left_x;
        let y = pad.left_y;
        if !x.is_finite() || !y.is_finite() {
            self.armed = false;
            return Effect::Idle;
        }
        let threshold = if self.stick.is_some() {
            0.38
        } else {
            input::DEADZONE
        };
        self.stick = if x.abs().max(y.abs()) < threshold {
            None
        } else if self.stick.is_some_and(|d| {
            if d <= 13 {
                y.abs() >= 0.38 && x.abs() < y.abs() + 0.16
            } else {
                x.abs() >= 0.38 && y.abs() < x.abs() + 0.16
            }
        }) {
            Some(if self.stick.unwrap() <= 13 {
                if y < 0. {
                    12
                } else {
                    13
                }
            } else if x < 0. {
                14
            } else {
                15
            })
        } else if x.abs() > y.abs() {
            Some(if x < 0. { 14 } else { 15 })
        } else {
            Some(if y < 0. { 12 } else { 13 })
        };
        let direction = (12..16).find(|i| b[*i]).or(self.stick);
        let scroll = axis(pad.right_y);
        let inner = WindowInner::from_pub(window);
        let popup = !inner.active_popups().is_empty();
        if popup {
            self.focus = None;
        }
        if visible && !popup && self.refresh {
            self.refresh = false;
            if let Some((id, old)) = &self.focus {
                let all = self.controls(window, &mut Vec::new());
                if let Some(t) = all.iter().find(|t| t.item == *id) {
                    if t.area != *old {
                        self.armed = false;
                        return self.select(Some(t));
                    }
                } else {
                    self.invalidate();
                    self.restore_friend = self.page == Page::Friends;
                    self.prefer_editor = matches!(self.page, Page::Chat(_));
                }
            }
        }
        if count == 0 && direction.is_none() && scroll == 0. {
            self.armed = true;
            self.repeat = None;
            if self.focus.is_none() && visible && !popup {
                return self.step(13, window);
            }
            return Effect::Idle;
        }
        if !self.armed {
            return Effect::Idle;
        }
        if count > 1 || b[..12].iter().any(|b| *b) || b[16] {
            self.armed = false;
            if count != 1 || direction.is_some() || scroll != 0. {
                return Effect::Idle;
            }
            if popup && (b[0] || b[1] || b[9]) {
                if visible {
                    inner.close_top_popup();
                    return Effect::Changed;
                }
                return Effect::Idle;
            }
            if b[1] || b[9] {
                return Effect::Escape;
            }
            if b[0] && visible {
                return self.activate(window);
            }
            return Effect::Idle;
        }
        if !visible {
            return Effect::Idle;
        }
        if scroll != 0. {
            if popup {
                return Effect::Idle;
            }
            return self.scroll(window, -scroll * dt.as_secs_f32().min(0.04) * 720.);
        }
        if let Some(dir) = direction {
            let held = self.repeat.filter(|(d, _)| *d == dir);
            if held.is_some_and(|(_, until)| now < until) {
                return Effect::Idle;
            }
            self.repeat = Some((
                dir,
                now + if held.is_some() {
                    input::REPEAT_NEXT
                } else {
                    input::REPEAT_FIRST
                },
            ));
            if popup {
                use slint::platform::{Key, WindowEvent};
                let key = if dir == 12 {
                    Key::UpArrow
                } else if dir == 13 {
                    Key::DownArrow
                } else {
                    return Effect::Idle;
                };
                window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
                window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
                return Effect::Changed;
            }
            return self.step(dir, window);
        }
        Effect::Idle
    }
}
