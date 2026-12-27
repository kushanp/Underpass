#![forbid(unsafe_code)]
use underpass_plugin::{AnnounceEvent, InfoHash, StopAnnounce, TrackerSource};
struct Source(underpass_tracker::Announcer);
struct Stop(underpass_tracker::StopAnnounce);
impl StopAnnounce for Stop {
    fn send(&self) -> usize {
        self.0.send(underpass_tracker::STOP_TIMEOUT)
    }
    fn count(&self) -> usize {
        self.0.trackers().len()
    }
}
fn create(
    hash: InfoHash,
    id: [u8; 20],
    port: u16,
    trackers: Vec<(String, usize)>,
) -> Box<dyn TrackerSource> {
    Box::new(Source(underpass_tracker::Announcer::new(
        underpass_tracker::Announce::new(hash, id, port, 0),
        trackers,
        0,
    )))
}
impl TrackerSource for Source {
    fn set_port(&mut self, port: u16) {
        self.0.set_port(port);
    }
    fn due(&mut self, elapsed: u64) -> bool {
        self.0.tick(elapsed);
        !self.0.due().is_empty()
    }
    fn set_progress(&mut self, up: u64, down: u64, left: u64, event: AnnounceEvent) {
        let event = match event {
            AnnounceEvent::Started => underpass_tracker::Event::Started,
            AnnounceEvent::Completed => underpass_tracker::Event::Completed,
            AnnounceEvent::None => underpass_tracker::Event::None,
        };
        self.0.set_progress(up, down, left, event);
    }
    fn announce(&mut self) -> Vec<String> {
        self.0.run()
    }
    fn counters(&self) -> (u64, u64) {
        let c = self.0.counters();
        (c.announces_ok, c.announces_failed)
    }
    fn tracker_statuses(&self) -> Vec<underpass_plugin::TrackerStatus> {
        self.0.scheduler().entries().iter().map(|entry| underpass_plugin::TrackerStatus {
            url: entry.url.clone(),
            tier: entry.tier,
            status: match entry.status {
                underpass_tracker::TrackerStatus::Waiting => "Waiting to announce",
                underpass_tracker::TrackerStatus::Working => "Working",
                underpass_tracker::TrackerStatus::Warning => "Tracker warning",
                underpass_tracker::TrackerStatus::Rejected => "Announce rejected",
                underpass_tracker::TrackerStatus::Failed => "Failed, retrying",
            },
            next_announce_in: self.0.seconds_until(entry),
        }).collect()
    }
    fn set_v2_hash(&mut self, hash: Option<InfoHash>) {
        self.0.set_v2_hash(hash);
    }
    fn set_trackers(
        &mut self,
        trackers: Vec<(String, usize)>,
        up: u64,
        down: u64,
        left: u64,
    ) -> Option<Box<dyn StopAnnounce>> {
        Some(Box::new(Stop(self.0.set_trackers(trackers, up, down, left)?)))
    }
    fn stop(&mut self, up: u64, down: u64, left: u64) -> Option<Box<dyn StopAnnounce>> {
        Some(Box::new(Stop(self.0.stop(up, down, left)?)))
    }
}
pub struct Builtin;
impl underpass_plugin::Plugin for Builtin {
    fn info(&self) -> underpass_plugin::PluginInfo {
        underpass_plugin::PluginInfo {
            id: "tracker",
            name: "Trackers",
            version: env!("CARGO_PKG_VERSION"),
            default_enabled: true,
        }
    }
    fn init(
        &mut self,
        reg: &mut underpass_plugin::Registrar,
        _: &mut underpass_plugin::HostCtx,
    ) -> underpass_plugin::Result<()> {
        reg.tracker = Some(std::sync::Arc::new(create));
        Ok(())
    }
}
