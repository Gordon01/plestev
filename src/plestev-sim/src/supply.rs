use std::{ops::Range, time::Duration};

use anyhow::{Result, ensure};

/// A scenario's change in branch flow at high openings, relative to its calibration.
#[derive(Clone, Debug)]
pub struct SupplyStrength {
    blend_percent: Range<f64>,
    factor: f64,
    drift: Option<Drift>,
}

#[derive(Clone, Debug)]
struct Drift {
    during: Range<Duration>,
    final_factor: f64,
}

impl SupplyStrength {
    pub fn new(blend_percent: Range<f64>, factor: f64) -> Result<Self> {
        let Range { start, end } = blend_percent;
        ensure!(
            start >= 0.0 && end <= 100.0 && start < end,
            "supply strength blend must rise across a nonempty interval in 0 to 100 percent"
        );
        ensure!(
            factor.is_finite() && factor > 0.0,
            "supply strength must be positive and finite"
        );
        Ok(Self {
            blend_percent,
            factor,
            drift: None,
        })
    }

    /// Drift linearly in simulated time since installation start, then hold the final strength.
    pub fn with_drift(mut self, during: Range<Duration>, final_factor: f64) -> Result<Self> {
        ensure!(
            during.start < during.end,
            "supply drift needs a nonempty time interval"
        );
        ensure!(
            final_factor.is_finite() && final_factor > 0.0,
            "final supply strength must be positive and finite"
        );
        self.drift = Some(Drift {
            during,
            final_factor,
        });
        Ok(self)
    }

    pub(crate) fn multiplier(&self, opening_percent: f64, elapsed_seconds: f64) -> f64 {
        let blend = fraction(opening_percent, self.blend_percent.clone());
        let factor = match &self.drift {
            None => self.factor,
            Some(drift) => {
                let progress = fraction(
                    elapsed_seconds,
                    drift.during.start.as_secs_f64()..drift.during.end.as_secs_f64(),
                );
                self.factor + progress * (drift.final_factor - self.factor)
            }
        };
        1.0 + blend * (factor - 1.0)
    }
}

fn fraction(value: f64, interval: Range<f64>) -> f64 {
    ((value - interval.start) / (interval.end - interval.start)).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strength_leaves_low_openings_alone_and_limits_drift_to_its_window() -> Result<()> {
        let supply = SupplyStrength::new(40.0..50.0, 1.15)?
            .with_drift(Duration::from_secs(30)..Duration::from_secs(90), 1.18)?;
        for (opening, seconds, expected) in [
            (25.0, 60.0, 1.0),
            (45.0, 0.0, 1.075),
            (58.0, 20.0, 1.15),
            (58.0, 60.0, 1.165),
            (58.0, 120.0, 1.18),
        ] {
            assert!((supply.multiplier(opening, seconds) - expected).abs() < 1e-9);
        }
        Ok(())
    }
}
