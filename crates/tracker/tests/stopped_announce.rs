//! The `stopped` announce a torrent sends when it pauses, is removed, or the
//! client exits (BEP 3), against an HTTP tracker on the loopback interface.

use underpass_tracker::{Announce, Announcer};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const INFO_HASH: [u8; 20] = [0x11; 20];
const PEER_ID: [u8; 20] = [0x22; 20];

/// A tracker that answers every request with an empty peer list and reports
/// each request line it saw.
fn answering_tracker() -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/announce", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 4096];
            let mut raw = Vec::new();
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw.extend_from_slice(&buf[..n]),
                }
            }
            let text = String::from_utf8_lossy(&raw);
            let line = text.lines().next().unwrap_or_default().to_string();
            let body = b"d8:intervali1800e5:peers0:e";
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    (url, rx)
}

fn announcer(url: &str) -> Announcer {
    Announcer::new(Announce::new(INFO_HASH, PEER_ID, 6881, 1000), vec![(url.to_string(), 0)], 0)
}

#[test]
fn a_tracker_that_answered_is_told_we_stopped() {
    let (url, seen) = answering_tracker();
    let mut a = announcer(&url);
    a.run();
    let first = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(first.contains("event=started"), "{first}");
    assert!(a.due().is_empty(), "the next announce waits an interval");

    let stop = a.stop(10, 20, 30).expect("the tracker answered, so it is told");
    assert_eq!(stop.trackers(), std::slice::from_ref(&url));
    assert_eq!(stop.send(Duration::from_secs(2)), 1);
    let line = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(line.contains("event=stopped"), "{line}");
    assert!(line.contains("uploaded=10"), "{line}");
    assert!(line.contains("left=30"), "{line}");
    assert!(line.contains("numwant=0"), "{line}");

    // A restart announces at once rather than after the old interval.
    assert_eq!(a.due(), vec![url]);
    // And the tracker is not told twice.
    assert!(a.stop(10, 20, 30).is_none());
}

#[test]
fn an_edited_list_stops_what_went_and_starts_what_came() {
    let (kept, kept_seen) = answering_tracker();
    let (gone, gone_seen) = answering_tracker();
    let (new, new_seen) = answering_tracker();
    let next = |seen: &mpsc::Receiver<String>| seen.recv_timeout(Duration::from_secs(5)).unwrap();
    let request = Announce::new(INFO_HASH, PEER_ID, 6881, 1000);
    let mut a = Announcer::new(request, vec![(kept.clone(), 0), (gone.clone(), 0)], 0);
    a.run();
    next(&kept_seen);
    next(&gone_seen);

    // Later in the session, before the next announce is due.
    a.tick(1000);
    a.set_progress(0, 0, 1000, underpass_tracker::Event::None);
    let stop = a.set_trackers(vec![(new.clone(), 0), (kept.clone(), 1)], 1, 2, 3).expect("one that knew us went");
    assert_eq!(stop.trackers(), std::slice::from_ref(&gone));
    assert_eq!(stop.send(Duration::from_secs(2)), 1);
    assert!(next(&gone_seen).contains("event=stopped"));

    // Only the new tracker is due; the kept one waits its interval out.
    assert_eq!(a.due(), vec![new.clone()]);
    a.run();
    assert!(next(&new_seen).contains("event=started"));
    assert!(a.due().is_empty(), "the new tracker's interval counts from now");
    assert!(kept_seen.try_recv().is_err());

    // The same list again owes nobody anything.
    assert!(a.set_trackers(vec![(new, 0), (kept.clone(), 1)], 0, 0, 0).is_none());
    a.tick(1000);
    assert_eq!(a.due(), vec![kept]);
    a.run();
    assert!(!next(&kept_seen).contains("event="), "a tracker that knows us is not told started again");
}

#[test]
fn a_tracker_that_never_answered_is_not_told() {
    // Nothing listens on port 9 of the loopback, so the announce fails.
    let mut a = announcer("http://127.0.0.1:9/announce");
    a.run();
    assert!(a.stop(0, 0, 1000).is_none());
}

#[test]
fn a_silent_tracker_costs_no_more_than_the_timeout() {
    // It accepts the connection and then never replies.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent = format!("http://{}/announce", listener.local_addr().unwrap());
    thread::spawn(move || {
        let _held: Vec<_> = listener.incoming().take(1).collect();
        thread::sleep(Duration::from_secs(10));
    });
    let started = Instant::now();
    let reply = underpass_tracker::http::get_within(&format!("{silent}?event=stopped"), Duration::from_millis(300));
    assert!(reply.is_err());
    assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
}

#[test]
fn a_hybrid_announces_and_stops_in_both_swarms() {
    // BEP 52: a hybrid is in its v1 swarm and its v2 swarm, so each tracker
    // hears of it under both hashes, and is told of the stop under both.
    let (url, seen) = answering_tracker();
    let mut a = announcer(&url);
    a.set_v2_hash(Some([0x33; 20]));
    a.run();
    let lines: Vec<String> = (0..2).map(|_| seen.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
    let v1 = "info_hash=%11%11%11%11%11%11%11%11%11%11%11%11%11%11%11%11%11%11%11%11";
    // 0x33 is "3", which is sent as itself.
    let v2 = "info_hash=33333333333333333333&";
    assert!(lines[0].contains(v1) && lines[1].contains(v2), "{lines:?}");
    assert!(lines.iter().all(|l| l.contains("event=started")), "{lines:?}");
    assert_eq!(a.stop(0, 0, 0).unwrap().send(Duration::from_secs(2)), 1, "acked under the torrent's own hash");
    let stops: Vec<String> = (0..2).map(|_| seen.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
    assert!(stops.iter().any(|l| l.contains(v1)) && stops.iter().any(|l| l.contains(v2)), "{stops:?}");
    assert!(stops.iter().all(|l| l.contains("event=stopped")), "{stops:?}");

    // A v2-only torrent's v2 hash is its own: announced once.
    let (url, seen) = answering_tracker();
    let mut a = announcer(&url);
    a.set_v2_hash(Some(INFO_HASH));
    a.run();
    seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(seen.recv_timeout(Duration::from_millis(500)).is_err(), "no second announce");
}
