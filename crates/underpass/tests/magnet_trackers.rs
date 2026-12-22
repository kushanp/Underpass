//! Probes the magnet's trackers and reports which are reachable (FR-20).
//!
//! The magnet for "Stuart.Fails.to.Save.the.Universe" lists mostly UDP trackers,
//! which a 443-only network cannot reach, plus three HTTP and one HTTPS tracker.
//! This test announces to each and reports peers, so the reachable subset is
//! measured rather than assumed.
//!
//! Run with:
//!   cargo test -p underpass --test magnet_trackers -- --ignored --nocapture

use underpass_tracker::announce::Announce;

const MAGNET: &str = "magnet:?xt=urn:btih:125516429620ecf57cfe55d32de07ee2fc096d21&dn=Stuart.Fails.to.Save.the.Universe.S01E09.Spoiler.We.Couldnt.Get.Green.Lantern.1080p.HMAX.WEB-DL.DDP5.1.ENG.Atmos.ITA.H265-TBK.mkv&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce&tr=udp%3A%2F%2Fopen.stealth.si%3A80%2Fannounce&tr=udp%3A%2F%2Fopen.demonii.com%3A1337%2Fannounce&tr=udp%3A%2F%2Ftracker.skynetcloud.site%3A6969%2Fannounce&tr=udp%3A%2F%2Ftracker.qu.ax%3A6969%2Fannounce&tr=udp%3A%2F%2Fexodus.desync.com%3A6969%2Fannounce&tr=udp%3A%2F%2Ftracker.gmi.gd%3A6969%2Fannounce&tr=udp%3A%2F%2Ftracker.nyaa.vc%3A6969%2Fannounce&tr=udp%3A%2F%2Fexplodie.org%3A6969%2Fannounce&tr=udp%3A%2F%2Ftracker.corpscorp.online%3A80%2Fannounce&tr=udp%3A%2F%2Ftracker.bittor.pw%3A1337%2Fannounce&tr=udp%3A%2F%2Ftracker-udp.gbitt.info%3A80%2Fannounce&tr=udp%3A%2F%2Ftracker.ducks.party%3A1984%2Fannounce&tr=http%3A%2F%2Ftracker2.dler.org%3A80%2Fannounce&tr=http%3A%2F%2Ftracker.dler.org%3A6969%2Fannounce&tr=http%3A%2F%2Ftracker.dler.com%3A6969%2Fannounce&tr=http%3A%2F%2Ftracker.renfei.net%3A8080%2Fannounce&tr=udp%3A%2F%2Fretracker01-msk-virt.corbina.net%3A80%2Fannounce&tr=udp%3A%2F%2Ftracker.peerfect.org%3A6969%2Fannounce&tr=udp%3A%2F%2Ftracker.opentrackr.com%3A6969%2Fannounce&tr=https%3A%2F%2Ftracker.bt4g.com%3A443%2Fannounce";

/// Collect the distinct peers every reachable tracker returns.
#[test]
#[ignore = "needs a reachable HTTP tracker"]
fn reports_which_trackers_answer() {
    let magnet = underpass_core::torrent::parse_magnet(MAGNET).expect("the magnet parses");
    let info_hash = magnet.info_hash.expect("the magnet has a hash");
    let hex: String = info_hash.iter().map(|b| format!("{b:02x}")).collect();
    println!("magnet: {}", magnet.display_name.as_deref().unwrap_or("?"));
    println!("info hash: {hex}");
    println!("{} tracker(s):", magnet.trackers.len());
    for t in &magnet.trackers {
        println!("   [{}] {}", t.split(':').next().unwrap_or("?"), t);
    }

    let mut peer_id = [0u8; 20];
    peer_id[..7].copy_from_slice(b"-UP0100");
    let mut all_peers: Vec<String> = Vec::new();

    // The trackers this network can actually reach, plus the HTTPS one to show
    // the deliberate TLS limitation.
    for tracker in &magnet.trackers {
        if !tracker.starts_with("http://") {
            continue;
        }
        let request = Announce::new(info_hash, peer_id, 6881, 0);
        let url = request.to_url(tracker);
        match underpass_tracker::http_get(&url) {
            Ok(response) if response.status == 200 => {
                match underpass_tracker::announcer::parse_announce_body(&response.body) {
                    Ok(outcome) => {
                        println!(
                            "  OK   {tracker}\n       {} peer(s), seeds={:?} interval={}",
                            outcome.peers.len(),
                            outcome.seeds,
                            outcome.interval
                        );
                        if let Some(f) = &outcome.failure {
                            println!("       refusal: {f}");
                        }
                        for p in &outcome.peers {
                            if !all_peers.contains(p) {
                                all_peers.push(p.clone());
                            }
                        }
                    }
                    Err(e) => println!("  PARSE {tracker}: {e}"),
                }
            }
            Ok(response) => println!("  HTTP {tracker} -> {}", response.status),
            Err(e) => println!("  ERR  {tracker} -> {e}"),
        }
    }

    // The HTTPS tracker, to record that it is refused by design.
    if let Some(t) = magnet.trackers.iter().find(|t| t.starts_with("https://")) {
        let request = Announce::new(info_hash, peer_id, 6881, 0);
        match underpass_tracker::http_get(&request.to_url(t)) {
            Ok(r) => println!("  OK   {t} -> {}", r.status),
            Err(e) => println!("  {t} -> {e} (the client speaks plain HTTP only)"),
        }
    }

    println!("\n{} distinct peer(s) across all trackers", all_peers.len());
    for p in all_peers.iter().take(20) {
        println!("   {p}");
    }
    assert!(
        !all_peers.is_empty(),
        "at least one HTTP tracker answered with peers"
    );
}
