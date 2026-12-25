use std::{num::NonZeroU32, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, de};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Opening(u8);

impl Opening {
    pub fn percent(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Opening {
    type Error = String;

    fn try_from(value: u8) -> std::result::Result<Self, Self::Error> {
        if value <= 100 {
            Ok(Self(value))
        } else {
            Err("opening must be between 0 and 100 percent".to_owned())
        }
    }
}

impl<'de> Deserialize<'de> for Opening {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        Self::try_from(u8::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    label: String,
    hot: Option<Opening>,
    cold: Option<Opening>,
    temperature_c: Option<f64>,
    flow_lpm: Option<f64>,
    start: Option<bool>,
    stop: Option<bool>,
    hold_s: NonZeroU32,
}

#[derive(Clone, Debug)]
pub(super) struct Step {
    pub label: String,
    pub demand: Demand,
    hold_s: NonZeroU32,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Demand {
    Openings {
        hot: Opening,
        cold: Opening,
    },
    Targets {
        temperature_c: f64,
        flow_lpm: f64,
        start: bool,
    },
    Stop,
}

impl Step {
    pub fn hold_seconds(&self) -> u32 {
        self.hold_s.get()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    step: Vec<RawStep>,
}

#[derive(Clone, Debug)]
pub(super) struct Plan {
    pub steps: Vec<Step>,
    pub total_seconds: u32,
}

impl Plan {
    pub fn load(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("read mix plan {}", path.display()))?;
        let document: Document = toml::from_str(&contents)
            .with_context(|| format!("parse mix plan {}", path.display()))?;
        Self::from_steps(document.step)
            .with_context(|| format!("validate mix plan {}", path.display()))
    }

    pub fn uses_controller(&self) -> bool {
        !matches!(self.steps[0].demand, Demand::Openings { .. })
    }

    fn from_steps(raw: Vec<RawStep>) -> Result<Self> {
        ensure!(
            !raw.is_empty(),
            "mix plan must contain at least one [[step]]"
        );
        let mut total_seconds = 0u32;
        let mut steps: Vec<Step> = Vec::with_capacity(raw.len());
        let mut running = false;
        for (index, step) in raw.into_iter().enumerate() {
            ensure!(
                !step.label.trim().is_empty(),
                "step {} has an empty label",
                index + 1
            );
            let demand = match (
                step.hot,
                step.cold,
                step.temperature_c,
                step.flow_lpm,
                step.start,
                step.stop,
            ) {
                (Some(hot), Some(cold), None, None, None, None) => Demand::Openings { hot, cold },
                (None, None, Some(temperature_c), Some(flow_lpm), start, None)
                    if temperature_c.is_finite()
                        && flow_lpm.is_finite()
                        && flow_lpm > 0.0
                        && start == (!running).then_some(true) =>
                {
                    running = true;
                    Demand::Targets {
                        temperature_c,
                        flow_lpm,
                        start: start.is_some(),
                    }
                }
                (None, None, None, None, None, Some(true)) if running => {
                    running = false;
                    Demand::Stop
                }
                _ => anyhow::bail!(
                    "step {} needs hot/cold openings, valid controller targets (start=true only to start), or stop=true while running",
                    index + 1
                ),
            };
            ensure!(
                steps
                    .first()
                    .is_none_or(|first| matches!(first.demand, Demand::Openings { .. })
                        == matches!(demand, Demand::Openings { .. })),
                "manual and controller steps cannot be combined in one plan"
            );
            total_seconds = total_seconds
                .checked_add(step.hold_s.get())
                .context("mix plan duration overflows seconds")?;
            steps.push(Step {
                label: step.label,
                hold_s: step.hold_s,
                demand,
            });
        }
        ensure!(!running, "a controller plan must end with stop=true");
        Ok(Self {
            steps,
            total_seconds,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Plan> {
        let document: Document = toml::from_str(text).context("parse test plan")?;
        Plan::from_steps(document.step)
    }

    #[test]
    fn parses_steps_and_sums_the_hold_duration() {
        let plan = parse(
            r#"
                [[step]]
                label = "cold"
                hot = 0
                cold = 25
                hold_s = 5

                [[step]]
                label = "mixed"
                hot = 30
                cold = 20
                hold_s = 7
            "#,
        )
        .unwrap();
        assert_eq!(plan.total_seconds, 12);
        assert!(
            matches!(plan.steps[1].demand, Demand::Openings { hot, .. } if hot.percent() == 30)
        );
    }

    #[test]
    fn rejects_invalid_openings_durations_and_empty_plans() {
        for text in [
            "",
            r#"[[step]]
               label = "bad"
               hot = 101
               cold = 0
               hold_s = 1"#,
            r#"[[step]]
               label = "bad"
               hot = 0
               cold = 0
               hold_s = 0"#,
            r#"[[step]]
               label = " "
               hot = 0
               cold = 0
               hold_s = 1"#,
        ] {
            assert!(parse(text).is_err(), "accepted {text:?}");
        }
    }
}
