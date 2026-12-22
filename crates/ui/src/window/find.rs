//! Native search controls and the ordered subset shared by paint and input.
use super::*;
use crate::model::{TorrentRow, UiState};
use windows::Win32::Foundation::{HINSTANCE, RECT};
use windows::Win32::UI::Controls::{EM_SETCUEBANNER, EM_SETSEL};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT;

pub(super) const FIND: i32 = 1061;
const QUERY: i32 = 3200;
const STATE: i32 = 3201;
const COUNT: i32 = 3202;
const CLEAR: i32 = 3203;
const FILE: i32 = 3204;
const LINK: i32 = 3205;
const INFO: i32 = 3206;
pub(super) const CONTROLS: [i32; 7] = [QUERY, STATE, COUNT, CLEAR, FILE, LINK, INFO];
const HEIGHT: i32 = 34;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Visibility {
    open: bool,
    empty: bool,
    clear: bool,
    selected: bool,
}

#[derive(Default)]
pub(super) struct View {
    pub loaded: bool,
    /// Rebuilt before dispatching input after every snapshot or query change.
    pub indices: Vec<usize>,
    open: bool,
    query: String,
    group: usize,
    last_layout: Option<Visibility>,
    count: String,
    info: String,
}
impl View {
    #[cfg(test)]
    pub fn with_rows(n: usize) -> Self {
        Self {
            indices: (0..n).collect(),
            loaded: true,
            ..Default::default()
        }
    }
    fn matches(&self, row: &TorrentRow) -> bool {
        let state = match self.group {
            1 => matches!(row.state, UiState::Downloading | UiState::Metadata),
            2 => row.state == UiState::Seeding,
            3 => row.state == UiState::Paused,
            4 => row.state == UiState::Error,
            _ => true,
        };
        state && (self.query.is_empty() || row.name.to_lowercase().contains(&self.query))
    }
}
impl AppState {
    pub fn visible_rows(&self) -> impl Iterator<Item = &TorrentRow> {
        self.view.indices.iter().map(|&i| &self.model.torrents[i])
    }
    pub fn refilter(&mut self) {
        self.view.indices.clear();
        for (i, row) in self.model.torrents.iter().enumerate() {
            if self.view.matches(row) {
                self.view.indices.push(i);
            }
        }
        if self.selected.is_empty() && self.anchor.is_none() && self.hover.is_none() {
            return;
        }
        // Most snapshots have zero or one selection. Avoid constructing
        // a second index of the library for those.
        if self.selected.len() <= 1 {
            let contains = |id: &i64| {
                self.view
                    .indices
                    .iter()
                    .any(|&i| self.model.torrents[i].id == *id)
            };
            self.selected.retain(contains);
            self.anchor = self.anchor.filter(contains);
            self.hover = self.hover.filter(contains);
            return;
        }
        let ids: std::collections::HashSet<_> = self.visible_rows().map(|r| r.id).collect();
        self.selected.retain(|id| ids.contains(id));
        self.anchor = self.anchor.filter(|id| ids.contains(id));
        self.hover = self.hover.filter(|id| ids.contains(id));
    }
    pub fn top(&self, dpi: i32) -> i32 {
        layout::rows_top(dpi)
            + if self.view.open {
                scale(HEIGHT, dpi)
            } else {
                0
            }
    }
    pub fn pane(&self, rc: RECT, dpi: i32) -> RECT {
        let mut pane = layout::details_bounds(rc, dpi);
        if self.selected.is_empty() {
            pane.top = pane.bottom
                - scale(
                    if self.model.torrents.is_empty() {
                        DETAILS_TAB_HEIGHT
                    } else {
                        60
                    },
                    dpi,
                );
        }
        pane.top = pane
            .top
            .max(self.top(dpi) + scale(2 * layout::ROW_H, dpi))
            .min(pane.bottom);
        pane
    }
    pub fn content(&self, pane: RECT, dpi: i32) -> RECT {
        let mut area = layout::details_content(pane, dpi);
        if !self.selected.is_empty() {
            area.top = (area.top + scale(24, dpi)).min(area.bottom);
        }
        area
    }
    fn visibility(&self) -> Visibility {
        Visibility {
            open: self.view.open,
            empty: self.view.loaded && self.model.torrents.is_empty(),
            clear: self.view.open
                && self.view.indices.is_empty()
                && !self.model.torrents.is_empty(),
            selected: !self.selected.is_empty(),
        }
    }
}
pub fn top(st: St, dpi: i32) -> i32 {
    // SAFETY: pure read under St's invariant.
    unsafe { (*st.0).top(dpi) }
}
pub fn create(hwnd: HWND, instance: HINSTANCE) {
    for (id, class, title, style) in [
        (
            QUERY,
            w!("EDIT"),
            w!(""),
            WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        ),
        (
            STATE,
            w!("COMBOBOX"),
            w!(""),
            WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        ),
        (COUNT, w!("STATIC"), w!(""), WINDOW_STYLE(0)),
        (CLEAR, w!("BUTTON"), w!("Clear filters"), WINDOW_STYLE(0)),
        (
            FILE,
            w!("BUTTON"),
            w!("Add file… (Ctrl+O)"),
            WINDOW_STYLE(0),
        ),
        (
            LINK,
            w!("BUTTON"),
            w!("Add link… (Ctrl+U)"),
            WINDOW_STYLE(0),
        ),
        (
            INFO,
            w!("EDIT"),
            w!(""),
            WINDOW_STYLE((ES_READONLY | ES_AUTOHSCROLL) as u32),
        ),
    ] {
        // SAFETY: class and title are static. The combo and edit copy their
        // strings synchronously and all child IDs belong to this window.
        unsafe {
            let Ok(child) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                title,
                WS_CHILD | style,
                0,
                0,
                0,
                0,
                hwnd,
                HMENU(id as *mut _),
                instance,
                None,
            ) else {
                continue;
            };
            if id == STATE {
                for name in ["All", "Downloading", "Seeding", "Paused", "Errors"] {
                    let text = to_wide(name);
                    SendMessageW(
                        child,
                        CB_ADDSTRING,
                        WPARAM(0),
                        LPARAM(text.as_ptr() as isize),
                    );
                }
                SendMessageW(child, CB_SETCURSEL, WPARAM(0), LPARAM(0));
            } else if id == QUERY {
                SendMessageW(
                    child,
                    EM_SETCUEBANNER,
                    WPARAM(1),
                    LPARAM(w!("Find torrents by name").0 as isize),
                );
            } else if matches!(id, CLEAR | FILE | LINK) {
                let _ = crate::dialog_button::install(child, None);
            }
        }
    }
}
pub fn place(hwnd: HWND, st: St, pane: RECT, dpi: i32) {
    let px = |v| scale(v, dpi);
    // SAFETY: only copied values escape the borrow.
    let Visibility {
        open,
        empty,
        clear,
        selected,
    } = unsafe { (*st.0).visibility() };
    let center = pane.right / 2;
    let y = px(TOOLBAR_HEIGHT + 4);
    let mid = (top(st, dpi) + pane.top) / 2;
    for (id, show, x, y, width, height) in [
        (QUERY, open, px(6), y, px(235), px(26)),
        (STATE, open, px(250), y, px(145), px(160)),
        (
            COUNT,
            open,
            px(405),
            y + px(4),
            pane.right - px(411),
            px(21),
        ),
        (CLEAR, clear, center - px(65), mid, px(130), px(28)),
        (FILE, empty, center - px(166), mid + px(14), px(160), px(28)),
        (LINK, empty, center + px(6), mid + px(14), px(160), px(28)),
        (
            INFO,
            selected,
            px(6),
            layout::details_content(pane, dpi).top,
            pane.right - px(12),
            px(21),
        ),
    ] {
        // SAFETY: these child handles belong to hwnd. No state is borrowed.
        unsafe {
            if let Ok(child) = GetDlgItem(hwnd, id) {
                if show {
                    let _ = MoveWindow(child, x, y, width, height, true);
                }
                let _ = ShowWindow(child, if show { SW_SHOWNA } else { SW_HIDE });
            }
        }
    }
}
pub fn sync(hwnd: HWND, st: St) {
    // SAFETY: build owned labels before any call that can re-enter.
    let (relayout, count, info) = unsafe {
        let s = &mut *st.0;
        let vis = s.visibility();
        let changed = s.view.last_layout.replace(vis) != Some(vis);
        if changed && vis.selected {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let dpi = dpi_of(hwnd);
            let n =
                layout::rows_that_fit(s.pane(rc, dpi).top, s.top(dpi), scale(layout::ROW_H, dpi));
            let index = s
                .visible_rows()
                .position(|r| Some(&r.id) == s.selected.first());
            if let Some(i) = index {
                s.scroll = layout::scroll_to_show(s.scroll, i, n);
            }
        }
        let count = format!(
            "{} of {} torrents · {} selected",
            s.view.indices.len(),
            s.model.torrents.len(),
            s.selected.len()
        );
        let info = s
            .selected
            .first()
            .and_then(|id| s.model.row(*id))
            .map(|r| {
                format!(
                    "{} selected · {} · {}",
                    s.selected.len(),
                    format::transfer_state(r),
                    r.name
                )
            })
            .unwrap_or_default();
        let update = |old: &mut String, new: String| {
            if *old == new {
                None
            } else {
                *old = new;
                Some(to_wide(old))
            }
        };
        (
            changed,
            update(&mut s.view.count, count),
            update(&mut s.view.info, info),
        )
    };
    if relayout {
        layout::layout(hwnd);
    }
    for (id, text) in [(COUNT, count), (INFO, info)] {
        // SAFETY: text is NUL-terminated and copied during the call.
        unsafe {
            if let (Ok(child), Some(text)) = (GetDlgItem(hwnd, id), text) {
                let _ = SetWindowTextW(child, PCWSTR(text.as_ptr()));
            }
        }
    }
}
pub fn command(hwnd: HWND, st: St, id: i32, code: usize) -> bool {
    if !CONTROLS.contains(&id) && id != FIND {
        return false;
    }
    // SAFETY: controls are our own. No state borrow crosses a window
    // message. The edit buffer includes the terminating NUL.
    unsafe {
        let (Ok(edit), Ok(combo)) = (GetDlgItem(hwnd, QUERY), GetDlgItem(hwnd, STATE)) else {
            return true;
        };
        match id {
            FILE | LINK if code == BN_CLICKED as usize => {
                commands::handle_command(
                    hwnd,
                    st,
                    if id == FILE {
                        IDM_FILE_ADD
                    } else {
                        IDM_FILE_ADD_MAGNET
                    },
                );
                let _ = SetFocus(hwnd);
                return true;
            }
            FIND => {
                (*st.0).view.open = true;
                sync(hwnd, st);
                let _ = SetFocus(edit);
                SendMessageW(edit, EM_SETSEL, WPARAM(0), LPARAM(-1));
            }
            CLEAR if code == BN_CLICKED as usize => {
                (*st.0).view.open = false;
                SendMessageW(combo, CB_SETCURSEL, WPARAM(0), LPARAM(0));
                let _ = SetWindowTextW(edit, w!(""));
                (*st.0).view.query.clear();
                (*st.0).view.group = 0;
                let _ = SetFocus(hwnd);
            }
            QUERY if code == EN_CHANGE as usize => {
                let mut buf = vec![0; GetWindowTextLengthW(edit) as usize + 1];
                let n = GetWindowTextW(edit, &mut buf);
                (*st.0).view.query = String::from_utf16_lossy(&buf[..n as usize])
                    .trim()
                    .to_lowercase();
            }
            STATE if code == CBN_SELCHANGE as usize => {
                let group = SendMessageW(combo, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                (*st.0).view.group = group as usize;
            }
            _ => return true,
        }
        if id != FIND {
            (*st.0).scroll = 0;
            (*st.0).refilter();
        }
        let _ = InvalidateRect(hwnd, None, false);
    }
    true
}
pub fn key(hwnd: HWND, msg: &MSG) -> bool {
    let Some(st) = state_of(hwnd) else {
        return false;
    };
    let ctrl = key_down(VK_CONTROL);
    // SAFETY: only handle lookups and scalar messages. The state reads
    // are complete before focus changes or command dispatch.
    unsafe {
        if msg.hwnd != hwnd && !IsChild(hwnd, msg.hwnd).as_bool() {
            return false;
        }
        let id = if msg.hwnd == hwnd {
            0
        } else {
            GetDlgCtrlID(msg.hwnd)
        };
        match msg.wParam.0 {
            0x4f | 0x55 if ctrl && id != 0 => {
                proc::handle_key(hwnd, st, msg.wParam.0 as u32);
            }
            0x46 if ctrl => return command(hwnd, st, FIND, 0),
            0x1b if (*st.0).view.open => return command(hwnd, st, CLEAR, 0),
            0x41 if ctrl && matches!(id, QUERY | INFO) => {
                SendMessageW(msg.hwnd, EM_SETSEL, WPARAM(0), LPARAM(-1));
            }
            0x0d if id == STATE
                && SendMessageW(msg.hwnd, CB_GETDROPPEDSTATE, WPARAM(0), LPARAM(0)).0 != 0 =>
            {
                return false
            }
            0x0d if matches!(id, QUERY | STATE | INFO) => {
                let _ = SetFocus(hwnd);
            }
            0x0d if matches!(id, FILE | LINK | CLEAR) => return command(hwnd, st, id, 0),
            0x09 if !ctrl
                && (id == 0
                    || CONTROLS.contains(&id)
                    || (id == ID_DETAILS_TABS && key_down(VK_SHIFT))) =>
            {
                let mut order = vec![hwnd];
                for child in [QUERY, STATE, CLEAR, FILE, LINK, INFO, ID_DETAILS_TABS] {
                    if let Ok(c) = GetDlgItem(hwnd, child) {
                        if IsWindowVisible(c).as_bool() {
                            order.push(c);
                        }
                    }
                }
                let i = order.iter().position(|&c| c == msg.hwnd).unwrap_or(0);
                let step = if key_down(VK_SHIFT) {
                    order.len() - 1
                } else {
                    1
                };
                let _ = SetFocus(order[(i + step) % order.len()]);
            }
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::tests::{sample, state_with};
    use super::*;
    use crate::model::Command;

    #[test]
    fn bulk_actions_follow_visible_ids_even_after_a_state_change() {
        let mut s = state_with(vec![
            sample(10, "Linux ISO", UiState::Downloading),
            sample(20, "Other", UiState::Downloading),
            sample(30, "Linux magnet", UiState::Metadata),
            sample(40, "Linux archive", UiState::Paused),
        ]);
        let (tx, rx) = std::sync::mpsc::channel::<Command>();
        s.tx = tx.into();
        s.view.open = true;
        s.view.query = "linux".into();
        s.view.group = 1;
        s.refilter();
        assert_eq!(s.view.indices, [0, 2]);
        assert_eq!(
            layout::row_at(&s, s.top(96) + 20, s.top(96), 20, 2),
            Some(30)
        );
        let st = St(&raw mut s);
        // SAFETY: a private test window keeps invalidation local to this test.
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                None,
                WS_POPUP,
                0,
                0,
                100,
                100,
                None,
                None,
                GetModuleHandleW(None).unwrap(),
                None,
            )
            .unwrap();
            commands::handle_command(hwnd, st, IDM_EDIT_SELECT_ALL);
            assert_eq!(s.selected, [10, 30]);
            s.anchor = Some(10);
            let mut snapshot = s.model.clone();
            snapshot.torrents[0].state = UiState::Seeding;
            paint::update_snapshot(hwnd, st, snapshot);
            assert_eq!(s.anchor, None);
            commands::handle_command(hwnd, st, IDM_EDIT_PAUSE);
            assert!(matches!(rx.try_recv(), Ok(Command::Pause(30))));
            assert!(rx.try_recv().is_err());
            s.view.group = 0;
            s.view.query.clear();
            s.refilter();
            assert_eq!(s.selected, [30]);
            assert_eq!(s.view.indices.len(), 4);
            DestroyWindow(hwnd).unwrap();
        }
    }

    #[test]
    fn loading_empty_and_zero_results_are_distinct() {
        let mut s = state_with(vec![]);
        s.view.loaded = false;
        assert_eq!(s.visibility(), Visibility::default());
        s.view.loaded = true;
        assert_eq!(
            s.visibility(),
            Visibility {
                empty: true,
                ..Default::default()
            }
        );
        s.model.torrents.push(sample(1, "A", UiState::Seeding));
        s.view.open = true;
        s.view.group = 4;
        s.refilter();
        assert_eq!(
            s.visibility(),
            Visibility {
                open: true,
                clear: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn minimum_layout_preserves_progress_and_file_rows_at_each_scale() {
        let mut s = state_with(vec![sample(1, "torrent", UiState::Paused)]);
        s.view.open = true;
        for dpi in [96, 120, 144, 192] {
            let px = |v| scale(v, dpi);
            let rc = RECT {
                right: px(MIN_WIDTH - 16),
                bottom: px(MIN_HEIGHT - 60),
                ..Default::default()
            };
            s.selected.clear();
            let collapsed = s.pane(rc, dpi);
            s.selected.push(1);
            let pane = s.pane(rc, dpi);
            assert!(pane.top < collapsed.top);
            assert!(pane.top >= s.top(dpi) + px(2 * layout::ROW_H));
            for compact in [false, true] {
                let cols: &[_] = if compact {
                    &layout::COMPACT_COLUMNS
                } else {
                    &layout::COLUMNS
                };
                let width = rc.right - 2 * px(EDGE_PAD);
                let widths = layout::column_widths(cols, width, dpi);
                assert_eq!(widths.iter().sum::<i32>(), width);
                assert!(widths[cols.iter().position(|c| c.bar).unwrap()] >= px(90));
                let view =
                    paint::FileTreeViewport::new(s.content(pane, dpi), dpi, compact).unwrap();
                assert_eq!(view.row_h, px(if compact { 16 } else { 22 }));
                assert!(view.bottom() <= pane.bottom);
            }
        }
    }
}
