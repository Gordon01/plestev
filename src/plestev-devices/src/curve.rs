use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlowPoint {
    pub position_percent: f64,
    pub flow_lpm: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MeasuredFlowCurve {
    opening: Vec<FlowPoint>,
    closing: Vec<FlowPoint>,
    full_scale_lpm: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum ValveFlowModel {
    #[default]
    Linear,
    Measured(MeasuredFlowCurve),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum CurveError {
    #[error("full-scale flow must be finite and positive")]
    InvalidFullScale,
    #[error("directional curve points must be finite, ordered, and nondecreasing")]
    InvalidPoints,
    #[error("inverse curve must contain 101 bounded nondecreasing targets starting at zero")]
    InvalidTargets,
}

impl MeasuredFlowCurve {
    pub fn new(
        opening: Vec<FlowPoint>,
        closing: Vec<FlowPoint>,
        full_scale_lpm: f64,
        max_percent: u8,
        target_counts_by_percent: Vec<u16>,
    ) -> Result<Self, CurveError> {
        if !full_scale_lpm.is_finite() || full_scale_lpm <= 0.0 {
            return Err(CurveError::InvalidFullScale);
        }
        if !(5..=100).contains(&max_percent)
            || !max_percent.is_multiple_of(5)
            || !valid_points(&opening, max_percent)
            || !valid_points(&closing, max_percent)
        {
            return Err(CurveError::InvalidPoints);
        }
        if target_counts_by_percent.len() != 101
            || target_counts_by_percent[0] != 0
            || target_counts_by_percent
                .iter()
                .any(|&count| count > u16::from(max_percent) * 100)
            || !target_counts_by_percent
                .windows(2)
                .all(|pair| pair[0] <= pair[1])
        {
            return Err(CurveError::InvalidTargets);
        }
        Ok(Self {
            opening,
            closing,
            full_scale_lpm,
        })
    }

    pub fn full_scale_lpm(&self) -> f64 {
        self.full_scale_lpm
    }

    pub fn flow_at(&self, position_percent: f64, opening: bool) -> f64 {
        let points = if opening {
            &self.opening
        } else {
            &self.closing
        };
        interpolate(points, position_percent)
    }

    pub fn target_per_mille(&self, flow_lpm: f64, opening: bool) -> u16 {
        let points = if opening {
            &self.opening
        } else {
            &self.closing
        };
        let flow_lpm = flow_lpm.clamp(0.0, self.full_scale_lpm);
        let position = if flow_lpm <= points[0].flow_lpm {
            points[0].position_percent
        } else {
            points
                .windows(2)
                .find_map(|pair| {
                    if flow_lpm > pair[1].flow_lpm {
                        return None;
                    }
                    if pair[0].flow_lpm == pair[1].flow_lpm {
                        return Some(pair[0].position_percent);
                    }
                    let fraction =
                        (flow_lpm - pair[0].flow_lpm) / (pair[1].flow_lpm - pair[0].flow_lpm);
                    Some(
                        pair[0].position_percent
                            + (pair[1].position_percent - pair[0].position_percent) * fraction,
                    )
                })
                .unwrap_or_else(|| {
                    points
                        .last()
                        .expect("validated non-empty curve")
                        .position_percent
                })
        };
        (position * 10.0).round().clamp(0.0, 1000.0) as u16
    }
}

impl ValveFlowModel {
    pub fn full_scale_lpm(&self) -> f64 {
        match self {
            Self::Linear => 10.0,
            Self::Measured(curve) => curve.full_scale_lpm(),
        }
    }

    pub fn flow_at(&self, position_percent: f64, opening: bool) -> f64 {
        match self {
            Self::Linear => position_percent.clamp(0.0, 100.0) / 10.0,
            Self::Measured(curve) => curve.flow_at(position_percent, opening),
        }
    }

    pub fn target_per_mille(&self, flow_lpm: f64, opening: bool) -> u16 {
        match self {
            Self::Linear => (flow_lpm * 100.0).round().clamp(0.0, 1000.0) as u16,
            Self::Measured(curve) => curve.target_per_mille(flow_lpm, opening),
        }
    }
}

fn valid_points(points: &[FlowPoint], max_percent: u8) -> bool {
    points.len() >= 2
        && points.iter().all(|point| {
            point.position_percent.is_finite()
                && (0.0..=100.0).contains(&point.position_percent)
                && point.flow_lpm.is_finite()
                && point.flow_lpm >= 0.0
        })
        && points.windows(2).all(|pair| {
            pair[0].position_percent < pair[1].position_percent
                && pair[0].flow_lpm <= pair[1].flow_lpm
        })
        && points[0].position_percent <= 1.0
        && points[0].flow_lpm <= 0.1
        && points.last().is_some_and(|point| {
            point.position_percent >= f64::from(max_percent) - 1.0 && point.flow_lpm > 0.0
        })
}

fn interpolate(points: &[FlowPoint], position_percent: f64) -> f64 {
    let position_percent = position_percent.clamp(0.0, 100.0);
    if position_percent <= points[0].position_percent {
        return points[0].flow_lpm;
    }
    for pair in points.windows(2) {
        if position_percent <= pair[1].position_percent {
            let fraction = (position_percent - pair[0].position_percent)
                / (pair[1].position_percent - pair[0].position_percent);
            return pair[0].flow_lpm + (pair[1].flow_lpm - pair[0].flow_lpm) * fraction;
        }
    }
    points.last().expect("validated non-empty curve").flow_lpm
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_curve_selects_direction_and_converts_flow_to_targets() {
        let curve = MeasuredFlowCurve::new(
            vec![
                FlowPoint {
                    position_percent: 0.0,
                    flow_lpm: 0.0,
                },
                FlowPoint {
                    position_percent: 100.0,
                    flow_lpm: 10.0,
                },
            ],
            vec![
                FlowPoint {
                    position_percent: 0.0,
                    flow_lpm: 0.0,
                },
                FlowPoint {
                    position_percent: 100.0,
                    flow_lpm: 8.0,
                },
            ],
            10.0,
            100,
            std::iter::once(0)
                .chain(std::iter::repeat_n(100, 100))
                .collect(),
        )
        .unwrap();
        assert_eq!(curve.flow_at(50.0, true), 5.0);
        assert_eq!(curve.flow_at(50.0, false), 4.0);
        assert_eq!(curve.target_per_mille(5.0, true), 500);
    }

    #[test]
    fn measured_curve_rejects_bad_order_and_inverse_targets() {
        let valid = vec![
            FlowPoint {
                position_percent: 0.0,
                flow_lpm: 0.0,
            },
            FlowPoint {
                position_percent: 100.0,
                flow_lpm: 10.0,
            },
        ];
        let mut bad = valid.clone();
        bad.reverse();
        assert_eq!(
            MeasuredFlowCurve::new(bad, valid.clone(), 10.0, 100, vec![0; 101]),
            Err(CurveError::InvalidPoints)
        );
        let mut targets = vec![0; 101];
        targets[100] = 10_001;
        assert_eq!(
            MeasuredFlowCurve::new(valid.clone(), valid, 10.0, 100, targets),
            Err(CurveError::InvalidTargets)
        );
    }
}
