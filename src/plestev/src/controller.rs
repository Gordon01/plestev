use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use plestev_devices::k24::PULSE_LITERS;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{OutletConfig, SupplyConfig};

pub const MIN_SUPPLY_PRESSURE_KPA: f64 = 100.0;
const MIN_INLET_SPAN_C: f64 = 5.0;
const MIN_STOPPED_FLOW_LPM: f64 = 0.1;
/// The bench buses drop an isolated reply about once a minute; hold the last demand
/// through shorter gaps instead of tripping.
const MAX_MISSED_SAMPLES: u8 = 3;
/// Match the observed A20 travel rate of about 13 %/s.
const VALVE_SLEW_PER_SECOND: f64 = 130.0;
const SHORTFALL_THRESHOLD_LPM: f64 = 0.3;
const SHORTFALL_DELAY: Duration = Duration::from_secs(1);
/// Leave time for valve 70's measured 10.8 to 11.4 s full stroke and feedback.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
/// A20-485: up to about 0.3 s before the drive reverses, then about 0.55 s to open 2 %.
const COLD_PROOF_TIMEOUT: Duration = Duration::from_secs(8);
const COLD_PROOF_VOLUME_L: f64 = 2.0 * PULSE_LITERS;
const MIN_COLD_FLOW_COMMAND: u16 = 150;
const HOT_METER_STARTUP_GRACE: Duration = Duration::from_secs(8);
const METER_PROGRESS_GRACE: Duration = Duration::from_secs(3);
const METER_VOLUME_ROUNDING_TOLERANCE_L: f64 = 1e-9;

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

impl From<SupplyConfig> for SupplyReading {
    fn from(config: SupplyConfig) -> Self {
        Self {
            hot_temperature_c: config.hot_temperature_c,
            cold_temperature_c: config.cold_temperature_c,
            hot_pressure_kpa: config.pressure_kpa,
            cold_pressure_kpa: config.pressure_kpa,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OutletReading {
    pub hot_flow_lpm: f64,
    pub cold_flow_lpm: f64,
    pub mixed_temperature_c: Option<f64>,
    pub clean_flow_lpm: Option<f64>,
    pub hot_measured_liters: Option<f64>,
    pub cold_measured_liters: Option<f64>,
    /// Every valve holds its rest target: zero, or a learned parking position while off.
    pub valves_at_rest: bool,
}

impl OutletReading {
    pub fn is_valid(self, config: &OutletConfig) -> bool {
        self.hot_flow_lpm.is_finite()
            && self.cold_flow_lpm.is_finite()
            && (0.0..=100.0).contains(&self.hot_flow_lpm)
            && (0.0..=100.0).contains(&self.cold_flow_lpm)
            && match config.temperature_limits() {
                Some(_) => {
                    self.mixed_temperature_c.is_some_and(|temperature| {
                        temperature.is_finite() && (-10.0..=100.0).contains(&temperature)
                    }) && self.clean_flow_lpm.is_none()
                        && self.hot_measured_liters.is_some_and(f64::is_finite)
                        && self.cold_measured_liters.is_some_and(f64::is_finite)
                }
                None => self
                    .clean_flow_lpm
                    .is_some_and(|flow| flow.is_finite() && (0.0..=100.0).contains(&flow)),
            }
    }

    pub fn total_flow_lpm(self) -> f64 {
        self.clean_flow_lpm
            .unwrap_or(self.hot_flow_lpm + self.cold_flow_lpm)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ValveDemand {
    pub hot_per_mille: u16,
    pub cold_per_mille: u16,
    pub clean_per_mille: u16,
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
        flowmeter_reports_stopped: bool,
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

#[derive(Clone, Debug, PartialEq, Error)]
pub enum CommandError {
    #[error("Home Assistant is offline or its status is unknown")]
    HomeAssistantOffline,
    #[error("outlet must be off and not faulted")]
    OutletNotIdle,
    #[error("requested temperature is outside configured or feasible limits")]
    InvalidTemperature,
    #[error("requested flow is outside configured limits")]
    InvalidFlow,
    #[error("fresh, healthy sensor readings are required")]
    InvalidReadings,
    #[error("valve {0} feedback predates its latest acknowledged target")]
    ValveFeedbackStale(u16),
    #[error("valve {0} has not confirmed its rest target, feedback there and no error")]
    ValveNotAtRest(u16),
    #[error("fault reset requires healthy supply and meter-reported stopped flow")]
    FaultNotRecoverable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct StopRequest {
    pub(crate) at: Instant,
    pub(crate) meter_fault: bool,
}

impl StopRequest {
    fn new(at: Instant) -> Self {
        Self {
            at,
            meter_fault: false,
        }
    }
}

pub struct OutletController {
    config: OutletConfig,
    target_temperature_c: Option<f64>,
    target_flow_lpm: f64,
    state: OutletState,
    stop_request: Option<StopRequest>,
    demand: ValveDemand,
    /// Where a normal Stop parks each channel, per mille; zero closes it.
    park: [u16; 2],
    deadline: Option<Instant>,
    state_since: Instant,
    shortfall_since: Option<Instant>,
    flow_shortfall_lpm: f64,
    cold_proof_start_liters: Option<f64>,
    hot_progress_liters: Option<f64>,
    hot_progress_since: Instant,
    cold_progress_liters: Option<f64>,
    cold_progress_since: Instant,
    expected_hot_flow_lpm: f64,
    expected_cold_flow_lpm: f64,
    stopped_flow_verified: bool,
    missed_samples: u8,
    last_slew_at: Instant,
    slew_remainder: [f64; 3],
}

impl OutletController {
    pub fn new(config: OutletConfig, now: Instant, persisted_fault: Option<String>) -> Self {
        let state = match persisted_fault {
            Some(reason) => OutletState::Faulted {
                reason,
                flowmeter_reports_stopped: false,
            },
            None => OutletState::Off,
        };
        Self {
            target_temperature_c: config.temperature_limits().map(|limits| limits.0),
            target_flow_lpm: config.default_flow_lpm,
            config,
            state,
            stop_request: Some(StopRequest::new(now)),
            demand: ValveDemand::closed(),
            park: [0; 2],
            deadline: None,
            state_since: now,
            shortfall_since: None,
            flow_shortfall_lpm: 0.0,
            cold_proof_start_liters: None,
            hot_progress_liters: None,
            hot_progress_since: now,
            cold_progress_liters: None,
            cold_progress_since: now,
            expected_hot_flow_lpm: 0.0,
            expected_cold_flow_lpm: 0.0,
            stopped_flow_verified: false,
            missed_samples: 0,
            last_slew_at: now,
            slew_remainder: [0.0; 3],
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

    /// Each channel's demanded rest target while off or stopping; zero otherwise.
    pub fn rest_targets(&self) -> [u16; 2] {
        if matches!(self.state, OutletState::Off | OutletState::Stopping) {
            [0, 1].map(|channel| self.channel(channel))
        } else {
            [0; 2]
        }
    }

    /// Sets where the next normal Stop parks each channel. Startup, faults and shutdown
    /// always close to zero.
    pub fn set_park(&mut self, park: [u16; 2]) {
        self.park = park;
    }

    /// Closes a parked channel to zero.
    pub fn release_park(&mut self, channel: usize) {
        if matches!(self.state, OutletState::Off | OutletState::Stopping) {
            *self.channel_mut(channel) = 0;
        }
    }

    fn channel(&self, channel: usize) -> u16 {
        match (self.config.temperature_limits().is_some(), channel) {
            (true, 0) => self.demand.hot_per_mille,
            (true, _) => self.demand.cold_per_mille,
            (false, 0) => self.demand.clean_per_mille,
            (false, _) => 0,
        }
    }

    fn channel_mut(&mut self, channel: usize) -> &mut u16 {
        match (self.config.temperature_limits().is_some(), channel) {
            (true, 0) => &mut self.demand.hot_per_mille,
            (true, _) => &mut self.demand.cold_per_mille,
            (false, 0) => &mut self.demand.clean_per_mille,
            (false, _) => unreachable!("a clean outlet has a single valve channel"),
        }
    }

    pub fn target_temperature_c(&self) -> Option<f64> {
        self.target_temperature_c
    }

    pub fn target_flow_lpm(&self) -> f64 {
        self.target_flow_lpm
    }

    pub fn flow_shortfall_lpm(&self) -> f64 {
        self.flow_shortfall_lpm
    }

    pub fn flowmeter_reports_stopped(&self) -> bool {
        matches!(
            self.state,
            OutletState::Faulted {
                flowmeter_reports_stopped: true,
                ..
            }
        ) || (matches!(self.state, OutletState::Off) && self.stopped_flow_verified)
    }

    pub fn has_fault(&self) -> bool {
        matches!(self.state, OutletState::Faulted { .. })
    }

    pub(crate) fn stop_request(&self) -> Option<StopRequest> {
        self.stop_request
    }

    pub fn set_temperature_target(
        &mut self,
        target: f64,
        supply: SupplyReading,
    ) -> Result<(), CommandError> {
        let Some((_, max_temperature_c, trip_temperature_c)) = self.config.temperature_limits()
        else {
            return Err(CommandError::InvalidTemperature);
        };
        if !target.is_finite()
            || target < 25.0
            || target > max_temperature_c
            || target >= trip_temperature_c
            || !supply.is_healthy()
            || target <= supply.cold_temperature_c
            || target >= supply.hot_temperature_c
        {
            return Err(CommandError::InvalidTemperature);
        }
        self.target_temperature_c = Some(target);
        Ok(())
    }

    pub fn set_flow_target(&mut self, target: f64) -> Result<(), CommandError> {
        if !(self.config.min_flow_lpm..=self.config.max_flow_lpm).contains(&target) {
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
        let resuming_stop = matches!(self.state, OutletState::Stopping);
        if !matches!(self.state, OutletState::Off | OutletState::Stopping) {
            return Err(CommandError::OutletNotIdle);
        }
        if !reading.is_valid(&self.config)
            || (!resuming_stop && reading.total_flow_lpm() > MIN_STOPPED_FLOW_LPM)
        {
            return Err(CommandError::InvalidReadings);
        }
        let mixer = self.config.temperature_limits().is_some();
        if mixer
            && (!supply.is_healthy()
                || self.target_temperature_c.is_none_or(|target| {
                    target <= supply.cold_temperature_c || target >= supply.hot_temperature_c
                }))
        {
            return Err(CommandError::InvalidReadings);
        }
        self.deadline = Some(now + Duration::from_secs(self.config.max_run_seconds));
        self.stopped_flow_verified = false;
        self.missed_samples = 0;
        self.state = if mixer {
            OutletState::ProvingColdFlow
        } else {
            OutletState::Regulating
        };
        self.state_since = now;
        self.stop_request = None;
        self.last_slew_at = now;
        self.slew_remainder = [0.0; 3];
        self.demand = if mixer {
            self.hot_progress_liters = reading.hot_measured_liters;
            self.hot_progress_since = now;
            self.cold_proof_start_liters = reading.cold_measured_liters;
            self.cold_progress_liters = reading.cold_measured_liters;
            self.cold_progress_since = now;
            ValveDemand {
                hot_per_mille: 0,
                cold_per_mille: self.config.flow_models[1]
                    .target_per_mille(self.target_flow_lpm.min(2.0), true),
                clean_per_mille: 0,
            }
        } else {
            ValveDemand {
                clean_per_mille: self.config.flow_models[0]
                    .target_per_mille(self.target_flow_lpm, true),
                ..ValveDemand::default()
            }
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
            self.stop_request = Some(StopRequest::new(now));
            let channels = if self.config.temperature_limits().is_some() {
                0..2
            } else {
                0..1
            };
            for channel in channels {
                let park = self.park[channel];
                let demand = self.channel_mut(channel);
                // Park only by closing onto the position; a valve already below it closes.
                *demand = if *demand > park { park } else { 0 };
            }
        }
    }

    pub fn reset_fault(
        &mut self,
        supply: SupplyReading,
        reading: OutletReading,
    ) -> Result<(), CommandError> {
        if !self.has_fault()
            || (self.config.temperature_limits().is_some() && !supply.is_healthy())
            || !reading.is_valid(&self.config)
            || reading.total_flow_lpm() > MIN_STOPPED_FLOW_LPM
        {
            return Err(CommandError::FaultNotRecoverable);
        }
        self.state = OutletState::Off;
        self.stop_request = None;
        self.stopped_flow_verified = true;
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
            flowmeter_reports_stopped: false,
        };
        self.stop_request = Some(StopRequest::new(now));
        self.stopped_flow_verified = false;
        self.state_since = now;
        self.demand = ValveDemand::closed();
        self.deadline = None;
        self.clear_shortfall();
    }

    fn trip_on_meter(&mut self, now: Instant, reason: &str) {
        self.trip(now, reason);
        if let Some(request) = &mut self.stop_request {
            request.meter_fault = true;
        }
    }

    pub fn step(
        &mut self,
        now: Instant,
        supply: Option<SupplyReading>,
        reading: Option<OutletReading>,
    ) {
        let slew_elapsed = now.saturating_duration_since(self.last_slew_at);
        self.last_slew_at = now;
        let active = matches!(
            self.state,
            OutletState::ProvingColdFlow | OutletState::Regulating | OutletState::Stopping
        );
        if let Some(reading) = reading {
            self.missed_samples = 0;
            let mixer = self.config.temperature_limits().is_some();
            if self.has_fault() {
                if reading.is_valid(&self.config)
                    && reading.total_flow_lpm() <= MIN_STOPPED_FLOW_LPM
                    && let OutletState::Faulted {
                        flowmeter_reports_stopped,
                        ..
                    } = &mut self.state
                {
                    *flowmeter_reports_stopped = true;
                }
            } else if !reading.is_valid(&self.config) {
                self.trip(now, "outlet sensor reading is invalid");
            } else if mixer && supply.is_none_or(|supply| !supply.is_healthy()) {
                self.trip(now, "shared water supply is unhealthy");
            } else if mixer
                && reading
                    .mixed_temperature_c
                    .zip(self.config.temperature_limits())
                    .is_some_and(|(temperature, (_, _, trip))| temperature >= trip)
            {
                self.trip(now, "mixed water reached the configured temperature trip");
            } else if matches!(self.state, OutletState::Off) {
                self.stopped_flow_verified = reading.total_flow_lpm() <= MIN_STOPPED_FLOW_LPM;
            } else if active {
                self.stopped_flow_verified = false;
            }
        } else if active {
            self.missed_samples = self.missed_samples.saturating_add(1);
            if self.missed_samples >= MAX_MISSED_SAMPLES {
                self.trip(
                    now,
                    format!("Modbus sensor data was unavailable for {MAX_MISSED_SAMPLES} samples"),
                );
            }
        } else if matches!(self.state, OutletState::Off) {
            self.stopped_flow_verified = false;
        }

        if self.has_fault() {
            self.demand = ValveDemand::closed();
            return;
        }
        let Some(reading) = reading else {
            return;
        };
        let supply = supply.unwrap_or_default();

        if self.target_temperature_c.is_some()
            && let Some(current) = reading.hot_measured_liters
            && let Some(previous) = self.hot_progress_liters
        {
            if current < previous {
                self.trip_on_meter(now, "hot flow meter volume decreased");
                return;
            }
            if current > previous {
                self.hot_progress_liters = Some(current);
                self.hot_progress_since = now;
            }
        }

        if self.target_temperature_c.is_some()
            && let Some(current) = reading.cold_measured_liters
            && let Some(previous) = self.cold_progress_liters
        {
            if current < previous {
                self.trip_on_meter(now, "cold flow meter volume decreased");
                return;
            }
            if current > previous {
                self.cold_progress_liters = Some(current);
                self.cold_progress_since = now;
            }
        }

        if matches!(self.state, OutletState::ProvingColdFlow) {
            if reading.cold_flow_lpm <= MIN_STOPPED_FLOW_LPM {
                self.cold_proof_start_liters = reading.cold_measured_liters;
            }
            let proof_volume = reading
                .cold_measured_liters
                .zip(self.cold_proof_start_liters)
                .is_some_and(|(current, start)| {
                    current - start + METER_VOLUME_ROUNDING_TOLERANCE_L >= COLD_PROOF_VOLUME_L
                });
            if proof_volume && reading.hot_flow_lpm <= MIN_STOPPED_FLOW_LPM {
                self.state = OutletState::Regulating;
                self.state_since = now;
                self.hot_progress_liters = reading.hot_measured_liters;
                self.hot_progress_since = now;
            } else if now.duration_since(self.state_since) >= COLD_PROOF_TIMEOUT {
                self.trip_on_meter(now, "cold flow was not established");
            }
        }

        if matches!(self.state, OutletState::Regulating) {
            if self.deadline.is_some_and(|deadline| now >= deadline) {
                self.stop(now);
                return;
            }
            if let Some(target_temperature) = self.target_temperature_c {
                if reading.cold_flow_lpm <= MIN_STOPPED_FLOW_LPM {
                    self.trip_on_meter(now, "cold flow meter reports stopped flow while mixing");
                    return;
                }
                let hot_lost_after =
                    meter_lost_after(self.expected_hot_flow_lpm, HOT_METER_STARTUP_GRACE);
                let cold_lost_after =
                    meter_lost_after(self.expected_cold_flow_lpm, METER_PROGRESS_GRACE);
                if self.demand.hot_per_mille >= MIN_COLD_FLOW_COMMAND
                    && now.duration_since(self.hot_progress_since) >= hot_lost_after
                {
                    self.trip_on_meter(now, "hot flow stopped increasing its measured volume");
                    return;
                }
                if self.demand.cold_per_mille >= MIN_COLD_FLOW_COMMAND
                    && now.duration_since(self.cold_progress_since) >= cold_lost_after
                {
                    self.trip_on_meter(now, "cold flow stopped increasing its measured volume");
                    return;
                }
                self.regulate(now, supply, reading, target_temperature, slew_elapsed);
            } else if let Some(flow) = reading.clean_flow_lpm {
                self.demand.clean_per_mille = bounded_slew(
                    self.demand.clean_per_mille,
                    self.config.flow_models[0]
                        .target_per_mille(self.target_flow_lpm, self.target_flow_lpm >= flow),
                    slew_elapsed,
                    &mut self.slew_remainder[2],
                );
                self.flow_shortfall_lpm = (self.target_flow_lpm - flow).max(0.0);
            }
        }

        if matches!(self.state, OutletState::Stopping) {
            if reading.valves_at_rest && reading.total_flow_lpm() <= MIN_STOPPED_FLOW_LPM {
                self.state = OutletState::Off;
                self.stopped_flow_verified = true;
                self.state_since = now;
                self.deadline = None;
            } else if now.duration_since(self.state_since) >= STOP_TIMEOUT {
                self.trip(
                    now,
                    "closed valve feedback or stopped flow was not confirmed",
                );
            }
        }
    }

    fn regulate(
        &mut self,
        now: Instant,
        supply: SupplyReading,
        reading: OutletReading,
        target_temperature: f64,
        slew_elapsed: Duration,
    ) {
        let span = supply.hot_temperature_c - supply.cold_temperature_c;
        if span < MIN_INLET_SPAN_C {
            self.trip(now, "hot/cold inlet temperatures are not separable");
            return;
        }

        let mixed_temperature = reading
            .mixed_temperature_c
            .unwrap_or(supply.cold_temperature_c);
        let ideal_hot_fraction = (target_temperature - supply.cold_temperature_c) / span;
        let temperature_trim =
            ((target_temperature - mixed_temperature) * 0.005).clamp(-0.01, 0.01);
        let hot_fraction = (ideal_hot_fraction + temperature_trim).clamp(0.02, 0.98);
        let hot_flow_target = self.target_flow_lpm * hot_fraction;
        let cold_flow_target = self.target_flow_lpm - hot_flow_target;
        let pressure_scale = (supply.hot_pressure_kpa.min(supply.cold_pressure_kpa) / 300.0)
            .sqrt()
            .clamp(0.1, 1.0);
        self.expected_cold_flow_lpm = cold_flow_target / pressure_scale;
        self.expected_hot_flow_lpm = hot_flow_target / pressure_scale;
        let hot_command = self.config.flow_models[0].target_per_mille(
            hot_flow_target / pressure_scale,
            hot_flow_target >= reading.hot_flow_lpm,
        );
        let cold_command = self.config.flow_models[1].target_per_mille(
            cold_flow_target / pressure_scale,
            cold_flow_target >= reading.cold_flow_lpm,
        );
        self.demand = ValveDemand {
            hot_per_mille: bounded_slew(
                self.demand.hot_per_mille,
                hot_command,
                slew_elapsed,
                &mut self.slew_remainder[0],
            ),
            cold_per_mille: bounded_slew(
                self.demand.cold_per_mille,
                cold_command,
                slew_elapsed,
                &mut self.slew_remainder[1],
            ),
            clean_per_mille: 0,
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

fn bounded_slew(current: u16, target: u16, elapsed: Duration, remainder: &mut f64) -> u16 {
    if current == target {
        *remainder = 0.0;
        return current;
    }
    let available = elapsed.as_secs_f64() * VALVE_SLEW_PER_SECOND + *remainder;
    let maximum_step = available.floor().min(f64::from(u16::MAX)) as u16;
    if maximum_step == 0 {
        *remainder = available;
        return current;
    }
    let distance = current.abs_diff(target);
    let step = distance.min(maximum_step);
    *remainder = if step < maximum_step {
        0.0
    } else {
        available - f64::from(step)
    };
    if target > current {
        current + step
    } else {
        current - step
    }
}

fn meter_lost_after(expected_flow_lpm: f64, grace: Duration) -> Duration {
    let pulse_timeout = if expected_flow_lpm > 0.0 {
        2.0 * 60.0 * PULSE_LITERS / expected_flow_lpm
    } else {
        0.0
    };
    grace + Duration::from_secs_f64(pulse_timeout)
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
            min_flow_lpm: 1.0,
            default_flow_lpm: 7.0,
            max_flow_lpm: 8.0,
            max_run_seconds: 900,
            kind: crate::config::OutletKind::Mixing {
                default_temperature_c: 38.0,
                max_temperature_c: 40.0,
                trip_temperature_c: 42.0,
                probe: "probe".to_owned(),
                hot: "hot".to_owned(),
                cold: "cold".to_owned(),
            },
            flow_models: [
                plestev_devices::curve::ValveFlowModel::Linear,
                plestev_devices::curve::ValveFlowModel::Linear,
            ],
        }
    }

    fn clean_config() -> OutletConfig {
        OutletConfig {
            id: "garden-tap".to_owned(),
            name: "Garden tap".to_owned(),
            min_flow_lpm: 1.0,
            default_flow_lpm: 5.0,
            max_flow_lpm: 8.0,
            max_run_seconds: 900,
            kind: crate::config::OutletKind::Clean {
                branch: "branch".to_owned(),
            },
            flow_models: [
                plestev_devices::curve::ValveFlowModel::Linear,
                plestev_devices::curve::ValveFlowModel::Linear,
            ],
        }
    }

    fn mixing_reading(
        hot_flow_lpm: f64,
        cold_flow_lpm: f64,
        mixed_temperature_c: f64,
        cold_measured_liters: f64,
    ) -> OutletReading {
        OutletReading {
            hot_flow_lpm,
            cold_flow_lpm,
            mixed_temperature_c: Some(mixed_temperature_c),
            clean_flow_lpm: None,
            hot_measured_liters: Some(cold_measured_liters),
            cold_measured_liters: Some(cold_measured_liters),
            valves_at_rest: false,
        }
    }

    #[test]
    fn start_is_cold_first_and_requires_ha_and_idle_flow() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        assert_eq!(
            controller.start(now, false, supply(), mixing_reading(0.0, 0.0, 12.0, 0.0)),
            Err(CommandError::HomeAssistantOffline)
        );
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 0.0))
            .unwrap();
        assert_eq!(controller.state_name(), "proving_cold_flow");
        assert_eq!(controller.demand().hot_per_mille, 0);
        assert!(controller.demand().cold_per_mille > 0);
    }

    #[test]
    fn start_during_stopping_reopens_cold_and_restarts_cold_proof() {
        let now = Instant::now();
        let mut config = config();
        config.max_run_seconds = 10;
        let mut controller = OutletController::new(config, now, None);
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 10.0))
            .unwrap();
        let stop_at = now + Duration::from_millis(100);
        controller.stop(stop_at);

        let resumed_at = now + Duration::from_millis(200);
        controller
            .start(
                resumed_at,
                true,
                supply(),
                mixing_reading(0.5, 1.0, 20.0, 10.0),
            )
            .unwrap();
        assert_eq!(controller.state_name(), "proving_cold_flow");
        assert_eq!(
            controller.deadline,
            Some(resumed_at + Duration::from_secs(10))
        );
        assert_eq!(controller.demand().hot_per_mille, 0);
        assert!(controller.demand().cold_per_mille > 0);

        controller.step(
            resumed_at + Duration::from_millis(100),
            Some(supply()),
            Some(mixing_reading(0.5, 1.0, 20.0, 10.0 + PULSE_LITERS)),
        );
        assert_eq!(controller.state_name(), "proving_cold_flow");
        assert_eq!(controller.demand().hot_per_mille, 0);

        controller.step(
            resumed_at + Duration::from_millis(200),
            Some(supply()),
            Some(mixing_reading(0.0, 1.0, 20.0, 10.0 + COLD_PROOF_VOLUME_L)),
        );
        assert_eq!(controller.state_name(), "regulating");
    }

    #[test]
    fn flow_target_must_lie_within_the_configured_range() {
        let mut controller = OutletController::new(config(), Instant::now(), None);
        assert_eq!(
            controller.set_flow_target(0.5),
            Err(CommandError::InvalidFlow)
        );
        assert_eq!(
            controller.set_flow_target(8.5),
            Err(CommandError::InvalidFlow)
        );
        assert_eq!(
            controller.set_flow_target(f64::NAN),
            Err(CommandError::InvalidFlow)
        );
        controller.set_flow_target(1.0).unwrap();
        assert_eq!(controller.target_flow_lpm(), 1.0);
    }

    #[test]
    fn cold_proof_requires_fresh_meter_volume_before_hot_can_open() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 1.0))
            .unwrap();
        controller.step(
            now + Duration::from_secs(2),
            Some(supply()),
            Some(mixing_reading(0.0, 1.0, 12.0, 1.0)),
        );
        assert_eq!(controller.state_name(), "proving_cold_flow");
        assert_eq!(controller.demand().hot_per_mille, 0);
        controller.step(
            now + Duration::from_secs(3),
            Some(supply()),
            Some(mixing_reading(0.0, 0.0, 12.0, 1.01)),
        );
        assert_eq!(controller.state_name(), "proving_cold_flow");
        assert_eq!(controller.demand().hot_per_mille, 0);
        controller.step(
            now + Duration::from_secs(4),
            Some(supply()),
            Some(mixing_reading(0.0, 1.0, 12.0, 1.01)),
        );
        assert_eq!(controller.state_name(), "proving_cold_flow");
        controller.step(
            now + Duration::from_secs(5),
            Some(supply()),
            Some(mixing_reading(0.0, 1.0, 12.0, 1.02)),
        );
        assert_eq!(controller.state_name(), "regulating");
        assert!(controller.demand().hot_per_mille > 0);
    }

    #[test]
    fn holds_demand_through_missed_samples_and_trips_on_the_third() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 1.0))
            .unwrap();
        let demand = controller.demand();
        for second in [1, 2] {
            controller.step(now + Duration::from_secs(second), Some(supply()), None);
            assert_eq!(controller.state_name(), "proving_cold_flow");
            assert_eq!(controller.demand(), demand);
        }
        controller.step(
            now + Duration::from_secs(3),
            Some(supply()),
            Some(mixing_reading(0.0, 1.0, 12.0, 1.01)),
        );
        for second in [4, 5] {
            controller.step(now + Duration::from_secs(second), Some(supply()), None);
            assert!(!controller.has_fault());
        }
        controller.step(now + Duration::from_secs(6), Some(supply()), None);
        assert!(controller.has_fault());
        assert_eq!(controller.demand(), ValveDemand::closed());
    }

    #[test]
    fn cold_proof_times_out_without_volume_growth() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 1.0))
            .unwrap();
        controller.step(
            now + COLD_PROOF_TIMEOUT,
            Some(supply()),
            Some(mixing_reading(0.0, 0.0, 12.0, 1.0)),
        );
        assert!(controller.has_fault());
        assert_eq!(controller.demand(), ValveDemand::closed());
    }

    #[test]
    fn loss_of_cold_meter_progress_latches_a_fault() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 1.0))
            .unwrap();
        controller.step(
            now + Duration::from_millis(100),
            Some(supply()),
            Some(mixing_reading(0.0, 1.0, 12.0, 1.01)),
        );
        assert_eq!(controller.state_name(), "regulating");
        controller.step(
            now + Duration::from_secs(4),
            Some(supply()),
            Some(mixing_reading(0.0, 1.0, 12.0, 1.01)),
        );
        assert!(controller.has_fault());
        assert_eq!(controller.demand(), ValveDemand::closed());
    }

    #[test]
    fn hot_meter_progress_timeout_starts_after_cold_proof() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 1.0))
            .unwrap();
        controller.step(
            now + Duration::from_secs(1),
            Some(supply()),
            Some(mixing_reading(0.0, 1.0, 12.0, 1.01)),
        );
        assert_eq!(controller.state_name(), "regulating");

        controller.step(
            now + Duration::from_millis(8_900),
            Some(supply()),
            Some(OutletReading {
                hot_flow_lpm: 0.0,
                cold_flow_lpm: 1.0,
                mixed_temperature_c: Some(12.0),
                clean_flow_lpm: None,
                hot_measured_liters: Some(1.01),
                cold_measured_liters: Some(1.02),
                valves_at_rest: false,
            }),
        );
        assert!(!controller.has_fault());

        controller.step(
            now + Duration::from_millis(9_200),
            Some(supply()),
            Some(OutletReading {
                hot_flow_lpm: 0.0,
                cold_flow_lpm: 1.0,
                mixed_temperature_c: Some(12.0),
                clean_flow_lpm: None,
                hot_measured_liters: Some(1.01),
                cold_measured_liters: Some(1.02),
                valves_at_rest: false,
            }),
        );
        assert!(controller.has_fault());
        assert_eq!(controller.demand(), ValveDemand::closed());
    }

    #[test]
    fn falling_cold_meter_volume_latches_a_fault() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 1.0))
            .unwrap();
        controller.step(
            now + Duration::from_millis(100),
            Some(supply()),
            Some(mixing_reading(0.0, 0.0, 12.0, 0.99)),
        );
        assert!(controller.has_fault());
        assert_eq!(controller.demand(), ValveDemand::closed());
    }

    #[test]
    fn clean_outlet_controls_one_flow_without_temperature_or_supply_sensors() {
        let now = Instant::now();
        let mut controller = OutletController::new(clean_config(), now, None);
        let stopped = OutletReading {
            clean_flow_lpm: Some(0.0),
            ..OutletReading::default()
        };
        assert_eq!(controller.target_temperature_c(), None);
        assert_eq!(
            controller.set_temperature_target(38.0, SupplyReading::default()),
            Err(CommandError::InvalidTemperature)
        );
        controller
            .start(now, true, SupplyReading::default(), stopped)
            .unwrap();
        assert_eq!(controller.state_name(), "regulating");
        assert!(controller.demand().clean_per_mille > 0);
        assert_eq!(controller.demand().hot_per_mille, 0);
        assert_eq!(controller.demand().cold_per_mille, 0);
        controller.step(
            now + Duration::from_secs(2),
            None,
            Some(OutletReading {
                clean_flow_lpm: Some(3.0),
                ..OutletReading::default()
            }),
        );
        assert!(!controller.has_fault());
        assert!((controller.flow_shortfall_lpm() - 2.0).abs() < 0.01);
    }

    #[test]
    fn mixed_target_and_flow_follow_measured_mix_and_report_shortfall() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 0.0))
            .unwrap();
        let proving = mixing_reading(0.0, 1.0, 12.0, 0.01);
        controller.step(
            now + Duration::from_millis(100),
            Some(supply()),
            Some(proving),
        );
        assert_eq!(controller.state_name(), "regulating");
        controller.step(
            now + Duration::from_secs(2),
            Some(supply()),
            Some(mixing_reading(2.0, 2.0, 36.0, 0.02)),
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
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 0.0))
            .unwrap();
        controller.step(
            now + Duration::from_millis(100),
            Some(supply()),
            Some(mixing_reading(4.0, 2.0, 42.0, 0.01)),
        );
        assert!(controller.has_fault());
        assert_eq!(controller.demand(), ValveDemand::closed());
        assert!(
            controller
                .reset_fault(supply(), mixing_reading(0.1, 0.1, 20.0, 0.01))
                .is_err()
        );
        controller.step(
            now + Duration::from_millis(200),
            Some(supply()),
            Some(mixing_reading(0.0, 0.0, 20.0, 0.01)),
        );
        assert!(controller.flowmeter_reports_stopped());
        controller
            .reset_fault(supply(), mixing_reading(0.0, 0.0, 20.0, 0.01))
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
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 0.0))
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
            Some(mixing_reading(0.0, 1.0, 12.0, 0.01)),
        );
        assert_eq!(controller.state_name(), "stopping");
    }

    #[test]
    fn a_normal_stop_parks_only_by_closing_onto_the_position() {
        let now = Instant::now();
        for (park, parked) in [([400, 30], [0, 30]), ([0, 300], [0, 0])] {
            let mut controller = OutletController::new(config(), now, None);
            controller.set_park(park);
            controller
                .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 0.0))
                .unwrap();
            assert_eq!(controller.demand().cold_per_mille, 200);
            controller.stop(now);
            assert_eq!(controller.rest_targets(), parked);
            controller.trip(now, "test");
            assert_eq!(controller.demand(), ValveDemand::closed());
        }
    }

    #[test]
    fn normal_stop_requests_both_valves_closed_and_waits_for_feedback() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 0.0))
            .unwrap();
        controller.step(
            now + Duration::from_millis(100),
            Some(supply()),
            Some(OutletReading {
                cold_flow_lpm: 1.0,
                mixed_temperature_c: Some(12.0),
                hot_measured_liters: Some(0.0),
                cold_measured_liters: Some(0.01),
                ..OutletReading::default()
            }),
        );
        let cold_demand = controller.demand().cold_per_mille;
        controller.stop(now + Duration::from_millis(200));
        assert_eq!(controller.demand().hot_per_mille, 0);
        assert_eq!(controller.demand().cold_per_mille, 0);
        assert!(cold_demand > 0);

        controller.step(
            now + Duration::from_millis(300),
            Some(supply()),
            Some(OutletReading {
                hot_flow_lpm: 1.0,
                cold_flow_lpm: 3.0,
                mixed_temperature_c: Some(38.0),
                hot_measured_liters: Some(0.02),
                cold_measured_liters: Some(0.02),
                ..OutletReading::default()
            }),
        );
        assert_eq!(controller.state_name(), "stopping");
        assert_eq!(controller.demand(), ValveDemand::closed());

        controller.step(
            now + Duration::from_millis(400),
            Some(supply()),
            Some(mixing_reading(0.0, 0.0, 30.0, 0.02)),
        );
        assert_eq!(controller.state_name(), "stopping");
        assert_eq!(controller.demand(), ValveDemand::closed());

        controller.step(
            now + Duration::from_millis(500),
            Some(supply()),
            Some(OutletReading {
                cold_flow_lpm: 3.0,
                mixed_temperature_c: Some(12.0),
                hot_measured_liters: Some(0.02),
                cold_measured_liters: Some(0.03),
                valves_at_rest: false,
                ..Default::default()
            }),
        );
        assert_eq!(controller.demand(), ValveDemand::closed());
        controller.step(
            now + Duration::from_millis(600),
            Some(supply()),
            Some(mixing_reading(0.0, 0.0, 12.0, 0.03)),
        );
        assert_eq!(controller.state_name(), "stopping");
        controller.step(
            now + Duration::from_millis(700),
            Some(supply()),
            Some(OutletReading {
                valves_at_rest: true,
                ..mixing_reading(0.0, 0.0, 12.0, 0.03)
            }),
        );
        assert_eq!(controller.state_name(), "off");
    }

    #[test]
    fn stop_timeout_allows_the_hot_valves_full_stroke_with_margin() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 0.0))
            .unwrap();
        controller.stop(now);

        controller.step(
            now + Duration::from_millis(11_400),
            Some(supply()),
            Some(mixing_reading(1.0, 1.0, 20.0, 0.01)),
        );
        assert_eq!(controller.state_name(), "stopping");

        controller.step(
            now + STOP_TIMEOUT,
            Some(supply()),
            Some(mixing_reading(1.0, 1.0, 20.0, 0.02)),
        );
        assert!(controller.has_fault());
    }

    #[test]
    fn shared_supply_fault_latches_even_an_idle_outlet() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        let bad_supply = SupplyReading {
            cold_pressure_kpa: 0.0,
            ..supply()
        };
        controller.step(
            now,
            Some(bad_supply),
            Some(mixing_reading(0.0, 0.0, 12.0, 0.0)),
        );
        assert!(controller.has_fault());
        assert_eq!(controller.demand(), ValveDemand::closed());
    }

    #[test]
    fn target_adjustments_are_rate_limited_but_trips_close_immediately() {
        let now = Instant::now();
        let mut controller = OutletController::new(config(), now, None);
        controller
            .start(now, true, supply(), mixing_reading(0.0, 0.0, 12.0, 0.0))
            .unwrap();
        let demand = controller.demand();
        controller.step(
            now + Duration::from_millis(100),
            Some(supply()),
            Some(OutletReading {
                cold_flow_lpm: 1.0,
                mixed_temperature_c: Some(12.0),
                cold_measured_liters: Some(0.01),
                ..OutletReading::default()
            }),
        );
        assert!(controller.demand().hot_per_mille <= 13);
        assert!(controller.demand().cold_per_mille <= demand.cold_per_mille + 13);
        controller.trip(now + Duration::from_millis(200), "test trip");
        assert_eq!(controller.demand(), ValveDemand::closed());
    }

    #[test]
    fn slew_limit_scales_with_elapsed_time_and_accumulates_fractional_counts() {
        let mut remainder = 0.0;
        let after_100_ms = bounded_slew(0, 1000, Duration::from_millis(100), &mut remainder);
        assert_eq!(after_100_ms, 13);
        let after_500_ms = bounded_slew(
            after_100_ms,
            1000,
            Duration::from_millis(500),
            &mut remainder,
        );
        assert_eq!(after_500_ms, 78);
        let after_idle = bounded_slew(after_500_ms, 1000, Duration::from_secs(10), &mut remainder);
        assert_eq!(after_idle, 1000);
    }
}
