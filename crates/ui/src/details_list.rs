//! Native report views used by the torrent details tabs.

use crate::model::{human_duration, PeerRow, TorrentRow, TrackerRow};
use crate::theme::{dark_theme, theme_brush, win_color};
use std::borrow::Cow;
use std::sync::Arc;
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    DrawTextW, FillRect, SetBkMode, SetTextColor, BACKGROUND_MODE, COLOR_BTNFACE, COLOR_BTNSHADOW,
    COLOR_WINDOW, COLOR_WINDOWTEXT, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER,
};
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Copy)]
pub(crate) enum List {
    Peers = 3104,
    Trackers = 3105,
}

impl List {
    pub(crate) const ALL: [Self; 2] = [Self::Peers, Self::Trackers];

    fn columns(self) -> &'static [(&'static str, i32, bool)] {
        match self {
            Self::Peers => &[
                ("Address", 180, false),
                ("Transport", 96, false),
                ("Download", 120, true),
                ("Upload", 120, true),
            ],
            Self::Trackers => &[
                ("URL", 180, false),
                ("Status", 160, false),
                ("Next Announce", 140, false),
            ],
        }
    }

    pub(crate) fn control(self, owner: HWND) -> Option<HWND> {
        // SAFETY: looks up a child by id; a stale owner handle makes it fail.
        unsafe { GetDlgItem(owner, self as i32) }.ok()
    }
}

pub(crate) struct Rows<T> {
    torrent: Option<i64>,
    pub(crate) data: Arc<[T]>,
}

impl<T> Default for Rows<T> {
    fn default() -> Self {
        Self {
            torrent: None,
            data: Arc::from([]),
        }
    }
}

impl<T: PartialEq> Rows<T> {
    pub(crate) fn update(&mut self, selected: Option<(i64, &Arc<[T]>)>) -> Option<Refresh> {
        let torrent = selected.map(|(id, _)| id);
        let data = selected.map_or(&[][..], |(_, rows)| rows.as_ref());
        let reset = self.torrent != torrent;
        if !reset && self.data.as_ref() == data {
            return None;
        }
        let update = Refresh {
            previous_count: self.data.len(),
            count: data.len(),
            reset,
        };
        self.torrent = torrent;
        self.data = selected.map_or_else(|| Arc::from([]), |(_, rows)| rows.clone());
        Some(update)
    }
}

pub(crate) fn create(parent: HWND, instance: HINSTANCE, kind: List) {
    // SAFETY: the INITCOMMONCONTROLSEX is a local with its size set; the
    // class name is the static WC_LISTVIEWW, the HMENU is a child id, and no
    // creation data is passed. Handles are taken by value.
    let created = unsafe {
        let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES,
        });
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            WC_LISTVIEWW,
            None,
            WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | LVS_REPORT | LVS_OWNERDATA | LVS_NOSORTHEADER),
            0,
            0,
            0,
            0,
            parent,
            HMENU(kind as usize as *mut _),
            instance,
            None,
        )
    };
    let Ok(list) = created else {
        return;
    };
    // SAFETY: LVM_SETEXTENDEDLISTVIEWSTYLE takes style bits by value.
    unsafe {
        SendMessageW(
            list,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            WPARAM(0),
            LPARAM((LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize),
        );
    }
    for (index, &(title, _, right_aligned)) in kind.columns().iter().enumerate() {
        let mut text: Vec<_> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let column = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_FMT,
            fmt: if right_aligned {
                LVCFMT_RIGHT
            } else {
                LVCFMT_LEFT
            },
            pszText: PWSTR(text.as_mut_ptr()),
            ..Default::default()
        };
        // SAFETY: the LVCOLUMNW and the NUL-terminated `text` it points to
        // are locals that outlive this synchronous call; the list copies them.
        unsafe {
            SendMessageW(
                list,
                LVM_INSERTCOLUMNW,
                WPARAM(index),
                LPARAM(&column as *const _ as isize),
            );
        }
    }
    // SAFETY: `list_proc` has the SUBCLASSPROC signature; its reference data
    // is the `List` discriminant, a plain integer.
    let _ = unsafe { SetWindowSubclass(list, Some(list_proc), 1, kind as usize) };
    apply_theme(list);
}

/// # Safety
///
/// Called by Windows for a list subclassed in `create`, with a message's
/// genuine parameters.
unsafe extern "system" fn list_proc(
    list: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    subclass_id: usize,
    kind: usize,
) -> LRESULT {
    if msg == WM_NOTIFY && lparam.0 != 0 && dark_theme() {
        // SAFETY: a non-null WM_NOTIFY LPARAM points to an NMHDR the sender
        // owns for the duration of this message.
        let notification = unsafe { &*(lparam.0 as *const NMHDR) };
        // SAFETY: LVM_GETHEADER takes no pointers.
        let header = unsafe { SendMessageW(list, LVM_GETHEADER, WPARAM(0), LPARAM(0)) };
        if notification.code == NM_CUSTOMDRAW && notification.hwndFrom.0 as isize == header.0 {
            let kind = if kind == List::Peers as usize {
                List::Peers
            } else {
                List::Trackers
            };
            // SAFETY: NM_CUSTOMDRAW from the header control carries an
            // NMCUSTOMDRAW (whose first field is the NMHDR read above),
            // valid for the duration of this message.
            let item = unsafe { &*(lparam.0 as *const NMCUSTOMDRAW) };
            return draw_header(item, kind);
        }
    }
    if msg == WM_NCDESTROY {
        // SAFETY: removes the subclass this proc was installed as, by id.
        let _ = unsafe { RemoveWindowSubclass(list, Some(list_proc), subclass_id) };
    }
    // SAFETY: passes this message's own parameters on unchanged.
    unsafe { DefSubclassProc(list, msg, wparam, lparam) }
}

fn draw_header(item: &NMCUSTOMDRAW, kind: List) -> LRESULT {
    if item.dwDrawStage == CDDS_PREPAINT {
        return LRESULT((CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as isize);
    }
    if item.dwDrawStage == CDDS_POSTPAINT {
        // The header also paints the empty area after the last column.
        let header = item.hdr.hwndFrom;
        let mut last = RECT::default();
        let mut tail = RECT::default();
        // SAFETY: each call writes one RECT into a local RECT; HDM_GETITEMRECT
        // gets a pointer to `last`, which outlives the synchronous call.
        let measured = unsafe {
            GetClientRect(header, &mut tail).is_ok()
                && SendMessageW(
                    header,
                    HDM_GETITEMRECT,
                    WPARAM(kind.columns().len() - 1),
                    LPARAM(&mut last as *mut _ as isize),
                )
                .0 != 0
        };
        if measured {
            tail.left = last.right.max(tail.left);
            if tail.left < tail.right {
                let rule = RECT {
                    top: tail.bottom - 1,
                    ..tail
                };
                // SAFETY: fills local RECTs on the header's DC, which the
                // system owns during this NM_CUSTOMDRAW; a stale DC fails.
                unsafe {
                    FillRect(item.hdc, &tail, theme_brush(item.hdc, COLOR_BTNFACE));
                    FillRect(item.hdc, &rule, theme_brush(item.hdc, COLOR_BTNSHADOW));
                }
            }
        }
        return LRESULT(CDRF_DODEFAULT as isize);
    }
    let Some(&(label, _, right_aligned)) = kind.columns().get(item.dwItemSpec) else {
        return LRESULT(CDRF_DODEFAULT as isize);
    };
    if item.dwDrawStage != CDDS_ITEMPREPAINT {
        return LRESULT(CDRF_DODEFAULT as isize);
    }
    let dc = item.hdc;
    let rect = item.rc;
    let rule = RECT {
        top: rect.bottom - 1,
        ..rect
    };
    let mut title: Vec<_> = label.encode_utf16().collect();
    let mut bounds = RECT {
        left: rect.left + 5,
        right: rect.right - 5,
        ..rect
    };
    let alignment = if right_aligned { DT_RIGHT } else { DT_LEFT };
    // SAFETY: draws on the item's DC, which the system owns during this
    // NM_CUSTOMDRAW; DrawTextW gets `title` as a slice with its length, and
    // DT_END_ELLIPSIS without DT_MODIFYSTRING leaves it unwritten.
    unsafe {
        FillRect(dc, &rect, theme_brush(dc, COLOR_BTNFACE));
        FillRect(dc, &rule, theme_brush(dc, COLOR_BTNSHADOW));
        SetBkMode(dc, BACKGROUND_MODE(1));
        SetTextColor(dc, win_color(COLOR_WINDOWTEXT));
        DrawTextW(
            dc,
            &mut title,
            &mut bounds,
            alignment | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }
    LRESULT(CDRF_SKIPDEFAULT as isize)
}

pub(crate) fn apply_theme(list: HWND) {
    let theme = if dark_theme() {
        w!("DarkMode_Explorer")
    } else {
        PCWSTR::null()
    };
    // SAFETY: the theme name is a `w!` literal or null; the messages carry
    // colours by value. Calls on the list and its header; a stale handle
    // makes them fail, not misbehave.
    unsafe {
        let _ = SetWindowTheme(list, theme, PCWSTR::null());
        let header = SendMessageW(list, LVM_GETHEADER, WPARAM(0), LPARAM(0));
        if header.0 != 0 {
            let _ = SetWindowTheme(HWND(header.0 as *mut _), theme, PCWSTR::null());
        }
        for (message, color) in [
            (LVM_SETBKCOLOR, COLOR_WINDOW),
            (LVM_SETTEXTBKCOLOR, COLOR_WINDOW),
            (LVM_SETTEXTCOLOR, COLOR_WINDOWTEXT),
        ] {
            SendMessageW(
                list,
                message,
                WPARAM(0),
                LPARAM(win_color(color).0 as isize),
            );
        }
    }
}

pub(crate) fn layout(list: HWND, bounds: RECT, dpi: i32, kind: List) {
    let width = (bounds.right - bounds.left).max(0);
    let height = (bounds.bottom - bounds.top).max(0);
    // SAFETY: moves the list by value arguments; a stale handle fails.
    let _ = unsafe { MoveWindow(list, bounds.left, bounds.top, width, height, true) };
    let scale = |pixels| pixels * dpi / 96;
    let columns = kind.columns();
    let reserved: i32 = columns[1..].iter().map(|&(_, width, _)| scale(width)).sum();
    for (index, &(_, min_width, _)) in columns.iter().enumerate() {
        let minimum = scale(min_width);
        let width = if index == 0 {
            (width - reserved - scale(20)).max(minimum)
        } else {
            minimum
        };
        // SAFETY: LVM_SETCOLUMNWIDTH takes the index and width by value.
        unsafe {
            SendMessageW(
                list,
                LVM_SETCOLUMNWIDTH,
                WPARAM(index),
                LPARAM(width as isize),
            );
        }
    }
}

pub(crate) struct Refresh {
    previous_count: usize,
    count: usize,
    reset: bool,
}

pub(crate) fn refresh(list: HWND, owner: HWND, update: Refresh) {
    let Refresh {
        previous_count,
        count,
        reset,
    } = update;
    // SAFETY: every message here carries counts and flags by value, and the
    // focus and show calls take handles by value; calls on the list and its
    // owner fail for a stale handle rather than misbehave.
    unsafe {
        if reset {
            SendMessageW(list, LVM_SETITEMCOUNT, WPARAM(0), LPARAM(0));
        }
        if reset || count != previous_count {
            SendMessageW(
                list,
                LVM_SETITEMCOUNT,
                WPARAM(count),
                LPARAM(LVSICF_NOSCROLL as isize),
            );
        }
        if count == 0 {
            if windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() == list {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(owner);
            }
            let _ = ShowWindow(list, SW_HIDE);
        } else {
            if previous_count == 0 {
                let _ = ShowWindow(list, SW_SHOWNA);
            }
            SendMessageW(
                list,
                LVM_REDRAWITEMS,
                WPARAM(0),
                LPARAM((count - 1) as isize),
            );
        }
    }
}

/// # Safety
///
/// As for [`display_info`]: `info` is an LVN_GETDISPINFOW request whose
/// text buffer is genuine.
pub(crate) unsafe fn display_peer(rows: &[PeerRow], info: &mut NMLVDISPINFOW) {
    // SAFETY: the caller's promise about `info` is what `display_info` needs.
    unsafe {
        display_info(rows, info, |row, column| {
            match column {
                0 => Cow::Borrowed(&row.address),
                1 => Cow::Borrowed(row.transport),
                2 => Cow::Owned(TorrentRow::human_speed(row.download_rate)),
                3 => Cow::Owned(TorrentRow::human_speed(row.upload_rate)),
                _ => Cow::Borrowed(""),
            }
        });
    }
}

/// # Safety
///
/// As for [`display_info`]: `info` is an LVN_GETDISPINFOW request whose
/// text buffer is genuine.
pub(crate) unsafe fn display_tracker(rows: &[TrackerRow], info: &mut NMLVDISPINFOW) {
    // SAFETY: the caller's promise about `info` is what `display_info` needs.
    unsafe {
        display_info(rows, info, |row, column| match column {
            0 => Cow::Borrowed(&row.url),
            1 => Cow::Borrowed(row.status),
            2 => match row.next_announce_in {
                None => Cow::Borrowed("—"),
                Some(0) => Cow::Borrowed("Due now"),
                Some(secs) => Cow::Owned(format!("In {}", human_duration(secs))),
            },
            _ => Cow::Borrowed(""),
        });
    }
}

/// Write the text of the cell `info` asks for into its buffer.
///
/// # Safety
///
/// When `info.item.mask` has LVIF_TEXT and `pszText` is non-null,
/// `pszText` points to `cchTextMax` writable UTF-16 units that nothing else
/// accesses during the call, as in a list view's LVN_GETDISPINFOW.
unsafe fn display_info<'a, T>(
    rows: &'a [T],
    info: &mut NMLVDISPINFOW,
    cell: impl FnOnce(&'a T, i32) -> Cow<'a, str>,
) {
    let item = &mut info.item;
    if item.mask.0 & LVIF_TEXT.0 == 0 || item.cchTextMax <= 0 || item.pszText.is_null() {
        return;
    }
    // SAFETY: the buffer is non-null with `cchTextMax > 0` units, checked
    // above, and writable and unaliased, as the caller promises.
    let buffer = unsafe { std::slice::from_raw_parts_mut(item.pszText.0, item.cchTextMax as usize) };
    let text = rows
        .get(item.iItem as usize)
        .map_or(Cow::Borrowed(""), |row| cell(row, item.iSubItem));
    let mut len = 0;
    for unit in text.encode_utf16().take(buffer.len() - 1) {
        buffer[len] = unit;
        len += 1;
    }
    buffer[len] = 0;
}
