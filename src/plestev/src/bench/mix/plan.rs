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
pub(super) struct Step {
    pub label: String,
    pub hot: Opening,
    pub cold: Opening,
    hold_s: NonZeroU32,
}

impl Step {
    pub fn hold_seconds(&self) -> u32 {
        self.hold_s.get()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    step: Vec<Step>,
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

    fn from_steps(steps: Vec<Step>) -> Result<Self> {
        ensure!(
            !steps.is_empty(),
            "mix plan must contain at least one [[step]]"
        );
        let mut total_seconds = 0u32;
        for (index, step) in steps.iter().enumerate() {
            ensure!(
                !step.label.trim().is_empty(),
                "step {} has an empty label",
                index + 1
            );
            total_seconds = total_seconds
                .checked_add(step.hold_seconds())
                .context("mix plan duration overflows seconds")?;
        }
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
        assert_eq!(plan.steps[1].hot.percent(), 30);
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
