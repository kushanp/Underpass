//! The text the window shows: list cells, the status strip and the about box.

use crate::model::{StatusBar, TorrentRow, UiState, ViewModel, VpnKind};

/// The tray icon's tooltip: the name, the total rates, and how many torrents
/// are in each of the states worth knowing about from the tray.
pub(super) fn tray_tip(model: &ViewModel) -> String {
    let mut tip = format!(
        "Underpass\n\u{2193} {}  \u{2191} {}",
        TorrentRow::human_speed(model.status.download_rate),
        TorrentRow::human_speed(model.status.upload_rate),
    );
    let count = |wanted: &[UiState]| model.torrents.iter().filter(|row| wanted.contains(&row.state)).count();
    let counts = [
        (count(&[UiState::Downloading, UiState::Metadata]), "downloading"),
        (count(&[UiState::Seeding]), "seeding"),
        (count(&[UiState::Paused]), "paused"),
        (count(&[UiState::Error]), "with errors"),
    ];
    let parts: Vec<String> = counts
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
    if !parts.is_empty() {
        tip.push('\n');
        tip.push_str(&parts.join(", "));
    }
    tip
}

/// VPN blocking is a session condition already shown in the status strip.
pub(super) fn transfer_state(row: &TorrentRow) -> String {
    if row.reason.as_deref() == Some("Waiting for VPN") {
        row.state.as_str().into()
    } else {
        row.state_text()
    }
}

/// The text of one list row, in column order (FR-37).
pub(super) fn row_cells(row: &TorrentRow, compact: bool) -> Vec<String> {
    if compact {
        return vec![row.name.clone(), row.state.as_str().into(), row.percent()];
    }
    vec![
        row.name.clone(),
        transfer_state(row),
        row.size_text(),
        row.percent(),
        if row.state == UiState::Downloading && row.download_rate == 0 {
            TorrentRow::human_speed(0)
        } else {
            TorrentRow::human_rate(row.download_rate)
        },
        TorrentRow::human_rate(row.upload_rate),
        row.eta_text(),
        row.peers_text(),
        if row.id > 0 { row.priority.as_str().to_string() } else { String::new() },
    ]
}

/// The status-bar text (FR-41).
///
/// Only what matters while using the client: rates, peers, port and mapping.
/// The support figures are in [`format_threads`] and Help > About.
pub(super) fn format_status(sb: &StatusBar) -> String {
    format!(
        "\u{2193} {}   \u{2191} {}   peers {}   port {}   {}",
        TorrentRow::human_speed(sb.download_rate),
        TorrentRow::human_speed(sb.upload_rate),
        sb.total_peers,
        sb.listen_port,
        sb.mapping,
    )
}

/// The VPN indicator's text: empty when there is no tunnel. A dot leads, so
/// the state shows by colour at a glance.
pub(super) fn format_vpn(sb: &StatusBar) -> String {
    match &sb.vpn {
        None => String::new(),
        Some(v) if v.connected => match &v.address {
            Some(address) => format!("\u{25CF} VPN connected ({address})"),
            None => "\u{25CF} VPN connected".to_string(),
        },
        Some(_) => "\u{25CF} VPN down: traffic blocked".to_string(),
    }
}

pub(super) fn format_vpn_tooltip(sb: &StatusBar) -> String {
    let Some(vpn) = &sb.vpn else {
        return String::new();
    };
    let address = vpn.address.as_deref().unwrap_or("unavailable");
    let (details, readiness) = match &vpn.kind {
        VpnKind::Embedded {
            config_filename,
            endpoint,
            handshake_age,
        } => {
            let handshake = handshake_age.map_or_else(
                || "none yet".to_string(),
                |age| format!("{} s ago", age.as_secs()),
            );
            let readiness = match (vpn.connected, handshake_age.is_some()) {
                (true, _) => "Handshake current",
                (false, true) => "Handshake expired",
                (false, false) => "Waiting for handshake",
            };
            let configuration = config_filename.as_ref().map_or_else(String::new, |filename| {
                format!("\r\nConfiguration file: {filename}")
            });
            (
                format!(
                    "WireGuard mode: embedded{configuration}\r\nPeer endpoint: {endpoint}\r\nLast handshake: {handshake}"
                ),
                readiness,
            )
        }
        VpnKind::Adapter { name, index } => {
            let interface =
                index.map_or_else(|| name.clone(), |index| format!("{name} (index {index})"));
            let readiness = if vpn.connected {
                "Adapter available"
            } else {
                "Adapter unavailable"
            };
            (
                format!("WireGuard mode: Windows adapter\r\nInterface: {interface}"),
                readiness,
            )
        }
    };
    let traffic = if vpn.connected {
        "Torrent traffic uses this tunnel. Delivery is unverified."
    } else {
        "Kill switch active. Torrent traffic is blocked."
    };
    let counter_scope = match vpn.kind {
        VpnKind::Embedded { .. } => "Encrypted tunnel traffic (this session)",
        VpnKind::Adapter { .. } => "Adapter traffic (all applications)",
    };
    let format_count = |bytes| {
        let readable = TorrentRow::human_bytes(bytes);
        if readable.ends_with(" B") {
            readable
        } else {
            format!("{readable} ({bytes} B)")
        }
    };
    let counts = match vpn.traffic {
        Some(totals) => format!(
            "{counter_scope}\r\nSent: {}\r\nReceived: {}",
            format_count(totals.sent),
            format_count(totals.received),
        ),
        None => format!("{counter_scope}: unavailable"),
    };
    format!("{details}\r\nTunnel IPv4: {address}\r\nStatus: {readiness}\r\n{counts}\r\n{traffic}")
}

/// The thread count for the status strip's right end (NFR-13).
pub(super) fn format_threads(sb: &StatusBar) -> String {
    match sb.threads {
        1 => "1 thread".to_string(),
        n => format!("{n} threads"),
    }
}

/// The Help > About text: the version, then the figures support asks for
/// (NFR-13, §5.4, NFR-7), as they stand when the box opens.
pub(super) fn about_text(sb: &StatusBar) -> String {
    format!(
        "A minimal-footprint BitTorrent client for Windows.\n\n\
         Copyright (C) 2026 kushanp\n\
         Free software under the GNU Affero General Public License,\n\
         version 3. It comes with no warranty.\n\n\
         Threads: {}\nPrivate memory: {:.1} MiB\nRefused by the memory budget: {}",
        sb.threads,
        sb.private_bytes as f64 / (1024.0 * 1024.0),
        sb.budget_refusals,
    )
}
