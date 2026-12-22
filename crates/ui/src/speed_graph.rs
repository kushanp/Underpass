use crate::model::ViewModel;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

pub(crate) const HISTORY_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Speeds {
    pub download: u64,
    pub upload: u64,
}

#[derive(Default)]
pub(crate) struct SpeedHistory {
    sampled_at: Option<Instant>,
    torrents: HashMap<i64, VecDeque<(Instant, Speeds)>>,
}

impl SpeedHistory {
    pub fn record(&mut self, model: &ViewModel) {
        let Some(at) = model.rate_sampled_at else {
            return;
        };
        if self.sampled_at.is_some_and(|previous| at <= previous) {
            return;
        }
        self.sampled_at = Some(at);
        for row in &model.torrents {
            let speeds = Speeds {
                download: row.download_rate,
                upload: row.upload_rate,
            };
            if let Some(samples) = self.torrents.get_mut(&row.id) {
                samples.push_back((at, speeds));
            } else if speeds != Speeds::default() {
                self.torrents.insert(row.id, VecDeque::from([(at, speeds)]));
            }
        }
        self.torrents.retain(|_, samples| {
            if samples.back().is_some_and(|&(last, _)| last != at) {
                return false;
            }
            while samples
                .front()
                .is_some_and(|&(sample, _)| at - sample > HISTORY_WINDOW)
            {
                samples.pop_front();
            }
            samples.iter().any(|&(_, speed)| speed != Speeds::default())
        });
    }

    pub fn has_samples(&self, id: i64) -> bool {
        self.torrents.contains_key(&id)
    }

    pub fn recent(
        &self,
        id: i64,
        now: Instant,
    ) -> impl Iterator<Item = (Duration, Speeds)> + Clone + '_ {
        self.torrents
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(move |&(at, speeds)| {
                let age = now.saturating_duration_since(at);
                (age <= HISTORY_WINDOW).then_some((age, speeds))
            })
    }
}

pub(crate) fn peaks(speeds: impl Iterator<Item = Speeds>) -> Speeds {
    speeds.fold(Speeds::default(), |peak, speed| Speeds {
        download: peak.download.max(speed.download),
        upload: peak.upload.max(speed.upload),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peaks_are_independent_and_age_out_with_the_displayed_samples() {
        let start = Instant::now();
        let first = Speeds {
            download: 100,
            upload: 5,
        };
        let second = Speeds {
            download: 25,
            upload: 50,
        };
        let history = SpeedHistory {
            sampled_at: Some(start + Duration::from_secs(30)),
            torrents: HashMap::from([
                (
                    1,
                    VecDeque::from([(start, first), (start + Duration::from_secs(30), second)]),
                ),
                (
                    2,
                    VecDeque::from([(
                        start,
                        Speeds {
                            download: 200,
                            upload: 200,
                        },
                    )]),
                ),
            ]),
        };
        let peaks_at = |seconds| {
            peaks(
                history
                    .recent(1, start + Duration::from_secs(seconds))
                    .map(|(_, speed)| speed),
            )
        };
        assert_eq!(
            peaks_at(60),
            Speeds {
                download: 100,
                upload: 50
            }
        );
        assert_eq!(peaks_at(61), second);
        assert_eq!(peaks_at(91), Speeds::default());
    }
}
