use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::OutletConfig;

pub const MIN_SUPPLY_PRESSURE_KPA: f64 = 100.0;
const MIN_INLET_SPAN_C: f64 = 5.0;
const MIN_COLD_PROOF_FLOW_LPM: f64 = 0.2;
const MIN_STOPPED_FLOW_LPM: f64 = 0.1;
const MIN_COMMAND_FOR_FLOW_CHECK: u16 = 150;
const MAX_VALVE_STEP_PER_CYCLE: u16 = 100;
const SHORTFALL_THRESHOLD_LPM: f64 = 0.3;
const SHORTFALL_DELAY: Duration = Duration::from_secs(1);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
const COLD_PROOF_TIMEOUT: Duration = Duration::from_millis(750);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SupplyReading {
    pub hot_temperature_c: f64,
    pub cold_temperature_c: f64,
    pub hot_pressure_kpa: f64,
    pub cold_pressure_kpa: f64,
}

impl SupplyReading {
    pub fn is_healthy(self) -> bool {
        self.hot_temperature_c.is_finite()
            && self.cold_temperature_c.is_finite()
            && self.hot_pressure_kpa.is_finite()
            && self.cold_pressure_kpa.is_finite()
            && (-10.0..=100.0).contains(&self.hot_temperature_c)
            && (-10.0..=50.0).contains(&self.cold_temperature_c)
            && self.hot_temperature_c - self.cold_temperature_c >= MIN_INLET_SPAN_C
            && (MIN_SUPPLY_PRESSURE_KPA..=1200.0).contains(&self.hot_pressure_kpa)
            && (MIN_SUPPLY_PRESSURE_KPA..=1200.0).contains(&self.cold_pressure_kpa)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OutletReading {
    pub hot_flow_lpm: f64,
    pub cold_flow_lpm: f64,
    pub mixed_temperature_c: f64,
}

impl OutletReading {
    pub fn is_valid(self) -> bool {
        self.hot_flow_lpm.is_finite()
            && self.cold_flow_lpm.is_finite()
            && self.mixed_temperature_c.is_finite()
            && (0.0..=100.0).contains(&self.hot_flow_lpm)
            && (0.0..=100.0).contains(&self.cold_flow_lpm)
            && (-10.0..=100.0).contains(&self.mixed_temperature_c)
    }

    pub fn total_flow_lpm(self) -> f64 {
        self.hot_flow_lpm + self.cold_flow_lpm
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ValveDemand {
    pub hot_per_mille: u16,
    pub cold_per_mille: u16,
}

impl ValveDemand {
    fn closed() -> Self {
        Self::default()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum OutletState {
    Off,
    ProvingColdFlow,
    Regulating,
    Stopping,
    Faulted {
        reason: String,
        closure_confirmed: bool,
    },
}

impl OutletState {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::ProvingColdFlow => "proving_cold_flow",
            Self::Regulating => "regulating",
            Self::Stopping => "stopping",
            Self::Faulted { .. } => "faulted",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum CommandError {
    HomeAssistantOffline,
    OutletNotIdle,
    InvalidTemperature,
    InvalidFlow,
    InvalidReadings,
    FaultNotRecoverable,
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::HomeAssistantOffline => "Home Assistant is offline or its status is unknown",
            Self::OutletNotIdle => "outlet must be off and not faulted",
            Self::InvalidTemperature => {
                "requested temperature is outside configured or feasible limits"
            }
            Self::InvalidFlow => "requested flow is outside configured limits",
            Self::InvalidReadings => "fresh, healthy sensor readings are required",
            Self::FaultNotRecoverable => {
                "fault reset requires healthy supply and verified stopped flow"
            }
        })
    }
}

impl std::error::Error for CommandError {}

pub struct OutletController {
    config: OutletConfig,
    target_temperature_c: f64,
    target_flow_lpm: f64,
    state: OutletState,
    demand: ValveDemand,
    deadline: Option<Instant>,
    state_since: Instant,
    shortfall_since: Option<Instant>,
    flow_shortfall_lpm: f64,
}

impl OutletController {
    pub fn new(config: OutletConfig, now: Instant, persisted_fault: Option<String>) -> Self {
        let state = match persisted_fault {
            Some(reason) => OutletState::Faulted {
                reason,
                closure_confirmed: false,
            },
            None => OutletState::Off,
        };
        Self {
            target_temperature_c: config.default_temperature_c,
            target_flow_lpm: config.default_flow_lpm,
            config,
            state,
            demand: ValveDemand::closed(),
            deadline: None,
            state_since: now,
            shortfall_since: None,
            flow_shortfall_lpm: 0.0,
        }
    }

    pub fn config(&self) -> &OutletConfig {
        &self.config
    }

    pub fn state(&self) -> &OutletState {
        &self.state
    }

    pub fn state_name(&self) -> &'static str {
        self.state.name()
    }

    pub fn demand(&self) -> ValveDemand {
        self.demand
    }

    pub fn target_temperature_c(&self) -> f64 {
        self.target_temperature_c
    }

    pub fn target_flow_lpm(&self) -> f64 {
        self.target_flow_lpm
    }

    pub fn flow_shortfall_lpm(&self) -> f64 {
        self.flow_shortfall_lpm
    }

    pub fn closure_confirmed(&self) -> bool {
        matches!(
            self.state,
            OutletState::Faulted {
                closure_confirmed: true,
                ..
            }
        ) || matches!(self.state, OutletState::Off)
    }

    pub fn has_fault(&self) -> bool {
        matches!(self.state, OutletState::Faulted { .. })
    }

    pub fn set_temperature_target(
        &mut self,
        target: f64,
        supply: SupplyReading,
    ) -> Result<(), CommandError> {
        if !target.is_finite()
            || target < 25.0
            || target > self.config.max_temperature_c
            || target >= self.config.trip_temperature_c
            || !supply.is_healthy()
            || target <= supply.cold_temperature_c
            || target >= supply.hot_temperature_c
        {
            return Err(CommandError::InvalidTemperature);
        }
        self.target_temperature_c = target;
        Ok(())
    }

    pub fn set_flow_target(&mut self, target: f64) -> Result<(), CommandError> {
        if !target.is_finite() || target <= 0.0 || target > self.config.max_flow_lpm {
            return Err(CommandError::InvalidFlow);
        }
        self.target_flow_lpm = target;
        Ok(())
    }

    pub fn start(
        &mut self,
        now: Instant,
        ha_online: bool,
        supply: SupplyReading,
        reading: OutletReading,
    ) -> Result<(), CommandError> {
        if !ha_online {
            return Err(CommandError::HomeAssistantOffline);
        }
        if !matches!(self.state, OutletState::Off) || !self.closure_confirmed() {
            return Err(CommandError::OutletNotIdle);
        }
        if !supply.is_healthy()
            || !reading.is_valid()
            || reading.total_flow_lpm() > MIN_STOPPED_FLOW_LPM
            || self.target_temperature_c <= supply.cold_temperature_c
            || self.target_temperature_c >= supply.hot_temperature_c
        {
            return Err(CommandError::InvalidReadings);
        }
        self.deadline = Some(now + Duration::from_secs(self.config.max_run_seconds));
        self.state = OutletState::ProvingColdFlow;
        self.state_since = now;
        self.demand = ValveDemand {
            hot_per_mille: 0,
            cold_per_mille: flow_to_valve(self.target_flow_lpm.min(2.0)),
        };
        self.clear_shortfall();
        Ok(())
    }

    pub fn stop(&mut self, now: Instant) {
        if matches!(
            self.state,
            OutletState::ProvingColdFlow | OutletState::Regulating
        ) {
            self.state = OutletState::Stopping;
            self.state_since = now;
            self.demand.hot_per_mille = 0;
        }
    }

    pub fn reset_fault(
        &mut self,
        supply: SupplyReading,
        reading: OutletReading,
    ) -> Result<(), CommandError> {
        if !self.has_fault()
            || !supply.is_healthy()
            || !reading.is_valid()
            || reading.total_flow_lpm() > MIN_STOPPED_FLOW_LPM
        {
            return Err(CommandError::FaultNotRecoverable);
        }
        self.state = OutletState::Off;
        self.state_since = Instant::now();
        self.demand = ValveDemand::closed();
        self.deadline = None;
        self.clear_shortfall();
        Ok(())
    }

    pub fn trip(&mut self, now: Instant, reason: impl Into<String>) {
        if self.has_fault() {
            return;
        }
        self.state = OutletState::Faulted {
            reason: reason.into(),
            closure_confirmed: false,
        };
        self.state_since = now;
        self.demand = ValveDemand::closed();
        self.deadline = None;
        self.clear_shortfall();
    }

    pub fn step(
        &mut self,
        now: Instant,
        supply: Option<SupplyReading>,
        reading: Option<OutletReading>,
    ) {
        let active = matches!(
            self.state,
            OutletState::ProvingColdFlow | OutletState::Regulating | OutletState::Stopping
        );
        if let (Some(supply), Some(reading)) = (supply, reading) {
            if self.has_fault() {
                if reading.is_valid()
                    && reading.total_flow_lpm() <= MIN_STOPPED_FLOW_LPM
                    && let OutletState::Faulted {
                        closure_confirmed, ..
                    } = &mut self.state
                {
                    *closure_confirmed = true;
                }
            } else if !supply.is_healthy() {
                self.trip(now, "shared water supply is unhealthy");
            } else if !reading.is_valid() {
                self.trip(now, "outlet sensor reading is invalid");
            } else if reading.mixed_temperature_c >= self.config.trip_temperature_c {
                self.trip(now, "mixed water reached the configured temperature trip");
            }
        } else if active {
            self.trip(now, "Modbus sensor data is unavailable");
        }

        if self.has_fault() {
            self.demand = ValveDemand::closed();
            return;
        }
        let (Some(supply), Some(reading)) = (supply, reading) else {
            return;
        };

        if matches!(self.state, OutletState::ProvingColdFlow) {
            if reading.cold_flow_lpm >= MIN_COLD_PROOF_FLOW_LPM
                && reading.hot_flow_lpm <= MIN_STOPPED_FLOW_LPM
            {
                self.state = OutletState::Regulating;
                self.state_since = now;
            } else if now.duration_since(self.state_since) >= COLD_PROOF_TIMEOUT {
                self.trip(now, "cold flow was not established");
            }
        }

        if matches!(self.state, OutletState::Regulating) {
            if self.deadline.is_some_and(|deadline| now >= deadline) {
                self.stop(now);
                return;
            }
            if reading.cold_flow_lpm < MIN_COLD_PROOF_FLOW_LPM
                && self.demand.cold_per_mille >= MIN_COMMAND_FOR_FLOW_CHECK
            {
                self.trip(now, "cold flow was lost");
                return;
            }
            self.regulate(now, supply, reading);
        }

        if matches!(self.state, OutletState::Stopping) {
            self.demand.hot_per_mille = 0;
            if reading.hot_flow_lpm <= MIN_STOPPED_FLOW_LPM {
                self.demand.cold_per_mille = 0;
            }
            if reading.total_flow_lpm() <= MIN_STOPPED_FLOW_LPM {
                self.state = OutletState::Off;
                self.state_since = now;
                self.deadline = None;
            } else if now.duration_since(self.state_since) >= STOP_TIMEOUT {
                self.trip(now, "flow did not stop after valves were commanded closed");
            }
        }
    }

    fn regulate(&mut self, now: Instant, supply: SupplyReading, reading: OutletReading) {
        let span = supply.hot_temperature_c - supply.cold_temperature_c;
        if span < MIN_INLET_SPAN_C {
            self.trip(now, "hot/cold inlet temperatures are not separable");
            return;
        }

        let ideal_hot_fraction = (self.target_temperature_c - supply.cold_temperature_c) / span;
        let temperature_trim =
            ((self.target_temperature_c - reading.mixed_temperature_c) * 0.005).clamp(-0.01, 0.01);
        let hot_fraction = (ideal_hot_fraction + temperature_trim).clamp(0.02, 0.98);
        let hot_flow_target = self.target_flow_lpm * hot_fraction;
        let cold_flow_target = self.target_flow_lpm - hot_flow_target;
        let pressure_scale = (supply.hot_pressure_kpa.min(supply.cold_pressure_kpa) / 300.0)
            .sqrt()
            .clamp(0.1, 1.0);
        let hot_command = flow_to_valve(hot_flow_target / pressure_scale);
        let cold_command = flow_to_valve(cold_flow_target / pressure_scale);
        self.demand = ValveDemand {
            hot_per_mille: bounded_step(
                self.demand.hot_per_mille,
                hot_command,
                MAX_VALVE_STEP_PER_CYCLE,
            ),
            cold_per_mille: bounded_step(
                self.demand.cold_per_mille,
                cold_command,
                MAX_VALVE_STEP_PER_CYCLE,
            ),
        };

        self.flow_shortfall_lpm = (self.target_flow_lpm - reading.total_flow_lpm()).max(0.0);
        if self.flow_shortfall_lpm >= SHORTFALL_THRESHOLD_LPM {
            self.shortfall_since.get_or_insert(now);
        } else {
            self.clear_shortfall();
        }
        if self
            .shortfall_since
            .is_some_and(|since| now.duration_since(since) < SHORTFALL_DELAY)
        {
            self.flow_shortfall_lpm = 0.0;
        }
    }

    fn clear_shortfall(&mut self) {
        self.shortfall_since = None;
        self.flow_shortfall_lpm = 0.0;
    }
}

fn flow_to_valve(flow_lpm: f64) -> u16 {
    (flow_lpm * 100.0).round().clamp(0.0, 1000.0) as u16
}

fn bounded_step(current: u16, target: u16, maximum_step: u16) -> u16 {
    if target > current {
        current + (target - current).min(maximum_step)
    } else {
        current - (current - target).min(maximum_step)
    }
}

pub fn validate_fault_store(contents: &str) -> Result<std::collections::HashMap<String, String>> {
    let faults: std::collections::HashMap<String, String> =
        serde_json::from_str(contents).context("parse persisted fault state")?;
    for (id, reason) in &faults {
        crate::config::validate_id(id)?;
        if reason.trim().is_empty() {
            bail!("persisted fault reason for {id} is empty");
        }
    }
    Ok(faults)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn supply() -> SupplyReading {
        SupplyReading {
            hot_temperature_c: 60.0,
            cold_temperature_c: 12.0,
            hot_pressure_kpa: 300.0,
            cold_pressure_kpa: 300.0,
        }
    }

    fn config() -> OutletConfig {
        OutletConfig {
            id: "shower".to_owned(),
            name: "Shower (simulation)".to_owned(),
            default_temperature_c: 38.0,
            max_temperature_c: 40.0,
            trip_temperature_c: 42.0,
            default_flow_lpm: 7.0,
            max_flow_lpm: 8.0,
            max_run_seconds: 900,
        }
    }

    #[test]
    fn start_is_cold_first_and_requires_ha_and_idle_flow() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        assert_eq!(
            controller.start(now, false, supply(), OutletReading::default()),
            Err(CommandError::HomeAssistantOffline)
        );
        controller
            .start(now, true, supply(), OutletReading::default())
            .unwrap();
        assert_eq!(controller.state_name(), "proving_cold_flow");
        assert_eq!(controller.demand().hot_per_mille, 0);
        assert!(controller.demand().cold_per_mille > 0);
    }

    #[test]
    fn mixed_target_and_flow_follow_measured_mix_and_report_shortfall() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), OutletReading::default())
            .unwrap();
        let proving = OutletReading {
            hot_flow_lpm: 0.0,
            cold_flow_lpm: 1.0,
            mixed_temperature_c: 12.0,
        };
        controller.step(
            now + Duration::from_millis(100),
            Some(supply()),
            Some(proving),
        );
        assert_eq!(controller.state_name(), "regulating");
        controller.step(
            now + Duration::from_secs(2),
            Some(supply()),
            Some(OutletReading {
                hot_flow_lpm: 2.0,
                cold_flow_lpm: 2.0,
                mixed_temperature_c: 36.0,
            }),
        );
        assert!((controller.flow_shortfall_lpm() - 3.0).abs() < 0.01);
        assert!(controller.demand().hot_per_mille > 0);
        assert!(controller.demand().cold_per_mille > 0);
    }

    #[test]
    fn trip_latches_and_reset_needs_healthy_idle_flow() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), OutletReading::default())
            .unwrap();
        controller.step(
            now + Duration::from_millis(100),
            Some(supply()),
            Some(OutletReading {
                hot_flow_lpm: 4.0,
                cold_flow_lpm: 2.0,
                mixed_temperature_c: 42.0,
            }),
        );
        assert!(controller.has_fault());
        assert_eq!(controller.demand(), ValveDemand::closed());
        assert!(
            controller
                .reset_fault(
                    supply(),
                    OutletReading {
                        hot_flow_lpm: 0.1,
                        cold_flow_lpm: 0.1,
                        mixed_temperature_c: 20.0,
                    }
                )
                .is_err()
        );
        controller.step(
            now + Duration::from_millis(200),
            Some(supply()),
            Some(OutletReading {
                hot_flow_lpm: 0.0,
                cold_flow_lpm: 0.0,
                mixed_temperature_c: 20.0,
            }),
        );
        assert!(controller.closure_confirmed());
        controller
            .reset_fault(
                supply(),
                OutletReading {
                    hot_flow_lpm: 0.0,
                    cold_flow_lpm: 0.0,
                    mixed_temperature_c: 20.0,
                },
            )
            .unwrap();
        assert_eq!(controller.state_name(), "off");
    }

    #[test]
    fn deadline_is_not_extended_by_a_repeated_start() {
        let now = Instant::now();
        let mut short_run = config();
        short_run.max_run_seconds = 1;
        let mut controller = OutletController::new(short_run, now, None);
        controller
            .start(now, true, supply(), OutletReading::default())
            .unwrap();
        assert_eq!(
            controller.start(
                now + Duration::from_millis(500),
                true,
                supply(),
                OutletReading::default()
            ),
            Err(CommandError::OutletNotIdle)
        );
        controller.step(
            now + Duration::from_secs(1),
            Some(supply()),
            Some(OutletReading {
                hot_flow_lpm: 0.0,
                cold_flow_lpm: 1.0,
                mixed_temperature_c: 12.0,
            }),
        );
        assert_eq!(controller.state_name(), "stopping");
    }

    #[test]
    fn normal_stop_closes_hot_before_cold() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), OutletReading::default())
            .unwrap();
        controller.step(
            now + Duration::from_millis(100),
            Some(supply()),
            Some(OutletReading {
                cold_flow_lpm: 1.0,
                mixed_temperature_c: 12.0,
                ..OutletReading::default()
            }),
        );
        let cold_demand = controller.demand().cold_per_mille;
        controller.stop(now + Duration::from_millis(200));
        assert_eq!(controller.demand().hot_per_mille, 0);
        assert_eq!(controller.demand().cold_per_mille, cold_demand);

        controller.step(
            now + Duration::from_millis(300),
            Some(supply()),
            Some(OutletReading {
                hot_flow_lpm: 1.0,
                cold_flow_lpm: 3.0,
                mixed_temperature_c: 38.0,
            }),
        );
        assert_eq!(controller.state_name(), "stopping");
        assert_eq!(controller.demand().cold_per_mille, cold_demand);

        controller.step(
            now + Duration::from_millis(400),
            Some(supply()),
            Some(OutletReading {
                cold_flow_lpm: 3.0,
                mixed_temperature_c: 12.0,
                ..OutletReading::default()
            }),
        );
        assert_eq!(controller.demand(), ValveDemand::closed());
        controller.step(
            now + Duration::from_millis(500),
            Some(supply()),
            Some(OutletReading::default()),
        );
        assert_eq!(controller.state_name(), "off");
    }

    #[test]
    fn shared_supply_fault_latches_even_an_idle_outlet() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        let bad_supply = SupplyReading {
            cold_pressure_kpa: 0.0,
            ..supply()
        };
        controller.step(now, Some(bad_supply), Some(OutletReading::default()));
        assert!(controller.has_fault());
        assert_eq!(controller.demand(), ValveDemand::closed());
    }

    #[test]
    fn target_adjustments_are_rate_limited_but_trips_close_immediately() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), OutletReading::default())
            .unwrap();
        let demand = controller.demand();
        controller.step(
            now + Duration::from_millis(100),
            Some(supply()),
            Some(OutletReading {
                cold_flow_lpm: 1.0,
                mixed_temperature_c: 12.0,
                ..OutletReading::default()
            }),
        );
        assert!(controller.demand().hot_per_mille <= MAX_VALVE_STEP_PER_CYCLE);
        assert!(
            controller.demand().cold_per_mille <= demand.cold_per_mille + MAX_VALVE_STEP_PER_CYCLE
        );
        controller.trip(now + Duration::from_millis(200), "test trip");
        assert_eq!(controller.demand(), ValveDemand::closed());
    }
}
