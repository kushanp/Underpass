//! The menu bar, the torrent context menu and the piece-picking submenu (FR-40).

use crate::theme::{theme_brush, win_color};
use crate::model::{Command, TorrentRow, UiState};
use underpass_core::FilePriority;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BACKGROUND_MODE, COLOR_BTNFACE,
    COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOWTEXT,
    DT_CENTER, DT_SINGLELINE, DT_VCENTER,
    DrawTextW, FillRect,
    InvalidateRect, SelectObject, SetBkMode, SetTextColor,
};
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, ODS_SELECTED,
};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::Graphics::Gdi::HGDIOBJ;
use windows::Win32::UI::WindowsAndMessaging::*;
use super::{St, ENCRYPTION_ITEMS, IDM_EDIT_OPEN_FOLDER, IDM_EDIT_PAUSE, IDM_EDIT_PIECE_PICKING, IDM_EDIT_REMOVE_DELETE, IDM_EDIT_REMOVE_KEEP, IDM_EDIT_REVERIFY, IDM_EDIT_SELECT_ALL, IDM_EDIT_SET_LIMITS, IDM_EDIT_SET_LOCATION, IDM_EDIT_START, IDM_EDIT_TORRENT_PRIORITY, IDM_EDIT_TRACKERS, IDM_FILE_ADD, IDM_FILE_ADD_MAGNET, IDM_FILE_EXIT, IDM_FILE_PASTE, IDM_HELP_ABOUT, IDM_OPTIONS_ASK_DIR, IDM_OPTIONS_DOWNLOAD_DIR, IDM_OPTIONS_LOG, IDM_OPTIONS_SETTINGS, IDM_PICK_DEFAULT_ORDER, IDM_PICK_FIRST_LAST, IDM_PICK_STREAM, IDM_PICK_SUPER_SEED, IDM_PLUGIN_SETTINGS, IDM_VIEW_COMPACT, PICK_ORDER_BASE, PICK_ORDER_LIMIT, PLUGIN_MENU_BASE, TORRENT_PRIORITY_ITEMS, dpi_of, scale, to_wide};
use super::commands::handle_command;
use super::paint::selected_file_tree;

pub(super) const MENU_HEADINGS: [(char, &str); 5] = [
    ('f', "&File"), ('e', "&Edit"), ('v', "&View"), ('o', "&Options"), ('h', "&Help"),
];

pub(super) fn theme_menu_bar(hwnd: HWND) {
    // SAFETY: calls on the window's own menu bar; `background` is a local
    // MENUINFO with cbSize set, read only during SetMenuInfo, and a stale
    // handle makes the calls fail rather than misbehave.
    unsafe {
        let menu = GetMenu(hwnd);
        if menu.is_invalid() {
            return;
        }
        let background = MENUINFO {
            cbSize: std::mem::size_of::<MENUINFO>() as u32,
            fMask: MIM_BACKGROUND,
            hbrBack: crate::theme::menu_bar_brush(),
            ..Default::default()
        };
        let _ = SetMenuInfo(menu, &background);
        let _ = DrawMenuBar(hwnd);
    }
}

pub(super) fn measure_menu_heading(
    hwnd: HWND,
    st: St,
    item: &mut windows::Win32::UI::Controls::MEASUREITEMSTRUCT,
) -> bool {
    use windows::Win32::Graphics::Gdi::{GetDC, ReleaseDC, DT_CALCRECT};
    if item.CtlType != windows::Win32::UI::Controls::ODT_MENU {
        return false;
    }
    let Some((_, label)) = MENU_HEADINGS.get(item.itemData) else { return false };
    let mut text: Vec<_> = label.encode_utf16().collect();
    let mut rect = RECT::default();
    // SAFETY: by St's invariant the state is live on this thread, and only the
    // font handle is copied out of it. The window's DC is released before the
    // block ends, with the font it had selected back in.
    unsafe {
        let dc = GetDC(hwnd);
        let previous = (*st.0).font.map(|font| SelectObject(dc, HGDIOBJ(font.0)));
        DrawTextW(dc, &mut text, &mut rect, DT_SINGLELINE | DT_CALCRECT);
        if let Some(font) = previous {
            SelectObject(dc, font);
        }
        ReleaseDC(hwnd, dc);
    }
    let dpi = dpi_of(hwnd);
    item.itemWidth = (rect.right + scale(12, dpi)) as u32;
    item.itemHeight = (rect.bottom + scale(4, dpi)) as u32;
    true
}

pub(super) fn draw_menu_heading(st: St, item: &DRAWITEMSTRUCT) -> bool {
    use windows::Win32::Graphics::Gdi::DT_HIDEPREFIX;
    use windows::Win32::UI::Controls::{ODT_MENU, ODS_HOTLIGHT, ODS_NOACCEL};
    if item.CtlType != ODT_MENU {
        return false;
    }
    let Some((_, label)) = MENU_HEADINGS.get(item.itemData) else { return false };
    let active = item.itemState.0 & (ODS_SELECTED.0 | ODS_HOTLIGHT.0) != 0;
    let dc = item.hDC;
    let bg = if active { COLOR_HIGHLIGHT } else { COLOR_BTNFACE };
    let fg = if active { COLOR_HIGHLIGHTTEXT } else { COLOR_WINDOWTEXT };
    let mut rect = item.rcItem;
    let mut text: Vec<_> = label.encode_utf16().collect();
    let mut flags = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
    if item.itemState.0 & ODS_NOACCEL.0 != 0 {
        flags |= DT_HIDEPREFIX;
    }
    // SAFETY: `dc` is the DC WM_DRAWITEM hands over for this item, and the
    // font selected into it is selected back out before returning. By St's
    // invariant the state is live on this thread; only the font handle is
    // copied out of it.
    unsafe {
        FillRect(dc, &item.rcItem, theme_brush(dc, bg));
        SetTextColor(dc, win_color(fg));
        SetBkMode(dc, BACKGROUND_MODE(1));
        let previous = (*st.0).font.map(|font| SelectObject(dc, HGDIOBJ(font.0)));
        DrawTextW(dc, &mut text, &mut rect, flags);
        if let Some(font) = previous {
            SelectObject(dc, font);
        }
    }
    true
}

/// Build the menu bar: File, Edit, View, Options and Help (FR-40).
pub(super) fn create_menu(hwnd: HWND) {
    // SAFETY: menu calls on popups created here; every label is a `w!`
    // literal or a NUL-terminated `to_wide` buffer that outlives its
    // AppendMenuW call, which copies it.
    let menus = unsafe {
        let (Ok(file), Ok(edit), Ok(view), Ok(options), Ok(help)) = (
            CreatePopupMenu(),
            CreatePopupMenu(),
            CreatePopupMenu(),
            CreatePopupMenu(),
            CreatePopupMenu(),
        ) else {
            return;
        };
        let _ = AppendMenuW(file, MF_STRING, IDM_FILE_ADD as usize, w!("&Add torrent...\tCtrl+O"));
        let _ = AppendMenuW(file, MF_STRING, IDM_FILE_ADD_MAGNET as usize, w!("Add torrent &link...\tCtrl+U"));
        let _ = AppendMenuW(file, MF_STRING, IDM_FILE_PASTE as usize, w!("&Paste link or path\tCtrl+V"));
        let _ = AppendMenuW(file, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(file, MF_STRING, IDM_FILE_EXIT as usize, w!("E&xit"));

        append_torrent_items(edit);
        let _ = AppendMenuW(edit, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(edit, MF_STRING, IDM_EDIT_SELECT_ALL as usize, w!("Select &all\tCtrl+A"));

        let _ = AppendMenuW(view, MF_STRING, super::find::FIND as usize, w!("&Find torrents…\tCtrl+F"));
        let _ = AppendMenuW(view, MF_STRING, IDM_VIEW_COMPACT as usize, w!("&Compact mode"));
        let _ = AppendMenuW(options, MF_STRING, IDM_OPTIONS_SETTINGS as usize, w!("&Settings..."));
        let _ = AppendMenuW(options, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            options,
            MF_STRING,
            IDM_OPTIONS_DOWNLOAD_DIR as usize,
            w!("Default &download folder..."),
        );
        let _ = AppendMenuW(
            options,
            MF_STRING | MF_CHECKED,
            IDM_OPTIONS_ASK_DIR as usize,
            w!("Suggest the &last used folder"),
        );
        let _ = AppendMenuW(options, MF_SEPARATOR, 0, PCWSTR::null());
        if let Ok(encryption) = CreatePopupMenu() {
            for (id, _, label) in ENCRYPTION_ITEMS {
                let label = to_wide(label);
                let _ = AppendMenuW(encryption, MF_STRING, id as usize, PCWSTR(label.as_ptr()));
            }
            let _ = AppendMenuW(
                options,
                MF_POPUP,
                encryption.0 as usize,
                w!("Protocol &encryption"),
            );
        }
        let _ = AppendMenuW(options, MF_STRING, IDM_PLUGIN_SETTINGS as usize, w!("&Plugin settings..."));
        let _ = AppendMenuW(options, MF_STRING, IDM_OPTIONS_LOG as usize, w!("Enable &logging"));
        let _ = AppendMenuW(help, MF_STRING, super::IDM_HELP_UPDATE as usize, w!("Check for &updates…"));
        let _ = AppendMenuW(help, MF_STRING, super::IDM_HELP_UPDATE_WEEKLY as usize, w!("Check for updates &weekly"));
        let _ = AppendMenuW(help, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            help,
            MF_STRING,
            IDM_HELP_ABOUT as usize,
            w!("&About Underpass"),
        );
        [file, edit, view, options, help]
    };

    // SAFETY: `item` is a local MENUITEMINFOW with cbSize set whose
    // dwTypeData points into `label`, a NUL-terminated buffer alive for the
    // InsertMenuItemW call that copies it; the menus are the ones made above.
    unsafe {
        let Ok(bar) = CreateMenu() else {
            return;
        };
        for (position, submenu) in menus.into_iter().enumerate() {
            let mut label = to_wide(MENU_HEADINGS[position].1);
            let item = MENUITEMINFOW {
                cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_SUBMENU | MIIM_FTYPE | MIIM_DATA | MIIM_STRING,
                fType: MFT_OWNERDRAW,
                hSubMenu: submenu,
                dwItemData: position,
                dwTypeData: windows::core::PWSTR(label.as_mut_ptr()),
                ..Default::default()
            };
            let _ = InsertMenuItemW(bar, position as u32, true, &item);
        }
        if SetMenu(hwnd, bar).is_err() {
            let _ = DestroyMenu(bar);
            return;
        }
    }
    // Show the state the log came up with, so a --log run reads as enabled in
    // both places (FR-60).
    let logging_on = underpass_log::is_enabled();
    let state = if logging_on { MF_CHECKED.0 } else { MF_UNCHECKED.0 };
    // SAFETY: a call on the window's own menu bar; a stale handle makes it
    // fail rather than misbehave.
    unsafe {
        let menu = GetMenu(hwnd);
        if !menu.is_invalid() {
            let _ = CheckMenuItem(menu, IDM_OPTIONS_LOG as u32, state);
        }
    }
}

/// Add the torrent actions to a menu. The Edit menu and the row context menu
/// share them, so the two always offer the same things.
pub(super) fn append_torrent_items(menu: HMENU) {
    // SAFETY: menu calls on `menu` and on popups made here; a stale handle
    // makes them fail. Every label is a `w!` literal or a NUL-terminated
    // `to_wide` buffer alive for the call that copies it, and each `item` is
    // a local MENUITEMINFOW with cbSize set.
    unsafe {
        let _ = AppendMenuW(menu, MF_STRING, IDM_EDIT_START as usize, w!("&Start"));
        let _ = AppendMenuW(menu, MF_STRING, IDM_EDIT_PAUSE as usize, w!("&Pause"));
        let _ = AppendMenuW(menu, MF_STRING, IDM_EDIT_REVERIFY as usize, w!("Re-&verify"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, IDM_EDIT_OPEN_FOLDER as usize, w!("&Open folder\tEnter"));
        let _ = AppendMenuW(menu, MF_STRING, IDM_EDIT_SET_LOCATION as usize, w!("Set &location..."));
        let _ = AppendMenuW(menu, MF_STRING, IDM_EDIT_SET_LIMITS as usize, w!("Set li&mits..."));
        let _ = AppendMenuW(menu, MF_STRING, IDM_EDIT_TRACKERS as usize, w!("Edit &trackers..."));
        if let Ok(priority) = CreatePopupMenu() {
            for (id, level) in TORRENT_PRIORITY_ITEMS {
                let label = to_wide(&format!("&{}", level.as_str()));
                let _ = AppendMenuW(priority, MF_STRING, id as usize, PCWSTR(label.as_ptr()));
            }
            let mut label = to_wide("Torrent &priority");
            let item = MENUITEMINFOW {
                cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_SUBMENU | MIIM_ID | MIIM_STRING,
                wID: IDM_EDIT_TORRENT_PRIORITY as u32,
                hSubMenu: priority,
                dwTypeData: windows::core::PWSTR(label.as_mut_ptr()),
                ..Default::default()
            };
            if InsertMenuItemW(menu, GetMenuItemCount(menu) as u32, true, &item).is_err() {
                let _ = DestroyMenu(priority);
            }
        }
        // Filled when the menu opens, since the orders come from the engine.
        if let Ok(picking) = CreatePopupMenu() {
            let mut label = to_wide("Piece pi&cking");
            let item = MENUITEMINFOW {
                cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_SUBMENU | MIIM_ID | MIIM_STRING,
                wID: IDM_EDIT_PIECE_PICKING as u32,
                hSubMenu: picking,
                dwTypeData: windows::core::PWSTR(label.as_mut_ptr()),
                ..Default::default()
            };
            if InsertMenuItemW(menu, GetMenuItemCount(menu) as u32, true, &item).is_err() {
                let _ = DestroyMenu(picking);
            }
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            IDM_EDIT_REMOVE_KEEP as usize,
            w!("Remove (keep &data)\tDel"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            IDM_EDIT_REMOVE_DELETE as usize,
            w!("Remove (de&lete data)\tShift+Del"),
        );
    }
}

/// Grey out the actions that would do nothing for the selection: Start when
/// every selected torrent is already running, Pause when none is, and
/// everything when nothing is selected.
pub(super) fn enable_torrent_items(menu: HMENU, st: St) {
    // SAFETY: by St's invariant the state is live on this thread. `state` and
    // the rows borrowed from it are held only through the menu-item calls
    // below and `fill_picking_menu`, which only reads the state; none of them
    // sends a message, so the window procedure is not re-entered meanwhile.
    let state = unsafe { &*st.0 };
    let rows: Vec<&TorrentRow> = state
        .selected
        .iter()
        .filter_map(|id| state.model.row(*id))
        .collect();
    let any = !rows.is_empty();
    let can_start = rows.iter().any(|r| r.state.is_idle() || r.state.is_problem());
    let can_pause = rows.iter().any(|r| !r.state.is_idle());
    let flag = |on: bool| if on { MF_ENABLED } else { MF_GRAYED };
    let mut priorities = rows.iter().filter(|row| row.id > 0).map(|row| row.priority);
    let first = priorities.next();
    let common = first.filter(|&first| priorities.all(|priority| priority == first));
    let ids: Vec<i64> = rows.iter().filter(|row| row.id > 0).map(|row| row.id).collect();
    // SAFETY: menu-item calls on `menu` and its submenus; a stale handle makes
    // them fail. Each `item` is a local MENUITEMINFOW with cbSize set, which
    // GetMenuItemInfoW fills.
    unsafe {
        let _ = EnableMenuItem(menu, IDM_EDIT_START as u32, flag(can_start));
        let _ = EnableMenuItem(menu, IDM_EDIT_PAUSE as u32, flag(can_pause));
        for id in [
            IDM_EDIT_REVERIFY,
            IDM_EDIT_OPEN_FOLDER,
            IDM_EDIT_SET_LOCATION,
            IDM_EDIT_SET_LIMITS,
            IDM_EDIT_TRACKERS,
            IDM_EDIT_REMOVE_KEEP,
            IDM_EDIT_REMOVE_DELETE,
        ] {
            let _ = EnableMenuItem(menu, id as u32, flag(any));
        }
        let _ = EnableMenuItem(menu, IDM_EDIT_TORRENT_PRIORITY as u32, flag(first.is_some()));
        let mut item = MENUITEMINFOW {
            cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_SUBMENU,
            ..Default::default()
        };
        if GetMenuItemInfoW(menu, IDM_EDIT_TORRENT_PRIORITY as u32, false, &mut item).is_ok() {
            for (id, level) in TORRENT_PRIORITY_ITEMS {
                let checked = if common == Some(level) { MF_CHECKED } else { MF_UNCHECKED };
                let _ = CheckMenuItem(item.hSubMenu, id as u32, checked.0);
            }
        }
        let mut item = MENUITEMINFOW {
            cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_SUBMENU,
            ..Default::default()
        };
        if GetMenuItemInfoW(menu, IDM_EDIT_PIECE_PICKING as u32, false, &mut item).is_ok() {
            fill_picking_menu(item.hSubMenu, st, &ids);
            let _ = EnableMenuItem(menu, IDM_EDIT_PIECE_PICKING as u32, flag(!ids.is_empty()));
        }
    }
}

/// The piece orders to choose from and the global settings, as last
/// published.
pub(super) fn picking_choices(st: St) -> (Vec<underpass_core::OrderChoice>, underpass_core::PickerSettings) {
    // SAFETY: by St's invariant the state is live on this thread; the borrow
    // ends once the settings are cloned.
    match unsafe { (*st.0).model.settings.as_ref() } {
        Some(s) => (s.orders.clone(), s.picking.clone()),
        None => (Vec::new(), underpass_core::PickerSettings::default()),
    }
}

/// A per-torrent switch in the Piece picking menu: how it reads from an
/// override and from the global settings.
#[derive(Clone, Copy)]
pub(super) struct PickToggle {
    of_override: fn(&underpass_core::TorrentPicking) -> Option<bool>,
    of_global: fn(&underpass_core::PickerSettings) -> bool,
    set: fn(&mut underpass_core::TorrentPicking, Option<bool>),
}

pub(super) const FIRST_LAST_TOGGLE: PickToggle = PickToggle {
    of_override: |o| o.first_last,
    of_global: |g| g.first_last,
    set: |o, v| o.first_last = v,
};

pub(super) const STREAM_TOGGLE: PickToggle = PickToggle {
    of_override: |o| o.stream,
    of_global: |g| g.stream,
    set: |o, v| o.stream = v,
};

pub(super) const SUPER_SEED_TOGGLE: PickToggle = PickToggle {
    of_override: |o| o.super_seed,
    of_global: |g| g.super_seed,
    set: |o, v| o.super_seed = v,
};

/// Whether `toggle` is on for every torrent in `ids`.
pub(super) fn toggle_on(st: St, ids: &[i64], global: &underpass_core::PickerSettings, toggle: PickToggle) -> bool {
    // SAFETY: by St's invariant the state is live on this thread; the borrow
    // is used only by the plain lookups below.
    let overrides = unsafe { &(*st.0).model.picking_overrides };
    !ids.is_empty()
        && ids.iter().all(|id| {
            overrides
                .get(id)
                .and_then(toggle.of_override)
                .unwrap_or((toggle.of_global)(global))
        })
}

/// Rebuild the Piece picking submenu for the selected torrents: the default
/// order, each order, then first and last pieces. A check shows what every
/// selected torrent has.
pub(super) fn fill_picking_menu(sub: HMENU, st: St, ids: &[i64]) {
    // SAFETY: menu calls on `sub`, the Piece picking submenu; a stale handle
    // makes them fail.
    unsafe {
        while GetMenuItemCount(sub) > 0 {
            if DeleteMenu(sub, 0, MF_BYPOSITION).is_err() {
                break;
            }
        }
    }
    let (orders, global) = picking_choices(st);
    // SAFETY: by St's invariant the state is live on this thread; the borrow
    // is used only to work out `common` just below.
    let overrides = unsafe { &(*st.0).model.picking_overrides };
    let mut chosen = ids.iter().map(|id| overrides.get(id).and_then(|o| o.order.clone()));
    let first = chosen.next();
    let common = first.filter(|first| chosen.all(|order| order == *first));
    let check = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };
    let default_name = orders
        .iter()
        .find(|o| o.id == global.order)
        .map_or(global.order.as_str(), |o| o.name.as_str());
    let label = to_wide(&format!("&Default order ({default_name})"));
    let first_last = check(toggle_on(st, ids, &global, FIRST_LAST_TOGGLE));
    let stream = check(toggle_on(st, ids, &global, STREAM_TOGGLE));
    let super_seed = check(toggle_on(st, ids, &global, SUPER_SEED_TOGGLE));
    // SAFETY: appends to `sub`; every label is a `w!` literal or a
    // NUL-terminated `to_wide` buffer alive for the call that copies it.
    unsafe {
        let _ = AppendMenuW(
            sub,
            MF_STRING | check(common == Some(None)),
            IDM_PICK_DEFAULT_ORDER as usize,
            PCWSTR(label.as_ptr()),
        );
        for (index, order) in orders.iter().enumerate().take((PICK_ORDER_LIMIT - PICK_ORDER_BASE) as usize) {
            let label = to_wide(&order.name);
            let on = common.as_ref().is_some_and(|c| c.as_deref() == Some(order.id.as_str()));
            let _ = AppendMenuW(
                sub,
                MF_STRING | check(on),
                PICK_ORDER_BASE as usize + index,
                PCWSTR(label.as_ptr()),
            );
        }
        let _ = AppendMenuW(sub, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            sub,
            MF_STRING | first_last,
            IDM_PICK_FIRST_LAST as usize,
            w!("&First and last pieces first"),
        );
        let _ = AppendMenuW(
            sub,
            MF_STRING | stream,
            IDM_PICK_STREAM as usize,
            w!("&Stream (play while downloading)"),
        );
        let _ = AppendMenuW(
            sub,
            MF_STRING | super_seed,
            IDM_PICK_SUPER_SEED as usize,
            w!("S&uper-seed (when seeding, for new peers)"),
        );
    }
}

/// Apply a Piece picking menu choice to every selected torrent. First and
/// last pieces, Stream and Super-seed toggle: on for all unless all have it already. A choice
/// that matches the global setting is stored as following it.
pub(super) fn set_torrent_picking(st: St, ids: &[i64], id: i32) {
    let ids: Vec<i64> = ids.iter().copied().filter(|id| *id > 0).collect();
    let (orders, global) = picking_choices(st);
    let toggle = match id {
        IDM_PICK_FIRST_LAST => Some(FIRST_LAST_TOGGLE),
        IDM_PICK_STREAM => Some(STREAM_TOGGLE),
        IDM_PICK_SUPER_SEED => Some(SUPER_SEED_TOGGLE),
        _ => None,
    };
    let flip = toggle.map(|t| (t, !toggle_on(st, &ids, &global, t)));
    let order = if (PICK_ORDER_BASE..PICK_ORDER_LIMIT).contains(&id) {
        match orders.get((id - PICK_ORDER_BASE) as usize) {
            Some(order) => Some(Some(order.id.clone())),
            None => return,
        }
    } else if id == IDM_PICK_DEFAULT_ORDER {
        Some(None)
    } else {
        None
    };
    // SAFETY: by St's invariant the state is live on this thread; the borrow
    // only reads overrides and sends on the channel, neither of which can
    // re-enter the window procedure.
    let state = unsafe { &*st.0 };
    for torrent in ids {
        let mut picking = state.model.picking_overrides.get(&torrent).cloned().unwrap_or_default();
        if let Some(order) = &order {
            picking.order = order.clone();
        }
        if let Some((toggle, on)) = flip {
            (toggle.set)(&mut picking, (on != (toggle.of_global)(&global)).then_some(on));
        }
        let _ = state.tx.send(Command::SetTorrentPicking { id: torrent, picking });
    }
}

/// Show the context menu at a screen point: the torrent actions over a row,
/// the add actions over empty space.
pub(super) fn show_context_menu(hwnd: HWND, st: St, screen: POINT, on_row: bool) {
    // SAFETY: menu calls on a popup made here, destroyed before the block
    // ends; labels are `w!` literals or NUL-terminated `to_wide` buffers alive
    // for the call that copies them. The plugin names are read from the state
    // (live on this thread by St's invariant) before TrackPopupMenu, and no
    // reference into it is held across that call's modal loop, which can
    // re-enter the window procedure.
    let chosen = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        if on_row {
            append_torrent_items(menu);
            enable_torrent_items(menu, st);
            for (index,(_,_,label)) in (*st.0).model.plugins.menus.iter().enumerate(){
                let label=to_wide(label);
                let _=AppendMenuW(menu,MF_STRING,PLUGIN_MENU_BASE as usize+index,PCWSTR(label.as_ptr()));
            }
        } else {
            let _ = AppendMenuW(menu, MF_STRING, IDM_FILE_ADD as usize, w!("&Add torrent...\tCtrl+O"));
            let _ = AppendMenuW(menu, MF_STRING, IDM_FILE_ADD_MAGNET as usize, w!("Add torrent &link...\tCtrl+U"));
            let _ = AppendMenuW(menu, MF_STRING, IDM_FILE_PASTE as usize, w!("&Paste link or path\tCtrl+V"));
        }
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            screen.x,
            screen.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        chosen
    };
    if chosen.0 != 0 {
        handle_command(hwnd, st, chosen.0);
        // SAFETY: calls on the window's own handle; a stale one makes them
        // fail rather than misbehave.
        unsafe {
            let _ = SetFocus(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

pub(super) fn show_file_priority_menu(hwnd: HWND, st: St, screen: POINT, client: POINT) -> bool {
    // SAFETY: by St's invariant the state is live on this thread. The
    // exclusive borrow lasts only for the call, which sends no message.
    let Some(view) = (unsafe { selected_file_tree(hwnd, &mut *st.0, dpi_of(hwnd)) }) else { return false };
    if client.x < view.left || client.x >= view.track_left
        || client.y < view.rows_top() || client.y >= view.bottom()
    {
        return false;
    }
    // SAFETY: by St's invariant the state is live on this thread. `state`,
    // `row` and `tree` are last used before the popup menu is built, so no
    // reference into the state is held across TrackPopupMenu's modal loop;
    // InvalidateRect, the only call made meanwhile, sends no message.
    let state = unsafe { &mut *st.0 };
    let Some(row) = state.selected.first().and_then(|id| state.model.row(*id)) else { return true };
    if row.id <= 0 || row.state == UiState::Checking {
        return true;
    }
    let id = row.id;
    let tree = &mut state.file_tree;
    let index = tree.scroll + ((client.y - view.rows_top()) / view.row_h) as usize;
    if tree.entry(index).is_none() {
        return true;
    }
    if !tree.row_is_selected(index) {
        tree.select_row(index, false, false);
        // SAFETY: a call on the window's own handle; a stale one makes it
        // fail rather than misbehave.
        let _ = unsafe { InvalidateRect(hwnd, None, false) };
    }
    let files = tree.files_in_rows(&tree.selected_rows());
    let Some((&first, rest)) = files.split_first() else { return true };
    let priority = row.file_priority(first);
    let current = rest.iter().all(|&file| row.file_priority(file) == priority).then_some(priority);
    // SAFETY: menu calls on a popup made here and destroyed before the block
    // ends; each label is a NUL-terminated `to_wide` buffer alive for the
    // AppendMenuW call that copies it.
    let chosen = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return true };
        for (index, priority) in FilePriority::ALL.into_iter().enumerate() {
            let flags = if Some(priority) == current { MF_STRING | MF_CHECKED } else { MF_STRING };
            let label = to_wide(priority.as_str());
            let _ = AppendMenuW(menu, flags, index + 1, PCWSTR(label.as_ptr()));
        }
        let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, screen.x, screen.y, 0, hwnd, None);
        let _ = DestroyMenu(menu);
        chosen
    };
    if let Some(&priority) = FilePriority::ALL.get(chosen.0.wrapping_sub(1) as usize) {
        let command = match files.as_slice() {
            [file] => Command::SetFilePriority { id, file: *file, priority },
            _ => Command::SetFilePriorities { id, files, priority },
        };
        // SAFETY: by St's invariant the state is live on this thread; the
        // borrow is fresh after the menu's modal loop and lasts for the send.
        let _ = unsafe { (*st.0).tx.send(command) };
    }
    true
}
