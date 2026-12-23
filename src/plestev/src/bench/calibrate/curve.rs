use std::{
    fs::{self, File},
    io::Write,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{MIN_FLOW_LPM, SAMPLES, STEP, Settings};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Point {
    pub target_percent: u8,
    pub feedback_percent: f64,
    pub mean_lpm: f64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Knot {
    #[serde(flatten)]
    measured: Point,
    fitted_lpm: f64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Curve {
    last_below_threshold_percent: f64,
    first_flow_percent: f64,
    points: Vec<Knot>,
}

impl Curve {
    fn fit(samples: impl Iterator<Item = Point>, settings: Settings) -> Result<Self> {
        let mut points = Vec::new();
        for (index, point) in samples.enumerate() {
            ensure!(
                usize::from(point.target_percent) == index * usize::from(STEP)
                    && (point.feedback_percent - f64::from(point.target_percent)).abs() <= 1.0
                    && (0.0..settings.max_flow_lpm).contains(&point.mean_lpm),
                "invalid calibration point {point:?}"
            );
            points.push(Knot {
                measured: point,
                fitted_lpm: point.mean_lpm,
            });
        }
        // The 5% grid and +/-1% tolerance guarantee strictly increasing feedback.
        ensure!(
            points.len() == usize::from(settings.max_percent / STEP) + 1
                && points[0].measured.mean_lpm == 0.0,
            "incomplete calibration or nonzero flow at closure"
        );
        let first = points
            .iter()
            .position(|p| p.measured.mean_lpm >= MIN_FLOW_LPM)
            .context("no measurable flow in the calibration range")?;
        isotonic(&mut points);
        Ok(Self {
            last_below_threshold_percent: points[first - 1].measured.feedback_percent,
            first_flow_percent: points[first].measured.feedback_percent,
            points,
        })
    }

    fn at(&self, position: f64) -> Option<f64> {
        self.points.windows(2).find_map(|pair| {
            let (a, b) = (&pair[0], &pair[1]);
            let (left, right) = (a.measured.feedback_percent, b.measured.feedback_percent);
            (left..=right).contains(&position).then(|| {
                a.fitted_lpm + (b.fitted_lpm - a.fitted_lpm) * (position - left) / (right - left)
            })
        })
    }
}

// Pool adjacent violations. Every point has the same number of accepted samples.
fn isotonic(points: &mut [Knot]) {
    let mut pools: Vec<(f64, usize)> = Vec::new();
    for point in points.iter() {
        let (mut sum, mut count) = (point.measured.mean_lpm, 1);
        while let Some(&(prior, weight)) = pools.last() {
            if prior / weight as f64 <= sum / count as f64 {
                break;
            }
            pools.pop();
            sum += prior;
            count += weight;
        }
        pools.push((sum, count));
    }
    let mut remaining = points;
    for (sum, count) in pools {
        let (block, rest) = remaining.split_at_mut(count);
        for point in block {
            point.fitted_lpm = sum / count as f64;
        }
        remaining = rest;
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Calibration {
    version: u8,
    settings: Settings,
    step_percent: u8,
    samples_per_point: usize,
    threshold_lpm: f64,
    max_observed_lpm: f64,
    max_hysteresis_lpm: f64,
    opening: Curve,
    closing: Curve,
}

impl Calibration {
    pub(super) fn fit(settings: Settings, points: &[Point]) -> Result<Self> {
        settings.validate()?;
        let turn = usize::from(settings.max_percent / STEP);
        ensure!(points.len() == turn * 2 + 1, "incomplete round trip");
        let opening = Curve::fit(points[..=turn].iter().copied(), settings)?;
        let closing = Curve::fit(points[turn..].iter().rev().copied(), settings)?;
        // The maximum gap between piecewise linear curves is at a knot of either curve.
        let max_hysteresis_lpm = points
            .iter()
            .filter_map(|p| {
                Some((opening.at(p.feedback_percent)? - closing.at(p.feedback_percent)?).abs())
            })
            .reduce(f64::max)
            .context("no shared position range")?;
        Ok(Self {
            version: 1,
            settings,
            step_percent: STEP,
            samples_per_point: SAMPLES,
            threshold_lpm: MIN_FLOW_LPM,
            max_observed_lpm: points.iter().map(|p| p.mean_lpm).fold(0.0, f64::max),
            max_hysteresis_lpm,
            opening,
            closing,
        })
    }

    pub(super) fn publish(&self, temporary: &Path, output: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).context("serialize calibration")?;
        let decoded: Self = toml::from_str(&text).context("read back calibration TOML")?;
        ensure!(
            decoded == *self,
            "calibration changed during TOML round trip"
        );
        let mut file = File::create_new(temporary)
            .with_context(|| format!("create {}", temporary.display()))?;
        let result = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::hard_link(temporary, output));
        fs::remove_file(temporary).with_context(|| format!("remove {}", temporary.display()))?;
        result.with_context(|| format!("publish {}", output.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_preserves_means_and_compares_only_overlapping_feedback() {
        let settings = Settings {
            simulated: true,
            valve: 129,
            flowmeter: 3,
            max_percent: 20,
            prove_by_percent: 5,
            max_flow_lpm: 20.0,
            max_seconds: 120,
        };
        let mut observations = [
            (0, -0.16, 0.0),
            (5, 5.0, 1.5),
            (10, 10.0, 1.2),
            (15, 15.0, 0.9),
            (20, 20.0, 2.0),
            (15, 14.8, 1.48),
            (10, 9.8, 0.98),
            (5, 4.8, 0.48),
            (0, 0.16, 0.0),
        ]
        .map(|(target_percent, feedback_percent, mean_lpm)| Point {
            target_percent,
            feedback_percent,
            mean_lpm,
        });
        let fit = Calibration::fit(settings, &observations).unwrap();
        for point in &fit.opening.points[1..4] {
            assert!((point.fitted_lpm - 1.2).abs() < 1e-9);
        }
        assert_eq!(fit.opening.points[1].measured.mean_lpm, 1.5);
        assert_eq!(fit.closing.first_flow_percent, 4.8);
        assert_eq!(fit.closing.at(-0.16), None);
        assert!((fit.max_hysteresis_lpm - 0.7).abs() < 1e-9);
        assert!(Calibration::fit(settings, &observations[..8]).is_err());
        observations[8].mean_lpm = 0.01;
        assert!(Calibration::fit(settings, &observations).is_err());
        observations[8].mean_lpm = 0.0;
        observations[3].mean_lpm = f64::NAN;
        assert!(Calibration::fit(settings, &observations).is_err());
    }
}
