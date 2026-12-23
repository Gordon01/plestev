use std::{
    fs::{self, File},
    io::Write,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use plestev_devices::a20;

use super::{COARSE, MIN_FLOW_LPM, STEP, Settings, similar_flow};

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
        for point in samples {
            ensure!(
                (point.feedback_percent - f64::from(point.target_percent)).abs() <= 1.0
                    && (0.0..settings.max_flow_lpm).contains(&point.mean_lpm),
                "invalid calibration point {point:?}"
            );
            points.push(Knot {
                measured: point,
                fitted_lpm: point.mean_lpm,
            });
        }
        ensure!(
            points
                .first()
                .is_some_and(|p| p.measured.target_percent == 0 && p.measured.mean_lpm == 0.0)
                && points
                    .last()
                    .is_some_and(|p| p.measured.target_percent == settings.max_percent),
            "missing cap or verified zero in directional calibration"
        );
        ensure!(
            points.windows(2).all(|p| {
                p[1].measured.feedback_percent > p[0].measured.feedback_percent
                    && p[1].measured.target_percent > p[0].measured.target_percent
            }),
            "directional calibration positions are not strictly increasing"
        );
        let first = points
            .iter()
            .position(|p| p.measured.mean_lpm >= MIN_FLOW_LPM)
            .context("no measurable flow in the calibration range")?;
        let plateau = plateau_start(points.iter().map(|p| p.measured)).map(|p| p.target_percent);
        for pair in points.windows(2) {
            let (left, right) = (pair[0].measured, pair[1].measured);
            let gap = right.target_percent - left.target_percent;
            let inactive = right.mean_lpm < MIN_FLOW_LPM && left.mean_lpm < MIN_FLOW_LPM;
            let on_plateau = plateau.is_some_and(|start| left.target_percent >= start);
            ensure!(
                (inactive || on_plateau) && gap <= 2 * COARSE || gap <= 2 * STEP,
                "unsupported calibration gap between {}% and {}%",
                left.target_percent,
                right.target_percent
            );
        }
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

// Pool adjacent violations, giving each measured position equal weight.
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
    threshold_lpm: f64,
    max_observed_lpm: f64,
    max_hysteresis_lpm: f64,
    opening: Curve,
    closing: Curve,
    linear_flow: LinearFlow,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct LinearFlow {
    full_scale_lpm: f64,
    plateau_limited: bool,
    target_counts_by_percent: Vec<u16>,
}

pub(super) fn plateau_start(mut points: impl DoubleEndedIterator<Item = Point>) -> Option<Point> {
    let last = points.next_back()?;
    let (earliest, count) = points
        .rev()
        .take_while(|point| {
            point.mean_lpm >= MIN_FLOW_LPM && similar_flow(last.mean_lpm, point.mean_lpm)
        })
        .fold((last, 1), |(_, count), point| (point, count + 1));
    (count >= 3 && last.target_percent - earliest.target_percent >= COARSE).then_some(earliest)
}

impl Calibration {
    pub(super) fn fit(settings: Settings, points: &[Point]) -> Result<Self> {
        settings.validate()?;
        let turn = points
            .iter()
            .position(|p| p.target_percent == settings.max_percent)
            .context("no measurement at the calibration cap")?;
        let opening = Curve::fit(points[..=turn].iter().copied(), settings)?;
        let closing = Curve::fit(points[turn..].iter().rev().copied(), settings)?;
        // The maximum gap between piecewise linear curves is at a knot of either curve.
        let mut positions = points
            .iter()
            .map(|p| p.feedback_percent)
            .collect::<Vec<_>>();
        positions.sort_by(f64::total_cmp);
        positions.dedup();
        let mut max_hysteresis_lpm: f64 = 0.0;
        let shared: Vec<_> = positions
            .into_iter()
            .filter_map(|position| {
                let a = opening.at(position)?;
                let b = closing.at(position)?;
                max_hysteresis_lpm = max_hysteresis_lpm.max((a - b).abs());
                Some((position, (a + b) / 2.0))
            })
            .collect();
        let plateau = plateau_start(points[..=turn].iter().copied())
            .zip(plateau_start(points[turn..].iter().rev().copied()))
            .map(|(a, b)| a.feedback_percent.max(b.feedback_percent));
        let linear_flow = LinearFlow::fit(settings, &shared, plateau)?;
        Ok(Self {
            version: 2,
            settings,
            threshold_lpm: MIN_FLOW_LPM,
            max_observed_lpm: points.iter().map(|p| p.mean_lpm).fold(0.0, f64::max),
            max_hysteresis_lpm,
            opening,
            closing,
            linear_flow,
        })
    }
}

impl LinearFlow {
    fn fit(settings: Settings, shared: &[(f64, f64)], plateau: Option<f64>) -> Result<Self> {
        let &(cap_feedback, cap_flow) = shared.last().context("no shared position range")?;
        let plateau = plateau.filter(|&position| position < cap_feedback);
        let end = plateau.unwrap_or(cap_feedback);
        let &(floor, initial_flow) = shared.first().context("no shared position range")?;
        let full_scale_lpm = if plateau.is_some() {
            shared
                .iter()
                .find(|&&(position, _)| position == end)
                .context("plateau outside the shared position range")?
                .1
        } else {
            cap_flow
        };
        ensure!(
            initial_flow < MIN_FLOW_LPM && end > floor && full_scale_lpm >= MIN_FLOW_LPM,
            "shared calibration range does not bracket stopped and measurable flow"
        );
        let counts = |position: f64| {
            let cap = u16::from(settings.max_percent) * (a20::FULL_SCALE / 100);
            ((position * f64::from(a20::FULL_SCALE) / 100.0).round() as u16).clamp(1, cap)
        };
        let mut target_counts_by_percent = vec![0];
        for percent in 1..100 {
            let demand = full_scale_lpm * f64::from(percent) / 100.0;
            let position = if demand <= initial_flow {
                floor
            } else {
                shared
                    .windows(2)
                    .find_map(|pair| {
                        let [(left, low), (right, high)] = [pair[0], pair[1]];
                        (low < demand && demand <= high)
                            .then(|| left + (right - left) * (demand - low) / (high - low))
                    })
                    .context("demand outside measured flow range")?
            };
            target_counts_by_percent.push(counts(position));
        }
        target_counts_by_percent.push(plateau.map_or_else(
            || u16::from(settings.max_percent) * (a20::FULL_SCALE / 100),
            counts,
        ));
        Ok(Self {
            full_scale_lpm,
            plateau_limited: plateau.is_some(),
            target_counts_by_percent,
        })
    }
}

impl Calibration {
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
    fn inverse_linearizes_both_sweeps_and_stops_at_supported_plateau() {
        let settings = Settings {
            simulated: true,
            valve: 129,
            flowmeter: 3,
            max_percent: 50,
            prove_by_percent: 15,
            max_flow_lpm: 20.0,
            max_seconds: 120,
        };
        let observations = [
            (0, 0.0),
            (8, 0.0),
            (14, 0.2),
            (18, 2.0),
            (24, 5.0),
            (30, 8.0),
            (36, 10.0),
            (43, 10.0),
            (50, 10.0),
            (42, 10.0),
            (35, 10.0),
            (28, 8.0),
            (22, 5.0),
            (16, 2.0),
            (12, 0.1),
            (6, 0.0),
            (0, 0.0),
        ]
        .map(|(target_percent, mean_lpm)| Point {
            target_percent,
            feedback_percent: f64::from(target_percent),
            mean_lpm,
        });
        let fit = Calibration::fit(settings, &observations).unwrap();
        let lookup = fit.linear_flow;
        assert_eq!(lookup.target_counts_by_percent.len(), 101);
        assert_eq!(lookup.target_counts_by_percent[0], 0);
        assert!(lookup.plateau_limited);
        assert_eq!(lookup.target_counts_by_percent[100], 3600);
        assert!((fit.max_hysteresis_lpm - 1.0).abs() < 1e-9);
        for percent in [1, 5, 15, 25, 50, 75, 90, 99, 100] {
            let position = f64::from(lookup.target_counts_by_percent[percent]) / 100.0;
            let wanted = lookup.full_scale_lpm * percent as f64 / 100.0;
            let opening = fit.opening.at(position).unwrap();
            let closing = fit.closing.at(position).unwrap();
            assert!(((opening + closing) / 2.0 - wanted).abs() < 0.005);
            assert!((opening - wanted).abs() < 0.75 && (closing - wanted).abs() < 0.75);
        }
        let one_skip = observations
            .into_iter()
            .filter(|p| p.target_percent != 18)
            .collect::<Vec<_>>();
        assert!(Calibration::fit(settings, &one_skip).is_ok());
        let with_gap = one_skip
            .into_iter()
            .filter(|p| p.target_percent != 24)
            .collect::<Vec<_>>();
        assert!(Calibration::fit(settings, &with_gap).is_err());
    }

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
        assert_eq!(fit.linear_flow.target_counts_by_percent[100], 2000);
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
