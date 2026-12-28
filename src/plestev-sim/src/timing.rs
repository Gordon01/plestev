use std::{collections::HashSet, num::NonZeroU32, time::Duration};

/// Approximate reply timing for the bench's shared and isolated buses.
#[derive(Clone, Copy, Debug)]
pub enum BenchBus {
    Shared,
    SplitValves,
    SplitSensors,
}

/// Suppression of otherwise successful reads. The interval is in requests, not seconds.
#[derive(Clone, Copy, Debug)]
pub enum ReadLoss {
    Independent(NonZeroU32),
    /// About one in three loss events also suppresses the next read of the same unit.
    OccasionalPair(NonZeroU32),
}

pub(super) struct GatewayTiming {
    bus: BenchBus,
    loss: Option<ReadLoss>,
    rng: fastrand::Rng,
    lose_next: HashSet<u8>,
}

impl GatewayTiming {
    pub(super) fn new(bus: BenchBus, loss: Option<ReadLoss>, seed: u64) -> Self {
        Self {
            bus,
            loss,
            rng: fastrand::Rng::with_seed(seed),
            lose_next: HashSet::new(),
        }
    }

    pub(super) fn loses_read(&mut self, unit: u8) -> bool {
        if self.lose_next.remove(&unit) {
            return true;
        }
        let Some(loss) = self.loss else {
            return false;
        };
        let interval = match loss {
            ReadLoss::Independent(interval) | ReadLoss::OccasionalPair(interval) => interval,
        };
        if self.rng.u32(..interval.get()) != 0 {
            return false;
        }
        if matches!(loss, ReadLoss::OccasionalPair(_)) && self.rng.u32(..3) == 0 {
            self.lose_next.insert(unit);
        }
        true
    }

    pub(super) fn delay(&mut self) -> Duration {
        let typical_ms = match self.bus {
            BenchBus::Shared => self.rng.u64(170..=230),
            BenchBus::SplitValves => self.rng.u64(207..=245),
            BenchBus::SplitSensors => self.rng.u64(145..=195),
        };
        let extra_ms = if self.rng.u32(..100) == 0 {
            self.rng.u64(250..=550)
        } else {
            0
        };
        Duration::from_millis(typical_ms + extra_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(bus: &mut GatewayTiming, units: &[u8]) -> (f64, bool) {
        let mut seconds = 0.0;
        for &unit in units {
            if bus.loses_read(unit) {
                return (seconds + 1.0, false);
            }
            seconds += bus.delay().as_secs_f64();
        }
        (seconds, true)
    }

    #[test]
    fn seeded_scans_cover_bench_cadence_and_timeout_tails() {
        let mut shared = GatewayTiming::new(BenchBus::Shared, None, 1);
        let mut shared_intervals = (0..1000)
            .map(|_| scan(&mut shared, &[70, 71, 50, 50, 51, 51, 30]).0)
            .collect::<Vec<_>>();
        shared_intervals.sort_unstable_by(f64::total_cmp);
        assert!((1.35..=1.47).contains(&shared_intervals[500]));

        for (window, valve_interval, sensor_interval, pair_losses, probe_every, expected) in [
            (1300.0, 1500, 465, false, 1, 18.0),
            (433.0, 205, 800, true, 3, 11.0),
        ] {
            let mut intervals = Vec::new();
            let mut failures = 0;
            let mut longest = Vec::new();
            for seed in 0..32 {
                let valve_interval = NonZeroU32::new(valve_interval).unwrap();
                let valve_loss = if pair_losses {
                    ReadLoss::OccasionalPair(valve_interval)
                } else {
                    ReadLoss::Independent(valve_interval)
                };
                let sensor_loss = ReadLoss::Independent(NonZeroU32::new(sensor_interval).unwrap());
                let mut valves = GatewayTiming::new(BenchBus::SplitValves, Some(valve_loss), seed);
                let mut sensors =
                    GatewayTiming::new(BenchBus::SplitSensors, Some(sensor_loss), !seed);
                let mut scan_number: u32 = 0;
                let mut since_success = 0.0;
                let mut elapsed = 0.0;
                let mut backoff = 0.25_f64;
                let mut max_gap = 0.0_f64;
                while elapsed < window {
                    let (valve_s, valves_ok) = scan(&mut valves, &[70, 71]);
                    let mut sensor_reads = &[50, 50, 51, 51, 30][..];
                    if !scan_number.is_multiple_of(probe_every) {
                        sensor_reads = &sensor_reads[..4];
                    }
                    let (sensor_s, sensors_ok) = scan(&mut sensors, sensor_reads);
                    let scan_time = valve_s.max(sensor_s);
                    since_success += scan_time;
                    elapsed += scan_time;
                    if valves_ok && sensors_ok {
                        intervals.push(since_success);
                        max_gap = max_gap.max(since_success);
                        since_success = 0.0;
                        backoff = 0.25;
                    } else {
                        failures += 1;
                        elapsed += backoff;
                        since_success += backoff;
                        backoff = (2.0 * backoff).min(1.0);
                    }
                    scan_number += 1;
                }
                longest.push(max_gap);
            }
            intervals.sort_unstable_by(f64::total_cmp);
            let median = intervals[intervals.len() / 2];
            let mean_failures = f64::from(failures) / 32.0;
            let median_range = if pair_losses {
                0.66..=0.76
            } else {
                0.82..=0.94
            };
            assert!(median_range.contains(&median), "{median:.3} s");
            assert!((mean_failures - expected).abs() <= 2.5, "{mean_failures}");
            longest.sort_unstable_by(f64::total_cmp);
            let typical_tail = longest[longest.len() / 2];
            let tail_range = if pair_losses { 3.6..=4.6 } else { 2.2..=3.3 };
            assert!(tail_range.contains(&typical_tail), "{typical_tail:.3} s");
            println!(
                "{window} s: median {median:.3} s, {mean_failures:.1} failures, typical longest gap {typical_tail:.3} s"
            );
        }
    }
}
