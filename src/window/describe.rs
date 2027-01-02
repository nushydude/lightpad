//! Describes the painted parts of a window to screen readers, and presses them for those.

use super::*;
use crate::accessibility::{self, Element, Role, Tree};

/// The elements that others are in.
const MENU: u64 = 1;
const TABS: u64 = 2;
const BANNER: u64 = 3;
const STATUS: u64 = 4;

/// What a part does, for its key. Tabs add their ID, so they keep their key when they move.
fn kind(hit: Hit) -> Option<u64> {
    Some(match hit {
        Hit::None | Hit::PreviewDivider => return None,
        Hit::Menu(menu) => 16 + menu as u64,
        Hit::ParseBadge => 32,
        Hit::FormatBtn => 33,
        Hit::LanguageBtn => 34,
        Hit::Update => 35,
        Hit::New => 36,
        Hit::Tab(_) => 37,
        Hit::Close(_) => 38,
        Hit::TabsOverflow => 39,
        Hit::CancelOp => 40,
        Hit::ViewPrev => 41,
        Hit::ViewNext => 42,
        Hit::ViewJump => 43,
        Hit::ViewPretty => 44,
        Hit::ViewWrap => 45,
        Hit::ConflictReload => 46,
        Hit::ConflictSaveCopy => 47,
        Hit::ConflictKeep => 48,
        Hit::ExternalReload => 49,
        Hit::ExternalKeep => 50,
        Hit::RecoveryDismiss => 51,
        Hit::RecoveryDiscard => 52,
        Hit::RecoveryOpen => 53,
        Hit::StatusInfo => 54,
        Hit::StatusEncoding => 55,
        Hit::StatusEol => 56,
        Hit::StatusZoom => 57,
    })
}

fn group(hit: Hit) -> u64 {
    match hit {
        Hit::Menu(_) | Hit::ParseBadge | Hit::FormatBtn | Hit::LanguageBtn | Hit::Update => MENU,
        Hit::New | Hit::Tab(_) | Hit::Close(_) | Hit::TabsOverflow => TABS,
        Hit::StatusInfo | Hit::StatusEncoding | Hit::StatusEol | Hit::StatusZoom => STATUS,
        _ => BANNER,
    }
}

impl App {
    fn element_key(&self, win_idx: usize, hit: Hit) -> Option<u64> {
        let tab = match hit {
            Hit::Tab(pos) | Hit::Close(pos) => self.windows[win_idx].tabs.get(pos)?.id,
            _ => 0,
        };
        Some(kind(hit)? | tab << 8)
    }

    fn element_name(&self, win_idx: usize, hit: Hit, snap: &WindowChromeSnapshot) -> String {
        let window = &self.windows[win_idx];
        let tab = |pos: usize| {
            let tab = &window.tabs[pos];
            let mut name = tab.label.clone();
            if tab.dirty() {
                name += ", unsaved";
            }
            if tab.pinned {
                name += ", pinned";
            }
            if tab.is_read_only() {
                name += ", read-only";
            }
            name
        };
        let format = window.selected().map(|tab| tab.format);
        match hit {
            Hit::None | Hit::PreviewDivider => String::new(),
            Hit::Menu(menu) => menu.label().into(),
            Hit::ParseBadge => snap.parse_badge.text().unwrap_or_default().to_owned(),
            Hit::FormatBtn => "Format document".into(),
            Hit::LanguageBtn => format!("Language: {}", snap.language_label),
            Hit::Update => self
                .available_update
                .as_ref()
                .map(|info| format!("Install update {}", info.version))
                .or_else(|| {
                    self.pending_relaunch_exe
                        .as_ref()
                        .map(|_| "Restart to finish update".to_string())
                })
                .unwrap_or_default(),
            Hit::New => "New tab".into(),
            Hit::Tab(pos) => tab(pos),
            Hit::Close(pos) => format!("Close {}", window.tabs[pos].label),
            Hit::TabsOverflow => "All tabs".into(),
            Hit::CancelOp => "Cancel".into(),
            Hit::ViewPrev => "Previous page".into(),
            Hit::ViewNext => "Next page".into(),
            Hit::ViewJump => "Jump to position".into(),
            Hit::ViewPretty => match snap.banner_kind {
                BannerKind::LargeFile { pretty: true, .. } => "Pretty view, on".into(),
                BannerKind::LargeFile { pretty: false, .. } => "Pretty view, off".into(),
                _ => "Pretty view".into(),
            },
            Hit::ViewWrap => match snap.banner_kind {
                BannerKind::LargeFile { wrap: true, .. } => "Word wrap, on".into(),
                BannerKind::LargeFile { wrap: false, .. } => "Word wrap, off".into(),
                _ => "Word wrap".into(),
            },
            Hit::ConflictReload => "Reload from disk".into(),
            Hit::ConflictSaveCopy => "Save a copy".into(),
            Hit::ConflictKeep => "Keep editing".into(),
            Hit::ExternalReload => "Reload".into(),
            Hit::ExternalKeep => match snap.banner_kind {
                BannerKind::ExternalChanged {
                    opens_file: true, ..
                } => "Open file".into(),
                _ => "Keep current".into(),
            },
            Hit::RecoveryDismiss => "Dismiss".into(),
            Hit::RecoveryDiscard => "Discard old drafts".into(),
            Hit::RecoveryOpen => "Open drafts".into(),
            Hit::StatusInfo => snap.status.clone(),
            Hit::StatusEncoding => format!("Encoding: {}", format.map_or("", |f| f.label())),
            Hit::StatusEol => format!("Line endings: {}", format.map_or("", |f| f.eol_label())),
            Hit::StatusZoom => format!("Zoom: {}", snap.zoom_str),
        }
    }

    pub(super) fn describe(&self, win_idx: usize) -> Tree {
        let snap = self.windows[win_idx].chrome_snapshot(self.installing_update);
        self.describe_with_snapshot(win_idx, &snap)
    }

    pub(super) fn describe_with_snapshot(
        &self,
        win_idx: usize,
        snap: &WindowChromeSnapshot,
    ) -> Tree {
        let window = &self.windows[win_idx];
        let parts = self.hit_areas(win_idx, snap);
        let mut tree = Tree {
            focus: window
                .banner
                .focus
                .and_then(|hit| self.element_key(win_idx, hit)),
            news: [String::new(), window.notice.clone()],
            ..Tree::default()
        };
        let banner = snap.banner_label.clone().unwrap_or_default();
        let following_large = matches!(snap.banner_kind, BannerKind::LargeFile { .. })
            && window.selected().is_some_and(|t| t.follow.active.is_some());
        // Progress and live-following banners would be read out continuously.
        if !matches!(snap.banner_kind, BannerKind::Progress(_)) && !following_large {
            tree.news[0].clone_from(&banner);
        }
        let groups = [
            (MENU, Role::MenuBar, "Application"),
            (TABS, Role::Tabs, "Open tabs"),
            (BANNER, Role::Group, &banner),
            (STATUS, Role::StatusBar, "Status"),
        ];
        for (key, role, name) in groups {
            let inside: Vec<_> = parts.iter().filter(|(hit, _)| group(*hit) == key).collect();
            let mut around = inside
                .iter()
                .map(|(_, r)| [r.left, r.top, r.right, r.bottom])
                .reduce(|a, b| {
                    [
                        a[0].min(b[0]),
                        a[1].min(b[1]),
                        a[2].max(b[2]),
                        a[3].max(b[3]),
                    ]
                });
            if key == BANNER && !banner.is_empty() {
                let top = window.chrome.top();
                let bottom = top + window.chrome.banner_height();
                around = Some([0, top, client(window.hwnd).right, bottom]);
            }
            let mut group_name = std::borrow::Cow::Borrowed(name);
            if key == STATUS
                && !snap.status.is_empty()
                && (around.is_none() || snap.status_is_error)
            {
                if around.is_none() {
                    let cl = client(window.hwnd);
                    let bottom_h = window.chrome.bottom();
                    if bottom_h > 0 && cl.bottom >= bottom_h {
                        around = Some([0, cl.bottom - bottom_h, cl.right, cl.bottom]);
                    }
                }
                if snap.status_is_error || inside.is_empty() {
                    group_name = std::borrow::Cow::Owned(format!("Status: {}", snap.status));
                }
            }
            let Some(area) = around else {
                continue;
            };
            tree.elements.push(Element {
                key,
                parent: 0,
                role,
                name: group_name.into_owned(),
                area,
                selected: false,
                focusable: false,
            });
            for &&(hit, r) in &inside {
                let Some(part) = self.element_key(win_idx, hit) else {
                    continue;
                };
                tree.elements.push(Element {
                    key: part,
                    parent: key,
                    role: match hit {
                        Hit::Menu(_) => Role::MenuItem,
                        Hit::Tab(_) => Role::Tab,
                        _ => Role::Button,
                    },
                    name: self.element_name(win_idx, hit, snap),
                    area: [r.left, r.top, r.right, r.bottom],
                    selected: hit == Hit::Tab(window.active),
                    focusable: key == BANNER,
                });
            }
        }
        tree
    }

    /// Keeps the description up to date once somebody has asked for it.
    pub(super) fn describe_if_wanted(&self, win_idx: usize, snap: &WindowChromeSnapshot) {
        let hwnd = self.windows[win_idx].hwnd;
        if accessibility::wanted(hwnd) {
            accessibility::show(hwnd, self.describe_with_snapshot(win_idx, snap));
        }
    }

    /// Presses the part with this key, if it is still there.
    pub(super) fn press_element(&mut self, win_idx: usize, key: u64) {
        let hwnd = self.windows[win_idx].hwnd;
        if unsafe { IsWindowEnabled(hwnd) } == 0 {
            return;
        }
        let window = &self.windows[win_idx];
        let snap = window.chrome_snapshot(self.installing_update);
        let found = self
            .hit_areas(win_idx, &snap)
            .into_iter()
            .find(|&(hit, _)| self.element_key(win_idx, hit) == Some(key));
        match found {
            Some((Hit::Tab(pos), _)) => self.windows[win_idx].activate(pos),
            Some((_, r)) => {
                let (x, y) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
                self.on_button(win_idx, hwnd, WM_LBUTTONDOWN, x, y);
            }
            None => {}
        }
    }
}
