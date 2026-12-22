use std::sync::mpsc;
use std::time::Duration;
use underpass_model::Command;
use underpass_store::Store;
use super::commands::{Discovery, handle_command};
use super::inbox::{Event, Waker};
use super::plugins::PluginHost;
use super::run_loop::Publisher;
use super::torrent::TorrentHandle;

/// Start the loopback RPC server (FR-57, C-8).
///
/// The server runs on the engine thread, which is idle between ticks, and
/// binds `127.0.0.1` only. The token is generated on first enable and printed
/// once to the log so the user can copy it (FR-58); it is never logged again.
/// Setting: the RPC token's stored hash, as hex (FR-58). Only the hash is
/// kept, so a copied database does not yield a working token.
pub(super) const SETTING_RPC_TOKEN_HASH: &str = "rpc.token_hash";

/// How long an RPC caller waits for the engine to answer.
pub(super) const RPC_REPLY_WAIT: Duration = Duration::from_secs(2);

/// An RPC request on its way to the engine thread, with where to answer.
pub(super) struct RpcCall {
    pub(super) action: underpass_rpc::RpcAction,
    pub(super) reply: mpsc::Sender<underpass_rpc::Response>,
}

/// The RPC token: the one in the settings, or a new one when there is none
/// or `renew` asks for it (FR-58).
///
/// A new token is shown once, in the log, and only its hash is saved: it
/// stays the same across restarts, so scripts keep working, and
/// `--rpc-new-token` replaces it if it is lost or leaked.
///
/// `None` when a new token is needed and the OS has no random bytes for it:
/// the server then does not start, rather than run with a guessable token.
pub(super) fn rpc_secret(store: &Store, renew: bool) -> Option<underpass_rpc::Secret> {
    if !renew {
        let kept = store
            .setting_str(SETTING_RPC_TOKEN_HASH)
            .ok()
            .flatten()
            .and_then(|hex| underpass_rpc::Secret::from_stored_hex(&hex));
        if let Some(secret) = kept {
            underpass_log::startup!("RPC token: the saved one (--rpc-new-token makes a new one)");
            return Some(secret);
        }
    }
    let Some(secret) = underpass_rpc::Secret::generate() else {
        underpass_log::error!("cannot make an RPC token: the system random source failed");
        return None;
    };
    if let Err(e) = store.set_setting_str(SETTING_RPC_TOKEN_HASH, &secret.stored_hex()) {
        underpass_log::warn!("cannot save the RPC token; it lasts until exit: {e}");
    }
    // Shown once: after this only its hash exists (FR-58).
    underpass_log::startup!("RPC token (new; shown only now): {}", secret.plaintext());
    Some(secret)
}

/// Start the loopback RPC server, returning its port and the channel its
/// requests arrive on (FR-57).
///
/// Requests are answered by the engine thread, which owns every torrent: the
/// server thread hands each one over and waits up to [`RPC_REPLY_WAIT`] for
/// the answer, so a caller learns what actually happened rather than
/// "queued".
pub(super) fn start_rpc(
    port: u16,
    node_id: String,
    secret: underpass_rpc::Secret,
    inbox: Waker,
) -> Option<u16> {
    let secret = std::sync::Arc::new(secret);
    let calls_tx = std::sync::Mutex::new(inbox);
    let handler = std::sync::Arc::new(move |request: underpass_rpc::Request| {
        let action = match underpass_rpc::dispatch(&request) {
            Ok(underpass_rpc::RpcAction::Health) => return underpass_rpc::health_response(&node_id, 0),
            Ok(action) => action,
            Err(response) => return response,
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        let sent = calls_tx
            .lock()
            .map(|tx| {
                tx.send(Event::Rpc(RpcCall {
                    action,
                    reply: reply_tx,
                }))
            })
            .unwrap_or(false);
        if !sent {
            return underpass_rpc::error_response(503, "the engine is shutting down");
        }
        reply_rx
            .recv_timeout(RPC_REPLY_WAIT)
            .unwrap_or_else(|_| underpass_rpc::error_response(504, "the engine did not answer in time"))
    });
    match underpass_rpc::RpcServer::bind(port, secret, handler) {
        Ok(server) => {
            let bound = server.port();
            let stop = server.stop_handle();
            std::thread::Builder::new()
                .name("underpass-rpc".into())
                .spawn(move || {
                    server.serve();
                    let _ = stop;
                })
                .ok()?;
            Some(bound)
        }
        Err(e) => {
            underpass_log::error!("cannot bind the RPC port {port}: {e}");
            None
        }
    }
}

/// Carry out one RPC request on the engine thread and build its answer
/// (FR-57). The actions go through [`handle_command`], the same path the
/// window's buttons take.
pub(super) fn answer_rpc(
    action: underpass_rpc::RpcAction,
    engines: &mut Vec<TorrentHandle>,
    store: &Store,
    publisher: &mut Publisher,
    disc: &mut Discovery,
    plugins: &mut PluginHost,
    next_magnet_id: &mut i64,
) -> underpass_rpc::Response {
    use underpass_rpc::RpcAction;
    let exists = |engines: &[TorrentHandle], id: i64| {
        engines.iter().any(|h| h.id == id && !h.is_preview())
    };
    let command = match action {
        RpcAction::Health => return underpass_rpc::ok_response("healthy"),
        RpcAction::Plugins => {
            let entries = plugins
                .registry
                .list()
                .map(|(p, on)| {
                    let mut j = underpass_rpc::endpoints::Json::object();
                    j.str_field("id", p.id)
                        .str_field("name", p.name)
                        .str_field("version", p.version)
                        .bool_field("enabled", on)
                        .finish()
                })
                .collect::<Vec<_>>()
                .join(",");
            return underpass_rpc::Response::ok(format!("{{\"plugins\":[{entries}]}}"));
        }
        RpcAction::Plugin {
            id,
            command,
            torrent,
        } => {
            return match plugins.action(
                &Command::PluginAction {
                    plugin: id,
                    command,
                    torrent,
                },
                engines,
                store,
                publisher,
            ) {
                Ok(message) => underpass_rpc::ok_response(&message),
                Err(e) => underpass_rpc::error_response(400, &e),
            };
        }
        RpcAction::List => {
            let torrents: Vec<underpass_rpc::TorrentSummary> = engines
                .iter()
                .filter(|h| !h.is_preview())
                .map(|h| {
                    let (down, up) = publisher.sampled.get(&h.id).copied().unwrap_or((0, 0));
                    let row = h.to_row((down, up));
                    underpass_rpc::TorrentSummary {
                        id: row.id,
                        name: row.name,
                        state: row.state.as_str().to_string(),
                        reason: row.reason,
                        progress: row.fraction,
                        size: row.total_length,
                        downloaded: row.downloaded,
                        uploaded: row.uploaded,
                        download_rate: row.download_rate,
                        upload_rate: row.upload_rate,
                        peers: row.connected_peers,
                    }
                })
                .collect();
            return underpass_rpc::torrents_response(&torrents);
        }
        RpcAction::AddPath { path, dir } => Command::AddTorrent {
            path,
            download_dir: dir,
        },
        RpcAction::AddMagnet { uri, dir } => Command::AddMagnet {
            uri,
            download_dir: dir,
        },
        RpcAction::Start(id)
        | RpcAction::Pause(id)
        | RpcAction::Reverify(id)
        | RpcAction::Remove { id, .. }
        | RpcAction::Deadline { id, .. }
        | RpcAction::Stream { id, .. }
        | RpcAction::SuperSeed { id, .. }
            if !exists(engines, id) =>
        {
            return underpass_rpc::error_response(404, "no torrent with that id");
        }
        RpcAction::Start(id) => Command::Start(id),
        RpcAction::Pause(id) => Command::Pause(id),
        RpcAction::Reverify(id) => Command::Reverify(id),
        RpcAction::Remove { id, delete_data } => Command::Remove { id, delete_data },
        RpcAction::Deadline { id, piece, ms } => Command::SetPieceDeadline {
            id,
            piece,
            within_ms: ms,
        },
        RpcAction::Stream { id, on } => {
            let mut picking = publisher.picking.overrides().get(&id).cloned().unwrap_or_default();
            picking.stream = on;
            Command::SetTorrentPicking { id, picking }
        }
        RpcAction::SuperSeed { id, on } => {
            let mut picking = publisher.picking.overrides().get(&id).cloned().unwrap_or_default();
            // Off is the only global value, so off follows it.
            picking.super_seed = on.then_some(true);
            Command::SetTorrentPicking { id, picking }
        }
    };
    let adding = matches!(
        command,
        Command::AddTorrent { .. } | Command::AddMagnet { .. }
    );
    let before: Vec<u64> = engines.iter().map(|h| h.key).collect();
    // Failures land in the publisher's numbered notices, which the window
    // shows too; those numbered from here on are this request's.
    publisher.collect_failures();
    let first_notice = publisher.next_notice;
    handle_command(
        &command,
        engines,
        store,
        publisher,
        disc,
        plugins,
        next_magnet_id,
    );
    publisher.collect_failures();
    let failures: Vec<String> = publisher
        .notices
        .iter()
        .filter(|n| n.seq >= first_notice)
        .map(|n| n.message.clone())
        .collect();
    if adding {
        return match engines.iter().find(|h| !before.contains(&h.key)) {
            Some(h) => underpass_rpc::added_response(h.id),
            None if failures.is_empty() => {
                underpass_rpc::error_response(409, "nothing was added; it may already be in the list")
            }
            None => underpass_rpc::error_response(400, &failures.join(" ")),
        };
    }
    if failures.is_empty() {
        underpass_rpc::ok_response("done")
    } else {
        underpass_rpc::error_response(500, &failures.join(" "))
    }
}
