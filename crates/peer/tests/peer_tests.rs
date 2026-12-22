//! Peer session tests: handshake, choke/interest, protocol violations, request
//! scheduling, and a real TCP transfer (FR-15, FR-16, NFR-26, AC-22).

use underpass_peer::{Disconnect, Event, PeerConnection, Phase};
use underpass_select::Selector;
use underpass_wire::{decode_body, encode_framed, Message};
use std::time::Duration;

const PIECE_LEN: u32 = 16 * 1024;
const PIECES: u32 = 4;

fn selector() -> Selector {
    Selector::new(PIECES, PIECE_LEN)
}

fn all_but(piece_count: u32, missing: &[u32]) -> Vec<u8> {
    let set: Vec<u32> = (0..piece_count).filter(|p| !missing.contains(p)).collect();
    underpass_wire::bitfield(piece_count, |i| set.contains(&i))
}

/// The torrent these tests connect for (BEP 3).
const INFO_HASH: [u8; 20] = [0x77; 20];

/// A connection past the handshake, with the peer identified as [0xBB; 20].
fn connected() -> PeerConnection {
    let mut c = PeerConnection::new(0, [0xAA; 20], INFO_HASH, [0; 20], [0u8; 8]);
    // Feed it the handshake a remote peer with id [0xBB; 20] would send.
    c.accept_handshake(&underpass_wire::build_local_handshake(INFO_HASH, [0xBB; 20], false))
        .unwrap();
    c
}

/// A connection where both sides offered the fast extension (BEP 6).
fn connected_fast() -> PeerConnection {
    let mut c = PeerConnection::new(0, [0xAA; 20], INFO_HASH, [0; 20], underpass_wire::local_reserved(true));
    c.accept_handshake(&underpass_wire::build_local_handshake(INFO_HASH, [0xBB; 20], true))
        .unwrap();
    assert!(c.supports_fast());
    c
}

#[test]
fn the_fast_extension_needs_both_sides() {
    let mut c = PeerConnection::new(0, [0xAA; 20], INFO_HASH, [0; 20], underpass_wire::local_reserved(true));
    c.accept_handshake(&underpass_wire::build_local_handshake(INFO_HASH, [0xBB; 20], false)).unwrap();
    assert!(!c.supports_fast());
    assert!(c.grant_allowed_fast([1]).is_empty(), "nothing is granted without it");
}

#[test]
fn with_the_fast_extension_an_empty_client_opens_with_have_none() {
    let mut c = connected_fast();
    let opening = c.activate(&mut selector());
    assert_eq!(opening.to_send[0], Message::HaveNone);
    let mut s = selector();
    for p in 0..PIECES {
        s.add_have(p);
    }
    let mut c = connected_fast();
    assert_eq!(c.activate(&mut s).to_send[0], Message::HaveAll);
}

#[test]
fn have_none_counts_as_the_bitfield() {
    let mut c = connected_fast();
    let mut s = selector();
    c.on_message(Message::HaveNone, &mut s);
    assert!(c.session().have_bitfield());
    let out = c.on_message(Message::Bitfield { bits: all_but(PIECES, &[]) }, &mut s);
    assert!(out.close.is_some(), "a second bitfield is a violation");
}

#[test]
fn with_the_fast_extension_a_choked_peers_request_is_rejected() {
    let mut c = connected_fast();
    let mut s = selector();
    let req = Message::Request { index: 1, begin: 0, length: 16_384 };
    let out = c.on_message(req, &mut s);
    assert_eq!(out.to_send, [Message::RejectRequest { index: 1, begin: 0, length: 16_384 }]);
    assert!(out.events.is_empty());
    // An allowed-fast piece is served even while choked.
    assert_eq!(c.grant_allowed_fast([1]), [Message::AllowedFast { index: 1 }]);
    let out = c.on_message(Message::Request { index: 1, begin: 0, length: 16_384 }, &mut s);
    assert!(out.to_send.is_empty());
    assert_eq!(c.queued_uploads(), 1);
}

#[test]
fn with_the_fast_extension_choking_rejects_waiting_requests_and_keeps_allowed_fast_ones() {
    let mut c = connected_fast();
    let mut s = selector();
    c.grant_allowed_fast([2]);
    c.set_choked(false);
    c.on_message(Message::Request { index: 1, begin: 0, length: 16_384 }, &mut s);
    c.on_message(Message::Request { index: 2, begin: 0, length: 16_384 }, &mut s);
    let out = c.set_choked(true);
    assert_eq!(
        out.to_send,
        [Message::choke(), Message::RejectRequest { index: 1, begin: 0, length: 16_384 }]
    );
    assert_eq!(c.queued_uploads(), 1, "the allowed-fast request stays");
}

#[test]
fn with_the_fast_extension_a_cancel_is_answered_with_a_reject() {
    let mut c = connected_fast();
    let mut s = selector();
    c.set_choked(false);
    c.on_message(Message::Request { index: 1, begin: 0, length: 16_384 }, &mut s);
    let out = c.on_message(Message::Cancel { index: 1, begin: 0, length: 16_384 }, &mut s);
    assert_eq!(out.to_send, [Message::RejectRequest { index: 1, begin: 0, length: 16_384 }]);
    let out = c.on_message(Message::Cancel { index: 1, begin: 0, length: 16_384 }, &mut s);
    assert!(out.to_send.is_empty(), "a request already gone is not rejected twice");
}

#[test]
fn with_the_fast_extension_being_choked_keeps_our_requests_until_rejected() {
    let mut c = connected_fast();
    let mut s = selector();
    c.on_message(Message::Bitfield { bits: all_but(PIECES, &[]) }, &mut s);
    c.set_interested(true);
    c.on_message(Message::Choke { choked: false }, &mut s);
    let r = c.next_request(&mut s).expect("a request");
    c.on_message(Message::Choke { choked: true }, &mut s);
    assert_eq!(c.session().outstanding_for(r.piece), 1, "a choke cancels nothing");
    c.on_message(Message::RejectRequest { index: r.piece, begin: r.begin, length: r.length }, &mut s);
    assert_eq!(c.session().outstanding_for(r.piece), 0);
    assert_eq!(s.in_flight_count(), 0, "the block goes back to the selector");
    // A block it sends after choking, unrejected, is still accepted.
    let r2 = {
        c.on_message(Message::Choke { choked: false }, &mut s);
        c.next_request(&mut s).expect("asked again")
    };
    c.on_message(Message::Choke { choked: true }, &mut s);
    let out = c.on_message(
        Message::Piece { index: r2.piece, begin: r2.begin, block: vec![0; r2.length as usize] },
        &mut s,
    );
    assert!(out.close.is_none());
    assert!(out.events.iter().any(|e| matches!(e, Event::BlockReceived { .. })));
}

#[test]
fn while_choked_only_allowed_fast_pieces_are_asked_for() {
    let mut c = connected_fast();
    let mut s = selector();
    c.on_message(Message::Bitfield { bits: all_but(PIECES, &[]) }, &mut s);
    c.set_interested(true);
    assert!(c.next_request(&mut s).is_none(), "choked and nothing allowed");
    c.on_message(Message::AllowedFast { index: 3 }, &mut s);
    let r = c.next_request(&mut s).expect("the allowed piece");
    assert_eq!(r.piece, 3);
    assert!(c.next_request(&mut s).is_none(), "its only block is on order");
}

#[test]
fn the_extension_handshake_carries_the_listen_port() {
    let mut c = connected();
    c.set_listen_port(Some(51413));
    let opening = c.activate(&mut selector());
    let payload = opening
        .to_send
        .iter()
        .find_map(|m| match m {
            Message::Extended { payload, .. } => Some(payload.clone()),
            _ => None,
        })
        .expect("an extension handshake");
    assert_eq!(underpass_wire::metadata::decode_listen_port(&payload), Some(51413));
    let mut other = connected();
    other.on_message(
        Message::ExtendedUnknown { id: underpass_wire::metadata::EXTENSION_HANDSHAKE_ID, payload },
        &mut selector(),
    );
    assert_eq!(other.peer_listen_port(), Some(51413));
}

#[test]
fn opening_exchange_respects_a_peer_without_extension_support() {
    let mut peer = connected();
    peer.accept_handshake(&underpass_wire::build_handshake(INFO_HASH, [0; 8], [0xBB; 20])).unwrap();
    let opening = peer.activate(&mut selector());
    assert!(opening.to_send.contains(&Message::interested()));
    assert!(!opening.to_send.iter().any(|msg| matches!(msg, Message::Extended { .. })));
}

#[test]
fn a_peer_without_ut_metadata_has_no_id_for_it() {
    let mut c = connected();
    let mut s = selector();
    assert_eq!(c.metadata_id(), None, "nothing advertised yet");
    // The extension handshake names ut_pex only, so there is no id to use.
    let mut map = underpass_core::bencode::Dict::new();
    map.insert_str("ut_pex", underpass_core::bencode::Value::Int(2));
    let mut top = underpass_core::bencode::Dict::new();
    top.insert_str("m", underpass_core::bencode::Value::Dict(map));
    let payload = underpass_core::bencode::encode(&underpass_core::bencode::Value::Dict(top));
    c.on_message(
        Message::ExtendedUnknown {
            id: underpass_wire::metadata::EXTENSION_HANDSHAKE_ID,
            payload,
        },
        &mut s,
    );
    assert_eq!(c.metadata_id(), None);
}

#[test]
fn a_peers_ut_metadata_id_is_recorded_and_its_messages_surface() {
    let mut c = connected();
    let mut s = selector();
    // The peer names its own id for ut_metadata, which is what we must use
    // when asking it for metadata (BEP 10).
    let mut map = underpass_core::bencode::Dict::new();
    map.insert_str(
        "ut_metadata",
        underpass_core::bencode::Value::Int(5),
    );
    let mut top = underpass_core::bencode::Dict::new();
    top.insert_str("m", underpass_core::bencode::Value::Dict(map));
    let payload = underpass_core::bencode::encode(&underpass_core::bencode::Value::Dict(top));
    let out = c.on_message(
        Message::ExtendedUnknown {
            id: underpass_wire::metadata::EXTENSION_HANDSHAKE_ID,
            payload,
        },
        &mut s,
    );
    assert_eq!(c.metadata_id(), Some(5), "the peer's id is remembered");
    assert!(out.events.is_empty(), "the handshake is not data");

    // A ut_metadata message arrives on *our* advertised id, and is surfaced
    // for the magnet's exchange (FR-21).
    let data = underpass_wire::metadata::encode_data(0, 100, &[7u8; 100]);
    let out = c.on_message(
        Message::ExtendedUnknown {
            id: underpass_wire::metadata::UT_METADATA_ID,
            payload: data.clone(),
        },
        &mut s,
    );
    assert_eq!(
        out.events,
        vec![Event::Extended {
            id: underpass_wire::metadata::UT_METADATA_ID,
            payload: data
        }]
    );

    // An extension this client does not speak is ignored, not surfaced.
    let out = c.on_message(
        Message::ExtendedUnknown {
            id: 9,
            payload: vec![1, 2, 3],
        },
        &mut s,
    );
    assert!(out.events.is_empty(), "an unknown extension is dropped");
}

#[test]
fn the_opening_exchange_advertises_ut_metadata() {
    let mut c = connected();
    let mut s = selector();
    let opening = c.activate(&mut s);
    let handshake = opening
        .to_send
        .iter()
        .find_map(|m| match m {
            Message::Extended { id, payload }
                if *id == underpass_wire::metadata::EXTENSION_HANDSHAKE_ID =>
            {
                Some(payload.clone())
            }
            _ => None,
        })
        .expect("the opening exchange carries the extension handshake");
    assert_eq!(
        underpass_wire::metadata::decode_handshake(&handshake).map(|(id, _)| id),
        Some(underpass_wire::metadata::UT_METADATA_ID),
        "and names the id we accept ut_metadata on"
    );
}

/// A connection the way the engine leaves it after the opening exchange: we
/// have declared interest and un-choked the peer, and the peer has announced
/// its pieces and un-choked us, so blocks can be requested (BEP 3).
fn downloading_with(selector: &mut Selector) -> PeerConnection {
    let mut c = connected();
    let opening = c.activate(selector);
    assert!(
        opening.to_send.contains(&Message::interested()),
        "the opening exchange declares interest"
    );
    c.on_message(
        Message::Bitfield {
            bits: all_but(selector.piece_count(), &[]),
        },
        selector,
    );
    c.on_message(Message::unchoke(), selector);
    c
}

#[test]
fn handshake_is_68_bytes_and_round_trips() {
    let c = connected();
    assert_eq!(c.handshake().len(), 68, "BEP 3 handshake length");
    assert_eq!(&c.handshake()[28..48], &INFO_HASH, "it names the torrent");
    assert_eq!(c.phase(), Phase::Ready);
    assert_eq!(c.session().remote_peer_id(), [0xBB; 20]);
}

#[test]
fn a_new_connection_starts_choked_by_us() {
    let c = connected();
    // BEP 3: we begin choked and stay so until the peer shows interest. The
    // peer's own choke state is unknown until it sends one.
    assert!(c.session().we_choked(), "we begin choked");
    assert!(!c.session().peer_interested());
    assert!(!c.session().have_bitfield());
}

#[test]
fn interest_alone_does_not_unchoke() {
    // Who gets an upload slot is the engine's choker's call (BEP 3).
    let mut c = connected();
    let mut s = selector();
    let out = c.on_message(Message::interested(), &mut s);
    assert!(out.to_send.is_empty(), "nothing sent");
    assert!(c.session().we_choked());
    assert!(c.session().peer_interested());
    assert!(out
        .events
        .contains(&Event::InterestChanged { interested: true }));
}

#[test]
fn set_choked_toggles_and_sends_once() {
    let mut c = connected();
    let out = c.set_choked(false);
    assert_eq!(out.to_send, vec![Message::unchoke()]);
    assert!(!c.session().we_choked());
    // Asking again is a no-op, no duplicate message.
    let out = c.set_choked(false);
    assert!(out.to_send.is_empty());
    let out = c.set_choked(true);
    assert_eq!(out.to_send, vec![Message::choke()]);
}

#[test]
fn set_interested_toggles_and_sends_once() {
    let mut c = connected();
    let out = c.set_interested(true);
    assert_eq!(out.to_send, vec![Message::interested()]);
    assert!(c.session().we_interested());
    let out = c.set_interested(true);
    assert!(out.to_send.is_empty());
    let out = c.set_interested(false);
    assert_eq!(out.to_send, vec![Message::not_interested()]);
}

#[test]
fn bitfield_populates_the_selector() {
    let mut c = connected();
    let mut s = selector();
    let bits = all_but(PIECES, &[2]);
    let out = c.on_message(
        Message::Bitfield { bits: bits.clone() },
        &mut s,
    );
    assert!(c.session().have_bitfield());
    assert_eq!(c.session().remote_bitfield(), &bits[..]);
    // The selector now knows this peer lacks piece 2.
    assert!(!s.peer_has_piece(0, 2));
    assert!(s.peer_has_piece(0, 1));
    assert!(out
        .events
        .contains(&Event::BitfieldChanged { pieces: PIECES }));
}

#[test]
fn have_updates_the_bitfield() {
    let mut c = connected();
    let mut s = selector();
    c.on_message(Message::Bitfield { bits: all_but(PIECES, &[]) }, &mut s);
    // Clear piece 1 by announcing a have, which only ever sets bits.
    let out = c.on_message(Message::Have { index: 1 }, &mut s);
    assert!(s.peer_has_piece(0, 1));
    assert!(out.events.contains(&Event::BitfieldChanged { pieces: PIECES }));
}

#[test]
fn have_all_marks_every_piece() {
    let mut c = connected();
    let mut s = selector();
    c.on_message(Message::HaveAll, &mut s);
    for p in 0..PIECES {
        assert!(s.peer_has_piece(0, p), "piece {p} marked held");
    }
    assert!(c.session().have_bitfield());
}

#[test]
fn a_second_bitfield_is_a_protocol_violation() {
    let mut c = connected();
    let mut s = selector();
    c.on_message(Message::Bitfield { bits: all_but(PIECES, &[]) }, &mut s);
    let out = c.on_message(Message::Bitfield { bits: all_but(PIECES, &[]) }, &mut s);
    assert_eq!(out.close, Some(Disconnect::Protocol));
    assert_eq!(c.session().counters().malformed_dropped, 1);
}

#[test]
fn have_past_the_end_is_a_protocol_violation() {
    let mut c = connected();
    let mut s = selector();
    let out = c.on_message(Message::Have { index: PIECES + 5 }, &mut s);
    assert_eq!(out.close, Some(Disconnect::Protocol));
}

#[test]
fn a_request_past_the_end_is_a_protocol_violation() {
    let mut c = connected();
    let mut s = selector();
    let out = c.on_message(
        Message::Request {
            index: 99,
            begin: 0,
            length: 16_384,
        },
        &mut s,
    );
    assert_eq!(out.close, Some(Disconnect::Protocol));
}

#[test]
fn a_request_with_a_huge_length_is_rejected() {
    let mut c = connected();
    let mut s = selector();
    let out = c.on_message(
        Message::Request {
            index: 0,
            begin: 0,
            length: 1024 * 1024, // far past the 128 KiB block limit
        },
        &mut s,
    );
    assert_eq!(out.close, Some(Disconnect::Protocol));
}

#[test]
fn unsolicited_piece_data_is_dropped_not_fatal() {
    // Unsolicited data is protocol noise, not a reason to disconnect. This
    // happens legitimately in the endgame phase, where a block is requested
    // from several seeds at once.
    let mut s = selector();
    let mut c = downloading_with(&mut s);
    let out = c.on_message(
        Message::Piece {
            index: 0,
            begin: 0,
            block: vec![0; 16],
        },
        &mut s,
    );
    assert_eq!(out.close, None, "unsolicited data is not fatal");
    assert!(out.events.is_empty());
    assert_eq!(c.session().counters().malformed_dropped, 1);
}
#[test]
fn piece_from_a_choking_peer_is_a_violation() {
    let mut c = connected();
    let mut s = selector();
    c.on_message(Message::Bitfield { bits: all_but(PIECES, &[]) }, &mut s);
    c.on_message(Message::interested(), &mut s); // we un-choke
    // Ask for a block, then have the peer choke, then deliver it.
    c.next_request(&mut s);
    c.on_message(Message::Choke { choked: true }, &mut s);
    let out = c.on_message(
        Message::Piece {
            index: 0,
            begin: 0,
            block: vec![0; 16],
        },
        &mut s,
    );
    assert_eq!(out.close, Some(Disconnect::Protocol));
    // Even unsolicited data is fatal once the peer is choking, because a
    // choking peer must send nothing at all.
    let mut c = connected();
    c.on_message(Message::Choke { choked: true }, &mut s);
    let out = c.on_message(
        Message::Piece {
            index: 0,
            begin: 0,
            block: vec![0; 16],
        },
        &mut s,
    );
    assert_eq!(out.close, Some(Disconnect::Protocol));
}

#[test]
fn a_requested_block_arrives_as_an_event() {
    let mut s = selector();
    let mut c = downloading_with(&mut s);

    let req = c.next_request(&mut s).expect("a request is scheduled");
    assert_eq!(c.session().outstanding_for(req.piece), 1);

    let out = c.on_message(
        Message::Piece {
            index: req.piece,
            begin: req.begin,
            block: vec![7u8; req.length as usize],
        },
        &mut s,
    );
    assert!(matches!(
        out.events.as_slice(),
        [Event::BlockReceived { piece, begin, data }]
            if *piece == req.piece && *begin == req.begin && data.len() == req.length as usize
    ));
    assert_eq!(c.session().downloaded(), req.length as u64);
    assert_eq!(c.session().outstanding_for(req.piece), 0, "slot freed");
    assert_eq!(out.close, None);
}

#[test]
fn a_choke_cancels_outstanding_requests() {
    let mut s = selector();
    let mut c = downloading_with(&mut s);
    c.next_request(&mut s);
    assert!(c.session().outstanding_total() > 0);

    let out = c.on_message(Message::Choke { choked: true }, &mut s);
    assert!(out.events.contains(&Event::ChokeChanged { choked: true }));
    assert_eq!(c.session().outstanding_total(), 0, "requests dropped on choke");
    assert_eq!(s.in_flight_count(), 0, "selector forgets them too");
}

#[test]
fn no_requests_while_choked_by_us() {
    let mut c = connected();
    let mut s = selector();
    c.on_message(Message::Bitfield { bits: all_but(PIECES, &[]) }, &mut s);
    c.on_message(Message::interested(), &mut s);
    c.set_choked(true);
    assert!(c.next_request(&mut s).is_none(), "no request while we choke");
}

#[test]
fn a_choked_peers_request_is_ignored() {
    let mut c = connected();
    let mut s = selector();
    let out = c.on_message(Message::Request { index: 1, begin: 0, length: 16_384 }, &mut s);
    assert!(out.events.is_empty() && out.close.is_none());
    assert_eq!(c.queued_uploads(), 0);
}

#[test]
fn choking_a_peer_drops_its_requests_but_keeps_ours() {
    let mut s = selector();
    let mut c = downloading_with(&mut s);
    let ours = c.next_request(&mut s).expect("we ask it for a block");
    c.set_choked(false);
    c.on_message(Message::Request { index: 1, begin: 0, length: 16_384 }, &mut s);
    assert_eq!(c.queued_uploads(), 1);
    c.set_choked(true);
    assert_eq!(c.queued_uploads(), 0, "its request is discarded");
    assert_eq!(c.session().outstanding_for(ours.piece), 1, "ours still stands");
}

#[test]
fn an_upload_request_becomes_an_event() {
    let mut c = connected();
    let mut s = selector();
    c.set_choked(false);
    let out = c.on_message(
        Message::Request {
            index: 1,
            begin: 0,
            length: 16_384,
        },
        &mut s,
    );
    assert!(matches!(
        out.events.as_slice(),
        [Event::BlockRequested { piece: 1, begin: 0, length: 16_384 }]
    ));
    assert_eq!(c.session().uploaded(), 16_384);
    assert_eq!(c.session().counters().blocks_sent, 1);
}

#[test]
fn cancel_withdraws_an_upload() {
    let mut c = connected();
    let mut s = selector();
    c.set_choked(false);
    c.on_message(
        Message::Request {
            index: 1,
            begin: 0,
            length: 16_384,
        },
        &mut s,
    );
    let out = c.on_message(Message::Cancel { index: 1, begin: 0, length: 0 }, &mut s);
    assert!(matches!(
        out.events.as_slice(),
        [Event::RequestCancelled { piece: 1, begin: 0 }]
    ));
    assert_eq!(c.session().counters().requests_cancelled, 1);
}

#[test]
fn keepalive_is_noted_and_resets_the_idle_clock() {
    let mut c = connected();
    let mut s = selector();
    c.tick(Duration::from_secs(10), Duration::from_secs(30));
    let out = c.on_message(Message::KeepAlive, &mut s);
    assert!(out.events.contains(&Event::KeepAlive));
    // The keep-alive reset the clock, so another 25 s does not time out.
    assert_eq!(c.tick(Duration::from_secs(25), Duration::from_secs(30)), None);
}

#[test]
fn a_silent_peer_times_out() {
    let mut c = connected();
    assert_eq!(c.tick(Duration::from_secs(31), Duration::from_secs(30)), Some(Disconnect::Timeout));
    assert_eq!(c.phase(), Phase::Closed);
    // A closed session does not time out again.
    assert_eq!(c.tick(Duration::from_secs(60), Duration::from_secs(30)), None);
}

#[test]
fn close_reports_the_reason() {
    let mut c = connected();
    let out = c.close(Disconnect::Local);
    assert_eq!(out.close, Some(Disconnect::Local));
    assert!(out.to_send.is_empty());
    assert_eq!(c.phase(), Phase::Closed);
}

#[test]
fn disconnect_reasons_have_names() {
    for (d, name) in [
        (Disconnect::Local, "local"),
        (Disconnect::Remote, "remote"),
        (Disconnect::Protocol, "protocol"),
        (Disconnect::Io, "io"),
        (Disconnect::Timeout, "timeout"),
    ] {
        assert_eq!(d.as_str(), name);
    }
}

// ---- a real transfer over TCP ----------------------------------------

/// Download a full piece from a seeder over a real TCP socket, proving the
/// encode/decode/schedule/store path works end to end (AC-8, AC-12).
#[tokio::test(flavor = "current_thread")]
async fn downloads_a_piece_over_tcp() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    // The seeder's data: one piece of recognisable bytes.
    let piece_data: Vec<u8> = (0..PIECE_LEN).map(|i| (i % 251) as u8).collect();
    let piece_hash = underpass_hash::hash_piece_v1(&piece_data);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let expected_data = piece_data.clone();

    // The seeder side: accept, handshake, send a bitfield, serve one request.
    let seeder = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();

        // Read the client's handshake (68 bytes).
        let mut hs = [0u8; 68];
        sock.read_exact(&mut hs).await.unwrap();
        assert_eq!(&hs[28..48], &INFO_HASH, "the client named this torrent");

        // Send ours.
        let our_hs = underpass_wire::build_handshake(INFO_HASH, [0u8; 8], [0xBB; 20]);
        sock.write_all(&our_hs).await.unwrap();

        // Announce what we have, un-choke the leecher so it may ask, and say
        // we want data too (BEP 3).
        let bits = underpass_wire::bitfield(1, |_| true);
        sock.write_all(&encode_framed(&Message::Bitfield { bits }).unwrap())
            .await
            .unwrap();
        sock.write_all(&encode_framed(&Message::unchoke()).unwrap())
            .await
            .unwrap();
        sock.write_all(&encode_framed(&Message::interested()).unwrap())
            .await
            .unwrap();

        // Wait for a request, then send the block.
        let mut len_buf = [0u8; 4];
        loop {
            sock.read_exact(&mut len_buf).await.unwrap();
            let len = u32::from_be_bytes(len_buf);
            if len == 0 {
                continue; // keep-alive
            }
            let mut body = vec![0u8; len as usize];
            sock.read_exact(&mut body).await.unwrap();
            let msg = decode_body(&body).unwrap();
            if let Message::Request { index, begin, length } = msg {
                let block = &piece_data[begin as usize..(begin + length) as usize];
                let piece = Message::Piece { index, begin, block: block.to_vec() };
                sock.write_all(&encode_framed(&piece).unwrap()).await.unwrap();
                break;
            }
        }
        // Keep the socket open until the client is done.
        tokio::time::sleep(Duration::from_millis(200)).await;
        piece_hash
    });

    // The leecher side: connect, handshake, request, verify.
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let mut client = PeerConnection::new(0, [0xAA; 20], INFO_HASH, [0; 20], [0u8; 8]);
    sock.write_all(&client.handshake()).await.unwrap();

    let mut hs = [0u8; 68];
    sock.read_exact(&mut hs).await.unwrap();
    client.accept_handshake(&hs).unwrap();

    let mut selector = Selector::new(1, PIECE_LEN);
    // The opening exchange, exactly as the engine sends it after a handshake.
    let opening = client.activate(&mut selector);
    for msg in &opening.to_send {
        sock.write_all(&encode_framed(msg).unwrap()).await.unwrap();
    }

    // Read the seeder's bitfield, un-choke and interest.
    let mut len_buf = [0u8; 4];
    for _ in 0..3 {
        sock.read_exact(&mut len_buf).await.unwrap();
        let len = u32::from_be_bytes(len_buf);
        let mut body = vec![0u8; len as usize];
        sock.read_exact(&mut body).await.unwrap();
        client.on_message(decode_body(&body).unwrap(), &mut selector);
    }
    assert!(selector.peer_has_piece(0, 0), "seeder has the piece");
    assert!(
        client.session().we_choked(),
        "the leecher keeps the seeder choked until its choker says otherwise"
    );
    assert!(
        !client.session().they_choked(),
        "the seeder un-choked the leecher, so requests may flow"
    );

    let req = client
        .next_request(&mut selector)
        .expect("a block is scheduled for an interested peer");
    assert_eq!(req.piece, 0);
    sock.write_all(&encode_framed(&Message::Request {
        index: req.piece,
        begin: req.begin,
        length: req.length,
    }).unwrap())
    .await
    .unwrap();

    // Read the block.
    sock.read_exact(&mut len_buf).await.unwrap();
    let len = u32::from_be_bytes(len_buf);
    let mut body = vec![0u8; len as usize];
    sock.read_exact(&mut body).await.unwrap();
    let out = client.on_message(decode_body(&body).unwrap(), &mut selector);

    let (piece, data) = match out.events.as_slice() {
        [Event::BlockReceived { piece, data, .. }] => (*piece, data.clone()),
        other => panic!("expected a block, got {other:?}"),
    };
    assert_eq!(piece, 0);
    assert_eq!(data, expected_data, "the whole piece arrived intact");
    assert_eq!(underpass_hash::hash_piece_v1(&data), piece_hash, "hash verifies");

    drop(sock);
    let _ = seeder.await.unwrap();
}


// ---- request timeouts and queue depth ------------------------------------

/// Another downloading connection on the same selector.
fn another_downloader(id: u32, selector: &mut Selector) -> PeerConnection {
    let mut c = PeerConnection::new(id, [0xAA; 20], INFO_HASH, [0; 20], [0u8; 8]);
    c.accept_handshake(&underpass_wire::build_handshake(INFO_HASH, [0u8; 8], [id as u8; 20]))
        .unwrap();
    c.activate(selector);
    c.on_message(Message::Bitfield { bits: all_but(selector.piece_count(), &[]) }, selector);
    c.on_message(Message::unchoke(), selector);
    c
}

/// Ask `c` for everything it will take.
fn fill(c: &mut PeerConnection, s: &mut Selector) -> Vec<(u32, u32)> {
    let mut asked = Vec::new();
    while let Some(r) = c.next_request(s) {
        asked.push((r.piece, r.begin));
    }
    asked
}

#[test]
fn a_peer_that_never_answers_gives_its_blocks_back() {
    // 32 blocks: the silent peer and a busy one take 16 each, so none is
    // free and the endgame is not in play.
    let mut s = Selector::new(8, 64 * 1024);
    let mut silent = downloading_with(&mut s);
    let mut asked = fill(&mut silent, &mut s);
    let mut busy = another_downloader(1, &mut s);
    assert_eq!(fill(&mut busy, &mut s).len(), 16);
    assert_eq!(s.in_flight_count(), 32);

    // Not yet: the peer is still within its time.
    let soon = std::time::Instant::now() + underpass_peer::REQUEST_TIMEOUT / 2;
    assert!(silent.expire_requests(soon, &mut s).is_empty());

    let late = std::time::Instant::now() + underpass_peer::REQUEST_TIMEOUT + Duration::from_secs(1);
    let cancels = silent.expire_requests(late, &mut s);
    assert_eq!(cancels.len(), asked.len(), "a cancel per block it held");
    assert!(cancels.iter().all(|m| matches!(m, Message::Cancel { .. })));
    assert_eq!(silent.session().outstanding_total(), 0);
    assert_eq!(silent.session().counters().requests_timed_out, 1);
    assert_eq!(s.in_flight_count(), 16);

    // A new peer gets exactly those blocks, and the silent one is left alone.
    let mut fresh = another_downloader(2, &mut s);
    let mut reissued = fill(&mut fresh, &mut s);
    asked.sort();
    reissued.sort();
    assert_eq!(reissued, asked);
    assert!(silent.session().is_snubbed(late));
    assert!(silent.next_request(&mut s).is_none());
    assert!(!silent.session().is_snubbed(late + underpass_peer::SNUB_PAUSE));
}

#[test]
fn a_peer_that_keeps_delivering_is_never_timed_out() {
    let mut s = Selector::new(64, 64 * 1024);
    let mut c = downloading_with(&mut s);
    let mut asked = fill(&mut c, &mut s);
    // It delivers one block just now, so its clock starts again.
    let (piece, begin) = asked.remove(0);
    c.on_message(Message::Piece { index: piece, begin, block: vec![0; 16 * 1024] }, &mut s);
    let within = std::time::Instant::now() + underpass_peer::REQUEST_TIMEOUT - Duration::from_secs(1);
    assert!(c.expire_requests(within, &mut s).is_empty());
    assert_eq!(c.session().outstanding_total(), asked.len());
}

#[test]
fn the_queue_follows_the_peers_speed() {
    assert_eq!(underpass_peer::request_depth_for(0.0), underpass_peer::MIN_REQUEST_DEPTH);
    // 2 s of 160 KiB/s is 20 blocks.
    assert_eq!(underpass_peer::request_depth_for(160.0 * 1024.0), 20);
    assert_eq!(underpass_peer::request_depth_for(100e6), underpass_peer::MAX_REQUEST_DEPTH);

    let mut s = Selector::new(64, 64 * 1024).with_pipeline_depth(250);
    let mut c = downloading_with(&mut s);
    assert_eq!(fill(&mut c, &mut s).len(), underpass_peer::INITIAL_REQUEST_DEPTH as usize);
    // A second of nothing arriving shrinks it to the minimum...
    let t0 = std::time::Instant::now();
    c.sample_rate(t0);
    c.sample_rate(t0 + Duration::from_secs(1));
    assert_eq!(c.session().request_depth(), underpass_peer::MIN_REQUEST_DEPTH);
}

#[test]
fn a_peer_that_keeps_asking_while_choked_is_dropped_as_a_flood() {
    // A choked peer's requests are refused; one that keeps sending them
    // past any honest race with our choke is flooding us (PLAN-safety.md S6).
    let mut c = connected_fast();
    let mut s = selector();
    let mut closed = None;
    for n in 0..=underpass_peer::MAX_EXCESS_REQUESTS {
        let out = c.on_message(Message::Request { index: n % PIECES, begin: 0, length: 16_384 }, &mut s);
        if out.close.is_some() {
            closed = Some((n, out.close));
            break;
        }
    }
    assert_eq!(closed, Some((underpass_peer::MAX_EXCESS_REQUESTS, Some(Disconnect::Protocol))));
}

#[test]
fn requests_that_are_served_forgive_earlier_refusals() {
    let mut c = connected_fast();
    let mut s = selector();
    // Every piece may be fetched while choked, so each request is taken
    // until the upload queue fills; the queue is emptied as it would be by
    // sending, and the refusals never add up to a flood.
    c.grant_allowed_fast(0..PIECES);
    for round in 0..40u32 {
        for begin in 0..underpass_peer::MAX_QUEUED_UPLOADS as u32 + 20 {
            let out = c.on_message(Message::Request { index: round % PIECES, begin: begin * 16, length: 16 }, &mut s);
            assert!(out.close.is_none(), "round {round}");
        }
        for begin in 0..underpass_peer::MAX_QUEUED_UPLOADS as u32 + 20 {
            c.upload_served(round % PIECES, begin * 16);
        }
        assert_eq!(c.queued_uploads(), 0);
    }
}
