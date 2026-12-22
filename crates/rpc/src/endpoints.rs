//! The RPC endpoints (FR-57).
//!
//! The server holds no torrent state: each request becomes an [`RpcAction`]
//! that the engine carries out. That keeps the RPC layer from sharing mutable
//! state with the engine, and means an endpoint cannot corrupt a download
//! (FR-42, D-11).

use crate::server::{Request, Response};
use std::sync::mpsc::Sender;

/// What the engine should do about a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcAction {
    /// Report the torrents and their state.
    List,
    /// Add a `.torrent` from a path, saving into `dir` when given.
    AddPath { path: String, dir: Option<String> },
    /// Add a magnet link, saving into `dir` when given.
    AddMagnet { uri: String, dir: Option<String> },
    Start(i64),
    Pause(i64),
    /// Remove a torrent, optionally deleting its data.
    Remove { id: i64, delete_data: bool },
    /// Re-verify a torrent.
    Reverify(i64),
    /// Nothing: a health check.
    Health,
    Plugins,
    Plugin {id:String,command:String,torrent:Option<i64>},
    /// Want `piece` of torrent `id` within `ms` milliseconds, or drop its
    /// deadline when `ms` is absent.
    Deadline { id: i64, piece: u32, ms: Option<u64> },
    /// Stream torrent `id` (`Some(true)`), stop (`Some(false)`), or follow
    /// the global setting (`None`, from `"on":"default"`).
    Stream { id: i64, on: Option<bool> },
    /// Super-seed torrent `id` while it seeds (`true`) or not (`false`).
    SuperSeed { id: i64, on: bool },
}

/// A tiny JSON writer.
///
/// The RPC surface returns flat objects of strings, numbers, and string lists,
/// so a full JSON library would cost more than it saves (C-2). Strings are
/// escaped, so a torrent name with a quote cannot break the response.
pub struct Json {
    buf: String,
}

impl Json {
    pub fn object() -> Self {
        Self {
            buf: String::from("{"),
        }
    }

    fn sep(&mut self) {
        if !self.buf.ends_with('{') {
            self.buf.push(',');
        }
    }

    pub fn str_field(&mut self, key: &str, value: &str) -> &mut Self {
        self.sep();
        self.buf.push('"');
        self.buf.push_str(&escape(key));
        self.buf.push_str("\":\"");
        self.buf.push_str(&escape(value));
        self.buf.push('"');
        self
    }

    pub fn num_field(&mut self, key: &str, value: i64) -> &mut Self {
        self.sep();
        self.buf.push('"');
        self.buf.push_str(&escape(key));
        self.buf.push_str("\":");
        self.buf.push_str(&value.to_string());
        self
    }

    pub fn bool_field(&mut self, key: &str, value: bool) -> &mut Self {
        self.sep();
        self.buf.push('"');
        self.buf.push_str(&escape(key));
        self.buf.push_str("\":");
        self.buf.push_str(if value { "true" } else { "false" });
        self
    }

    pub fn finish(&mut self) -> String {
        self.buf.push('}');
        std::mem::take(&mut self.buf)
    }
}

/// Escape a string for JSON, so a name with a quote or a control character
/// cannot produce malformed output.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Pull a string value out of a small flat JSON object.
///
/// Only the shapes the RPC accepts are handled: a single key at the top
/// level, with a string or number value. Anything else is `None`, which the
/// caller reports as a bad request rather than guessing.
pub fn field(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = body.find(&needle)? + needle.len();
    let rest = body[start..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    if let Some(inner) = rest.strip_prefix('"') {
        // A quoted string, honouring escapes.
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(out),
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => out.push(other),
                    None => break,
                },
                c => out.push(c),
            }
        }
        Some(out)
    } else {
        // A bare token: a number or a literal.
        let end = rest
            .find(|c: char| c == ',' || c == '}' || c.is_whitespace())
            .unwrap_or(rest.len());
        (end > 0).then(|| rest[..end].to_string())
    }
}

/// Turn a request into an action, or a response for a bad request.
pub fn dispatch(request: &Request) -> Result<RpcAction, Response> {
    let path = request.path.as_str();
    let body = request.body.as_str();
    match (request.method.as_str(), path) {
        ("GET","/rpc/plugins")=>Ok(RpcAction::Plugins),
        ("POST","/rpc/plugins")=>Err(Response::status(405,"{}")),
        (method,path) if path.starts_with("/rpc/plugin/")=>{
            if method!="POST"{return Err(Response::status(405,"{}"));}
            let (id,command)=path[12..].split_once('/').ok_or_else(||bad("missing plugin command"))?;
            let valid=|s:&str| !s.is_empty() && s.bytes().all(|b|b.is_ascii_alphanumeric() || b==b'-' || b==b'_');
            if !valid(id)||!valid(command){return Err(bad("invalid plugin command"));}
            Ok(RpcAction::Plugin{id:id.into(),command:command.into(),torrent:id_from(body)})
        }
        ("POST", "/rpc/deadline") => {
            let id = id_from(body).ok_or_else(|| bad("deadline needs an id"))?;
            let piece = field(body, "piece")
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| bad("deadline needs a piece"))?;
            let ms = match field(body, "ms") {
                None => None,
                Some(v) => Some(v.parse().map_err(|_| bad("ms must be a whole number"))?),
            };
            Ok(RpcAction::Deadline { id, piece, ms })
        }
        ("POST", "/rpc/stream") => {
            let id = id_from(body).ok_or_else(|| bad("stream needs an id"))?;
            let on = match field(body, "on").as_deref() {
                Some("true") => Some(true),
                Some("false") => Some(false),
                Some("default") => None,
                _ => return Err(bad("stream needs \"on\": true, false or \"default\"")),
            };
            Ok(RpcAction::Stream { id, on })
        }
        ("POST", "/rpc/superseed") => {
            let id = id_from(body).ok_or_else(|| bad("superseed needs an id"))?;
            let on = match field(body, "on").as_deref() {
                Some("true") => true,
                Some("false") => false,
                _ => return Err(bad("superseed needs \"on\": true or false")),
            };
            Ok(RpcAction::SuperSeed { id, on })
        }
        ("GET", "/rpc/health") => Ok(RpcAction::Health),
        ("GET", "/rpc/torrents") => Ok(RpcAction::List),
        ("POST", "/rpc/add") => {
            let dir = field(body, "dir").filter(|d| !d.trim().is_empty());
            if let Some(p) = field(body, "path") {
                if p.is_empty() {
                    return Err(bad("path is empty"));
                }
                return Ok(RpcAction::AddPath { path: p, dir });
            }
            if let Some(m) = field(body, "magnet") {
                if m.is_empty() {
                    return Err(bad("magnet is empty"));
                }
                return Ok(RpcAction::AddMagnet { uri: m, dir });
            }
            Err(bad("add needs a path or a magnet"))
        }
        ("POST", "/rpc/start") => id_from(body)
            .map(RpcAction::Start)
            .ok_or_else(|| bad("start needs an id")),
        ("POST", "/rpc/pause") => id_from(body)
            .map(RpcAction::Pause)
            .ok_or_else(|| bad("pause needs an id")),
        ("POST", "/rpc/reverify") => id_from(body)
            .map(RpcAction::Reverify)
            .ok_or_else(|| bad("reverify needs an id")),
        ("POST", "/rpc/remove") => {
            let Some(id) = id_from(body) else {
                return Err(bad("remove needs an id"));
            };
            let delete = field(body, "delete_data")
                .map(|v| v == "true")
                .unwrap_or(false);
            Ok(RpcAction::Remove {
                id,
                delete_data: delete,
            })
        }
        // A known path with the wrong method is 405, not 404.
        ("GET", "/rpc/add")
        | ("GET", "/rpc/start")
        | ("GET", "/rpc/pause")
        | ("GET", "/rpc/remove")
        | ("GET", "/rpc/reverify")
        | ("GET", "/rpc/deadline")
        | ("GET", "/rpc/stream")
        | ("GET", "/rpc/superseed")
        | ("POST", "/rpc/torrents")
        | ("POST", "/rpc/health") => Err(Response::status(
            405,
            "{\"error\":\"method not allowed\"}",
        )),
        ("GET", _) | ("POST", _) => Err(Response::status(
            404,
            "{\"error\":\"no such endpoint\"}",
        )),
        _ => Err(Response::status(
            405,
            "{\"error\":\"method not allowed\"}",
        )),
    }
}

fn id_from(body: &str) -> Option<i64> {
    field(body, "id").and_then(|v| v.parse().ok())
}

fn bad(message: &str) -> Response {
    let mut j = Json::object();
    j.str_field("error", message);
    Response::status(400, j.finish())
}

/// Build the response for a health check.
pub fn health_response(node_id: &str, dht_nodes: u32) -> Response {
    let mut j = Json::object();
    j.bool_field("ok", true);
    j.str_field("node_id", node_id);
    j.num_field("dht_nodes", i64::from(dht_nodes));
    Response::ok(j.finish())
}

/// One torrent, as `GET /rpc/torrents` reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct TorrentSummary {
    pub id: i64,
    pub name: String,
    /// The state as the window names it: `downloading`, `seeding`,
    /// `paused`, and so on.
    pub state: String,
    /// Why the torrent is in that state, when there is a reason.
    pub reason: Option<String>,
    /// 0.0 to 1.0.
    pub progress: f32,
    pub size: u64,
    pub downloaded: u64,
    pub uploaded: u64,
    /// Bytes per second.
    pub download_rate: u64,
    pub upload_rate: u64,
    pub peers: u32,
}

/// Build the response listing torrents.
pub fn torrents_response(torrents: &[TorrentSummary]) -> Response {
    let mut body = String::from("{\"ok\":true,\"torrents\":[");
    for (i, t) in torrents.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        let mut j = Json::object();
        j.num_field("id", t.id)
            .str_field("name", &t.name)
            .str_field("state", &t.state);
        if let Some(reason) = &t.reason {
            j.str_field("reason", reason);
        }
        j.num_field("percent", (f64::from(t.progress) * 100.0).floor() as i64)
            .num_field("size", t.size as i64)
            .num_field("downloaded", t.downloaded as i64)
            .num_field("uploaded", t.uploaded as i64)
            .num_field("download_rate", t.download_rate as i64)
            .num_field("upload_rate", t.upload_rate as i64)
            .num_field("peers", i64::from(t.peers));
        body.push_str(&j.finish());
    }
    body.push_str("]}");
    Response::ok(body)
}

/// Build the response for a torrent that was just added.
pub fn added_response(id: i64) -> Response {
    let mut j = Json::object();
    j.bool_field("ok", true);
    j.num_field("id", id);
    Response::ok(j.finish())
}

/// Build the response listing torrents.
pub fn list_response(rows: &[(&str, &str, f32, u64, u64, i64)]) -> Response {
    // The array is written directly: `Json` builds flat objects, and this is
    // the one place a list is needed. Building the whole body by hand avoids
    // the mistake of splicing a second object onto a partially closed one.
    let mut body = String::from("{\"ok\":true,\"torrents\":[");
    for (i, (id, name, fraction, down, up, peers)) in rows.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        body.push_str(&format!(
            "{{\"id\":{},\"name\":\"{}\",\"percent\":{},\"downloaded\":{},\"uploaded\":{},\"peers\":{}}}",
            id.parse::<i64>().unwrap_or(0),
            escape(name),
            (*fraction * 100.0) as i64,
            down,
            up,
            peers
        ));
    }
    body.push_str("]}");
    Response::ok(body)
}

/// Build the response acknowledging an action.
pub fn ok_response(message: &str) -> Response {
    let mut j = Json::object();
    j.bool_field("ok", true);
    j.str_field("message", message);
    Response::ok(j.finish())
}

/// Build the error response.
pub fn error_response(status: u16, message: &str) -> Response {
    let mut j = Json::object();
    j.bool_field("ok", false);
    j.str_field("error", message);
    Response::status(status, j.finish())
}

/// A channel of actions for the engine to carry out.
pub type ActionSender = Sender<RpcAction>;

#[cfg(test)]
mod tests {
    use super::*;

    fn req(method: &str, path: &str, body: &str) -> Request {
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("host".into(), "127.0.0.1".into());
        Request {
            method: method.into(),
            path: path.into(),
            headers,
            body: body.into(),
        }
    }

    #[test]
    fn health_and_list_are_get_only() {
        assert_eq!(dispatch(&req("GET", "/rpc/health", "")).unwrap(), RpcAction::Health);
        assert_eq!(dispatch(&req("GET", "/rpc/torrents", "")).unwrap(), RpcAction::List);
    }

    #[test]
    fn add_accepts_a_path_or_a_magnet() {
        let r = dispatch(&req("POST", "/rpc/add", r#"{"path":"C:\\a.torrent"}"#)).unwrap();
        assert_eq!(r, RpcAction::AddPath { path: r"C:\a.torrent".to_string(), dir: None });

        let r = dispatch(&req("POST", "/rpc/add", r#"{"magnet":"magnet:?xt=urn:btih:aa"}"#)).unwrap();
        assert_eq!(r, RpcAction::AddMagnet { uri: "magnet:?xt=urn:btih:aa".to_string(), dir: None });

        let r = dispatch(&req("POST", "/rpc/add", r#"{"path":"a.torrent","dir":"D:\\x"}"#)).unwrap();
        assert_eq!(r, RpcAction::AddPath { path: "a.torrent".to_string(), dir: Some(r"D:\x".to_string()) });
    }

    #[test]
    fn add_without_a_path_or_magnet_is_a_bad_request() {
        let r = dispatch(&req("POST", "/rpc/add", "{}"));
        assert_eq!(r.unwrap_err().status, 400);
    }

    #[test]
    fn control_endpoints_need_an_id() {
        assert_eq!(
            dispatch(&req("POST", "/rpc/start", r#"{"id":7}"#)).unwrap(),
            RpcAction::Start(7)
        );
        assert_eq!(
            dispatch(&req("POST", "/rpc/pause", r#"{"id":7}"#)).unwrap(),
            RpcAction::Pause(7)
        );
        assert_eq!(
            dispatch(&req("POST", "/rpc/reverify", r#"{"id":7}"#)).unwrap(),
            RpcAction::Reverify(7)
        );
        // A missing id is a bad request, not a silent no-op.
        assert_eq!(dispatch(&req("POST", "/rpc/start", "{}")).unwrap_err().status, 400);
    }

    #[test]
    fn remove_defaults_to_keeping_the_data() {
        let r = dispatch(&req("POST", "/rpc/remove", r#"{"id":3}"#)).unwrap();
        assert_eq!(r, RpcAction::Remove { id: 3, delete_data: false });
        let r = dispatch(&req("POST", "/rpc/remove", r#"{"id":3,"delete_data":true}"#)).unwrap();
        assert_eq!(r, RpcAction::Remove { id: 3, delete_data: true });
    }

    #[test]
    fn an_unknown_endpoint_is_a_404() {
        assert_eq!(dispatch(&req("GET", "/rpc/nope", "")).unwrap_err().status, 404);
    }

    #[test]
    fn deadline_and_stream_parse_their_fields() {
        assert_eq!(
            dispatch(&req("POST", "/rpc/deadline", r#"{"id":4,"piece":12,"ms":1500}"#)).unwrap(),
            RpcAction::Deadline { id: 4, piece: 12, ms: Some(1500) }
        );
        assert_eq!(
            dispatch(&req("POST", "/rpc/deadline", r#"{"id":4,"piece":12}"#)).unwrap(),
            RpcAction::Deadline { id: 4, piece: 12, ms: None }
        );
        assert_eq!(dispatch(&req("POST", "/rpc/deadline", r#"{"id":4}"#)).unwrap_err().status, 400);
        assert_eq!(
            dispatch(&req("POST", "/rpc/stream", r#"{"id":4,"on":true}"#)).unwrap(),
            RpcAction::Stream { id: 4, on: Some(true) }
        );
        assert_eq!(
            dispatch(&req("POST", "/rpc/stream", r#"{"id":4,"on":"default"}"#)).unwrap(),
            RpcAction::Stream { id: 4, on: None }
        );
        assert_eq!(dispatch(&req("GET", "/rpc/stream", "")).unwrap_err().status, 405);
        assert_eq!(
            dispatch(&req("POST", "/rpc/superseed", r#"{"id":4,"on":true}"#)).unwrap(),
            RpcAction::SuperSeed { id: 4, on: true }
        );
        assert_eq!(dispatch(&req("POST", "/rpc/superseed", r#"{"id":4}"#)).unwrap_err().status, 400);
        assert_eq!(dispatch(&req("GET", "/rpc/superseed", "")).unwrap_err().status, 405);
    }

    #[test]
    fn a_wrong_method_is_a_405() {
        assert_eq!(dispatch(&req("POST", "/rpc/health", "")).unwrap_err().status, 405);
        assert_eq!(dispatch(&req("DELETE", "/rpc/torrents", "")).unwrap_err().status, 405);
    }

    #[test]
    fn a_field_is_read_from_a_flat_object() {
        assert_eq!(field(r#"{"path":"a"}"#, "path").as_deref(), Some("a"));
        assert_eq!(field(r#"{"id":42}"#, "id").as_deref(), Some("42"));
        assert_eq!(field(r#"{"flag":true}"#, "flag").as_deref(), Some("true"));
        assert_eq!(field(r#"{"other":1}"#, "path"), None);
    }

    #[test]
    fn an_escaped_string_field_is_unescaped() {
        assert_eq!(field(r#"{"path":"a\\b"}"#, "path").as_deref(), Some("a\\b"));
        assert_eq!(field(r#"{"name":"say \"hi\""}"#, "name").as_deref(), Some("say \"hi\""));
    }

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(escape("plain"), "plain");
        assert_eq!(escape("a\"b"), "a\\\"b");
        assert_eq!(escape("a\\b"), "a\\\\b");
        assert_eq!(escape("a\nb"), "a\\nb");
    }

    #[test]
    fn a_name_with_a_quote_cannot_break_the_response() {
        // A torrent named with a quote must not produce invalid JSON.
        let rows = [("1", "evil\"name", 0.5, 0u64, 0u64, 0i64)];
        let response = list_response(&rows);
        let body = &response.body;
        assert!(body.contains("evil\\\"name"), "the quote is escaped: {body}");
        assert_eq!(body.matches('{').count(), body.matches('}').count(), "braces balance");
    }

    #[test]
    fn the_health_response_carries_the_node_id() {
        let r = health_response("abcdef", 12);
        assert!(r.body.contains("\"ok\":true"));
        assert!(r.body.contains("\"node_id\":\"abcdef\""));
        assert!(r.body.contains("\"dht_nodes\":12"));
    }

    #[test]
    fn the_list_response_holds_every_row() {
        let rows = [
            ("1", "one", 0.25, 100u64, 50u64, 2i64),
            ("2", "two", 1.0, 200u64, 75u64, 5i64),
        ];
        let r = list_response(&rows);
        assert!(r.body.contains("\"name\":\"one\""));
        assert!(r.body.contains("\"name\":\"two\""));
        assert!(r.body.contains("\"percent\":100"), "one is at 100%: {}", r.body);
        assert_eq!(r.body.matches("\"id\":").count(), 2);
    }
}
