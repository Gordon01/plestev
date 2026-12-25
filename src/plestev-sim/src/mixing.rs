//! Mixed water between a mixing outlet's tee and its probe, fitted to the bench mixing runs in
//! `docs/mixing/README.md`.
//!
//! The streams mix by flow, then travel as a plug through [`DEAD_VOLUME_L`] to the probe. Water
//! standing in the pipe drifts towards [`ROOM_C`], and the probe follows the water at its probe
//! with a first-order lag of [`PROBE_TAU_S`] whatever the flow.

use std::collections::VecDeque;

/// Volume between the meters and the probe.
const DEAD_VOLUME_L: f64 = 0.12;
const PROBE_TAU_S: f64 = 11.0;
/// Temperature of water left standing for hours.
pub(crate) const ROOM_C: f64 = 22.9;
const STANDING_TAU_S: f64 = 660.0;
/// Flows below this are standing water.
const MIN_FLOW_LPM: f64 = 0.05;

#[derive(Clone, Copy, Debug)]
struct Parcel {
    liters: f64,
    temperature_c: f64,
}

#[derive(Debug)]
pub(crate) struct MixedWater {
    /// Pipe contents, oldest first.
    pipe: VecDeque<Parcel>,
    /// Water at the probe.
    water_c: f64,
    /// What the probe reads.
    probe_c: f64,
}

impl MixedWater {
    pub(crate) fn new(temperature_c: f64) -> Self {
        Self {
            pipe: VecDeque::from([Parcel {
                liters: DEAD_VOLUME_L,
                temperature_c,
            }]),
            water_c: temperature_c,
            probe_c: temperature_c,
        }
    }

    pub(crate) fn water_temperature_c(&self) -> f64 {
        self.water_c
    }

    /// Advances by `seconds` of the given hot and cold flows and returns the probe reading.
    pub(crate) fn step(
        &mut self,
        seconds: f64,
        (hot_lpm, hot_c): (f64, f64),
        (cold_lpm, cold_c): (f64, f64),
    ) -> f64 {
        let flow_lpm = hot_lpm + cold_lpm;
        if flow_lpm >= MIN_FLOW_LPM {
            self.pipe.push_back(Parcel {
                liters: flow_lpm * seconds / 60.0,
                temperature_c: (hot_lpm * hot_c + cold_lpm * cold_c) / flow_lpm,
            });
            self.flush();
        } else {
            let cooling = 1.0 - (-seconds / STANDING_TAU_S).exp();
            for temperature_c in self
                .pipe
                .iter_mut()
                .map(|parcel| &mut parcel.temperature_c)
                .chain([&mut self.water_c])
            {
                *temperature_c += (ROOM_C - *temperature_c) * cooling;
            }
        }
        self.probe_c += (self.water_c - self.probe_c) * (1.0 - (-seconds / PROBE_TAU_S).exp());
        self.probe_c
    }

    /// Moves water beyond the dead volume to the probe.
    fn flush(&mut self) {
        let mut excess = self.pipe.iter().map(|parcel| parcel.liters).sum::<f64>() - DEAD_VOLUME_L;
        let (mut liters, mut heat) = (0.0, 0.0);
        while excess > 0.0 {
            let front = self
                .pipe
                .front_mut()
                .expect("water beyond the dead volume is in the pipe");
            let taken = front.liters.min(excess);
            liters += taken;
            heat += taken * front.temperature_c;
            front.liters -= taken;
            excess -= taken;
            if front.liters <= 0.0 {
                self.pipe.pop_front();
            }
        }
        if liters > 0.0 {
            self.water_c = heat / liters;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(water: &mut MixedWater, seconds: f64, hot: (f64, f64), cold: (f64, f64)) -> f64 {
        let mut reading = water.probe_c;
        for _ in 0..(seconds / 0.05).round() as usize {
            reading = water.step(0.05, hot, cold);
        }
        reading
    }

    #[test]
    fn delays_by_dead_volume_then_lags_like_the_bench_probe() {
        let mut water = MixedWater::new(20.0);
        let hot = (6.0, 50.0);
        let cold = (0.0, 20.0);
        // 0.12 L at 6 L/min takes 1.2 s to reach the probe.
        assert_eq!(run(&mut water, 1.1, hot, cold), 20.0);
        let after_one_tau = run(&mut water, 0.1 + PROBE_TAU_S, hot, cold);
        assert!((after_one_tau - (20.0 + 30.0 * (1.0 - (-1.0f64).exp()))).abs() < 0.3);
        assert!((run(&mut water, 10.0 * PROBE_TAU_S, hot, cold) - 50.0).abs() < 0.01);
    }

    #[test]
    fn mixes_by_flow() {
        let mut water = MixedWater::new(ROOM_C);
        let reading = run(&mut water, 200.0, (2.0, 52.0), (6.0, 20.0));
        assert!((reading - 28.0).abs() < 0.01, "{reading}");
    }

    #[test]
    fn standing_water_drifts_to_room_temperature() {
        let mut water = MixedWater::new(ROOM_C);
        run(&mut water, 200.0, (6.0, 52.0), (0.0, 20.0));
        let standing = run(&mut water, STANDING_TAU_S, (0.0, 52.0), (0.0, 20.0));
        let expected = ROOM_C + (52.0 - ROOM_C) * (-1.0f64).exp();
        assert!((standing - expected).abs() < 0.5, "{standing}");
        // The pipe cooled too, so restarting the same flow does not jump back to 52 °C.
        let restarted = run(&mut water, 1.0, (6.0, 52.0), (0.0, 20.0));
        assert!((restarted - standing).abs() < 0.1, "{restarted} {standing}");
    }
}
