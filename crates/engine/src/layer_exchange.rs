//! Fetching a v2 torrent's piece layers from peers (BEP 52).
//!
//! Metadata from peers is the info dictionary alone. A file of one piece is
//! checked against its `pieces root`, but a longer file's pieces need its
//! piece layer, which lives outside `info`. This asks peers that set the v2
//! bit for each such layer with `hash request`, in spans of up to 512 hashes
//! and no proof, and takes a layer only once all of it hashes up to the
//! file's root. One peer fetches a whole file, so a wrong layer is that
//! peer's: it is not asked for the file again, and another peer is.

use std::time::{Duration, Instant};
use underpass_core::torrent::NeededLayer;
use underpass_peer::PeerId;
use underpass_wire::{HashSpan, Message};

/// The most hashes one request asks for (BEP 52: SHOULD NOT exceed 512).
pub const SPAN: u32 = 512;

/// How long a peer has to finish a file's layer before another is asked.
pub const LAYER_TIMEOUT: Duration = Duration::from_secs(30);

/// What a reply did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerStep {
    /// Not from the peer fetching that file, or for no file: dropped.
    Ignored,
    /// Hashes were taken; the file is not complete yet.
    Progress,
    /// A file's layer is complete and hashes to its root.
    FileDone,
    /// The peer refused, or sent a layer that does not hash to the root; it
    /// is not asked for this file again.
    FileFailed { peer: PeerId },
}

struct FileLayer {
    need: NeededLayer,
    hashes: Vec<Option<[u8; 32]>>,
    /// The peer fetching it, and since when.
    fetcher: Option<(PeerId, Instant)>,
    refused: Vec<PeerId>,
    done: bool,
}

impl FileLayer {
    fn span_length(&self) -> u32 {
        self.need.pieces.max(2).next_power_of_two().min(SPAN)
    }

    fn reset(&mut self, refuse: bool) -> Option<PeerId> {
        let peer = self.fetcher.take().map(|(p, _)| p);
        if let (true, Some(p)) = (refuse, peer) {
            self.refused.push(p);
        }
        self.hashes.iter_mut().for_each(|h| *h = None);
        peer
    }
}

/// The piece layers one torrent still needs, and who is fetching each.
pub struct LayerExchange {
    piece_length: u32,
    base_layer: u32,
    files: Vec<FileLayer>,
}

impl LayerExchange {
    pub fn new(piece_length: u32, needed: Vec<NeededLayer>) -> Self {
        let files = needed
            .into_iter()
            .map(|need| FileLayer {
                hashes: vec![None; need.pieces as usize],
                need,
                fetcher: None,
                refused: Vec::new(),
                done: false,
            })
            .collect();
        Self { piece_length, base_layer: underpass_hash::piece_levels(piece_length), files }
    }

    pub fn is_complete(&self) -> bool {
        self.files.iter().all(|f| f.done)
    }

    /// How many files' layers are in, out of how many are needed.
    pub fn progress(&self) -> (usize, usize) {
        (self.files.iter().filter(|f| f.done).count(), self.files.len())
    }

    /// The requests to send now: every span of each file nobody is fetching,
    /// to a peer from `peers` (those that set the v2 bit) not yet refused
    /// for it. A fetch that ran past [`LAYER_TIMEOUT`] passes to another.
    pub fn requests(&mut self, peers: &[PeerId], now: Instant) -> Vec<(PeerId, HashSpan)> {
        let mut out = Vec::new();
        let mut turn = 0usize;
        for file in self.files.iter_mut().filter(|f| !f.done) {
            if let Some((_, since)) = file.fetcher {
                if now.duration_since(since) < LAYER_TIMEOUT {
                    continue;
                }
                file.reset(true);
            }
            let candidates: Vec<PeerId> = peers.iter().copied().filter(|p| !file.refused.contains(p)).collect();
            if candidates.is_empty() {
                continue;
            }
            // Spread files over peers rather than piling them on the first.
            let peer = candidates[turn % candidates.len()];
            turn += 1;
            file.fetcher = Some((peer, now));
            let length = file.span_length();
            for index in (0..file.need.pieces).step_by(length as usize) {
                let span = HashSpan { root: file.need.root, base_layer: self.base_layer, index, length, proof_layers: 0 };
                out.push((peer, span));
            }
        }
        out
    }

    /// Take a `hashes` or `hash reject` from `peer`.
    pub fn on_reply(&mut self, peer: PeerId, reply: &Message) -> LayerStep {
        let (span, hashes) = match reply {
            Message::Hashes { span, hashes } => (span, Some(hashes)),
            Message::HashReject(span) => (span, None),
            _ => return LayerStep::Ignored,
        };
        let base_layer = self.base_layer;
        let piece_length = self.piece_length;
        let Some(file) = self
            .files
            .iter_mut()
            .find(|f| !f.done && f.need.root == span.root && f.fetcher.is_some_and(|(p, _)| p == peer))
        else {
            return LayerStep::Ignored;
        };
        let length = file.span_length();
        let fits = span.base_layer == base_layer
            && span.length == length
            && span.index % length == 0
            && span.index < file.need.pieces;
        let Some(hashes) = hashes.filter(|h| fits && h.len() >= length as usize) else {
            // A reject, or an answer to a question we did not ask.
            file.reset(true);
            return LayerStep::FileFailed { peer };
        };
        let start = span.index as usize;
        let take = (file.need.pieces as usize - start).min(length as usize);
        for (slot, hash) in file.hashes[start..start + take].iter_mut().zip(hashes) {
            *slot = Some(*hash);
        }
        let layer: Option<Vec<[u8; 32]>> = file.hashes.iter().copied().collect();
        let Some(layer) = layer else {
            return LayerStep::Progress;
        };
        if underpass_hash::root_from_layer(piece_length, &layer) == file.need.root {
            file.done = true;
            file.fetcher = None;
            LayerStep::FileDone
        } else {
            file.reset(true);
            LayerStep::FileFailed { peer }
        }
    }

    /// Fetches by peers that have gone pass to others at the next request.
    pub fn prune(&mut self, live: &[PeerId]) {
        for file in self.files.iter_mut().filter(|f| !f.done) {
            if file.fetcher.is_some_and(|(p, _)| !live.contains(&p)) {
                file.reset(false);
            }
        }
    }

    /// Every layer, once [`is_complete`](Self::is_complete), for
    /// `underpass_core::torrent::with_piece_layers`.
    pub fn layers(&self) -> Vec<([u8; 32], Vec<[u8; 32]>)> {
        self.files
            .iter()
            .filter(|f| f.done)
            .map(|f| (f.need.root, f.hashes.iter().map(|h| h.unwrap_or([0; 32])).collect()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PL: u32 = 32 * 1024;

    fn layer(n: usize, seed: u8) -> Vec<[u8; 32]> {
        (0..n).map(|i| [seed.wrapping_add(i as u8); 32]).collect()
    }

    fn need(layer: &[[u8; 32]]) -> NeededLayer {
        NeededLayer { root: underpass_hash::root_from_layer(PL, layer), pieces: layer.len() as u32 }
    }

    /// What a serving engine answers for `span`.
    fn answer(layer: &[[u8; 32]], span: HashSpan) -> Message {
        let tree = underpass_hash::LayerTree::new(PL, layer);
        match tree.answer(span.index, span.length, span.proof_layers) {
            Some(hashes) => Message::Hashes { span, hashes },
            None => Message::HashReject(span),
        }
    }

    #[test]
    fn a_layer_is_fetched_in_spans_and_checked_against_its_root() {
        let big = layer(1200, 1);
        let small = layer(3, 9);
        let mut x = LayerExchange::new(PL, vec![need(&big), need(&small)]);
        let now = Instant::now();
        let asks = x.requests(&[7, 8], now);
        // 1 200 hashes are three spans of 512; three hashes one span of 4.
        assert_eq!(asks.len(), 4);
        assert!(asks.iter().all(|(_, s)| s.base_layer == 1 && s.proof_layers == 0));
        assert_eq!(asks.iter().filter(|(p, _)| *p == 7).count(), 3, "one peer per file");
        let mut done = 0;
        for (peer, span) in asks {
            let source = if span.root == need(&big).root { &big } else { &small };
            if x.on_reply(peer, &answer(source, span)) == LayerStep::FileDone {
                done += 1;
            }
        }
        assert_eq!(done, 2);
        assert!(x.is_complete());
        let mut got = x.layers();
        got.sort_by_key(|(r, _)| *r);
        let mut want = vec![(need(&big).root, big.clone()), (need(&small).root, small.clone())];
        want.sort_by_key(|(r, _)| *r);
        assert_eq!(got, want);
    }

    #[test]
    fn a_wrong_layer_is_dropped_and_another_peer_asked() {
        let real = layer(5, 1);
        let mut x = LayerExchange::new(PL, vec![need(&real)]);
        let now = Instant::now();
        let asks = x.requests(&[7, 8], now);
        assert_eq!(asks.len(), 1);
        let (peer, span) = asks[0];
        let lie = answer(&layer(5, 2), span);
        assert_eq!(x.on_reply(peer, &lie), LayerStep::FileFailed { peer });
        assert!(!x.is_complete());
        // The liar is not asked again; the other peer is.
        let asks = x.requests(&[7, 8], now);
        assert_eq!(asks.len(), 1);
        assert_ne!(asks[0].0, peer);
        assert_eq!(x.on_reply(asks[0].0, &answer(&real, asks[0].1)), LayerStep::FileDone);
    }

    #[test]
    fn rejects_strangers_and_timeouts_pass_the_file_on() {
        let real = layer(5, 1);
        let mut x = LayerExchange::new(PL, vec![need(&real)]);
        let now = Instant::now();
        let (peer, span) = x.requests(&[7], now)[0];
        // An answer from a peer not asked is ignored.
        assert_eq!(x.on_reply(9, &answer(&real, span)), LayerStep::Ignored);
        // Nothing new is asked while the fetch is young.
        assert!(x.requests(&[7, 8], now).is_empty());
        // A reject fails the fetch.
        assert_eq!(x.on_reply(peer, &Message::HashReject(span)), LayerStep::FileFailed { peer });
        let (next, _) = x.requests(&[7, 8], now)[0];
        assert_eq!(next, 8);
        // A silent peer loses the file after the timeout, and with no one
        // left to ask nothing is sent.
        assert!(x.requests(&[7, 8], now + LAYER_TIMEOUT + Duration::from_secs(1)).is_empty());
        // A peer that leaves hands the file back without being blamed.
        let mut y = LayerExchange::new(PL, vec![need(&real)]);
        let (p, _) = y.requests(&[7], now)[0];
        y.prune(&[]);
        assert_eq!(y.requests(&[p], now)[0].0, p);
    }
}
