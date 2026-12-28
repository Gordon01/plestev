use std::{fs::File, io::Read, ops::RangeInclusive, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use plestev_devices::a20;
use plestev_sim::SupplyStrength;
use serde::Deserialize;
use tokio::time::Instant;

use crate::{
    config::{OutletKind, ServiceConfig},
    device_io::BranchHandle,
    installation::{Installation, Mode},
};

const OUTLET: &str = "shower";
const TRACES: [(&str, &str); 9] = [
    ("streams", "docs/mixing/runs/mix-1798208014-8136-0.csv"),
    ("grid", "docs/mixing/runs/mix-1798208370-9524-0.csv"),
    ("dynamics", "docs/mixing/runs/mix-1798209106-10448-0.csv"),
    ("fronts", "docs/mixing/runs/mix-1798209580-11194-0.csv"),
    (
        "valve 71 hold 1",
        "docs/mixing/runs/mix-1798240442-95477-0.csv",
    ),
    (
        "valve 71 hold 2",
        "docs/mixing/runs/mix-1798240764-95980-0.csv",
    ),
    (
        "valve 71 hold 3",
        "docs/mixing/runs/mix-1798241016-96390-0.csv",
    ),
    ("live 1", "docs/mixing/runs/live-1798224778.csv"),
    ("live 2", "target/shower-live-20261225-230249.csv"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Hot,
    Cold,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Event {
    Target(Side, u16),
    Feedback(Side, i16, Option<u16>),
    Meter(Side, f64, Option<f64>),
    Temperature(f64),
}

#[derive(Clone, Copy)]
struct TimedEvent {
    at: Duration,
    line: u64,
    event: Event,
}

#[derive(Deserialize)]
struct Row {
    elapsed_s: f64,
    event: String,
    detail: String,
    outlet: Option<String>,
    hot_valve_s: Option<f64>,
    hot_feedback: Option<i16>,
    hot_target: Option<u16>,
    cold_valve_s: Option<f64>,
    cold_feedback: Option<i16>,
    cold_target: Option<u16>,
    hot_meter_s: Option<f64>,
    hot_measured_l: Option<f64>,
    hot_flow_lpm: Option<f64>,
    cold_meter_s: Option<f64>,
    cold_measured_l: Option<f64>,
    cold_flow_lpm: Option<f64>,
    probe_s: Option<f64>,
    probe_temperature_c: Option<f64>,
}

#[derive(Default)]
struct Timeline {
    events: Vec<TimedEvent>,
    targets: [Option<u16>; 2],
}

impl Timeline {
    fn read(input: impl Read) -> Result<Vec<TimedEvent>> {
        let mut reader = csv::Reader::from_reader(input);
        let mut timeline = Self::default();
        let headers = reader.headers()?.clone();
        for record in reader.records() {
            let record = record?;
            let line = record.position().context("missing CSV position")?.line();
            let row = record.deserialize(Some(&headers))?;
            timeline
                .add(row, line)
                .with_context(|| format!("CSV line {line}"))?;
        }
        ensure!(
            timeline.targets.iter().all(Option::is_some),
            "missing valve targets"
        );
        timeline.events.sort_by_key(|event| event.at);
        Ok(timeline.events)
    }

    fn add(&mut self, row: Row, line: u64) -> Result<()> {
        if row.outlet.as_deref().is_some_and(|outlet| outlet != OUTLET) {
            return Ok(());
        }
        match row.event.as_str() {
            "" => {
                for (side, at, feedback, target) in [
                    (Side::Hot, row.hot_valve_s, row.hot_feedback, row.hot_target),
                    (
                        Side::Cold,
                        row.cold_valve_s,
                        row.cold_feedback,
                        row.cold_target,
                    ),
                ] {
                    if let Some(feedback) = feedback {
                        let at =
                            at.with_context(|| format!("missing {side:?} valve reply time"))?;
                        self.push(at, line, Event::Feedback(side, feedback, target))?;
                    }
                }
                for (side, at, volume, display) in [
                    (
                        Side::Hot,
                        row.hot_meter_s,
                        row.hot_measured_l,
                        row.hot_flow_lpm,
                    ),
                    (
                        Side::Cold,
                        row.cold_meter_s,
                        row.cold_measured_l,
                        row.cold_flow_lpm,
                    ),
                ] {
                    let at = at.with_context(|| format!("missing {side:?} meter reply time"))?;
                    let volume =
                        volume.with_context(|| format!("missing {side:?} measured volume"))?;
                    ensure!(
                        volume.is_finite() && volume >= 0.0,
                        "invalid {side:?} measured volume"
                    );
                    self.push(at, line, Event::Meter(side, volume, display))?;
                }
                let at = row.probe_s.context("missing probe reply time")?;
                let temperature = row
                    .probe_temperature_c
                    .context("missing probe temperature")?;
                ensure!(temperature.is_finite(), "invalid probe temperature");
                self.push(at, line, Event::Temperature(temperature))?;
            }
            "closing" => {
                for side in [Side::Hot, Side::Cold] {
                    if self.targets[side as usize].is_some_and(|target| target != 0) {
                        self.push(row.elapsed_s, line, Event::Target(side, 0))?;
                    }
                }
            }
            event => {
                if let Some((side, target)) = self.target(event, &row.detail)? {
                    self.push(row.elapsed_s, line, Event::Target(side, target))?;
                }
            }
        }
        Ok(())
    }

    fn push(&mut self, at: f64, line: u64, event: Event) -> Result<()> {
        let at = Duration::try_from_secs_f64(at).context("invalid reply or event time")?;
        if let Event::Target(side, target) = event {
            self.targets[side as usize] = Some(target);
        }
        self.events.push(TimedEvent { at, line, event });
        Ok(())
    }

    fn target(&self, event: &str, detail: &str) -> Result<Option<(Side, u16)>> {
        let target = match event {
            "step_start" => {
                let (hot, _) = detail
                    .strip_prefix("hot=")
                    .and_then(|detail| detail.split_once("%; cold="))
                    .context("missing hot opening in step start")?;
                let target = a20::encode_percent(hot.parse().context("parse hot opening")?)
                    .context("hot opening outside 0 to 100 percent")?;
                (Side::Hot, target)
            }
            "write_acknowledged" => (
                Side::Cold,
                raw_target(
                    detail
                        .strip_prefix("cold target=")
                        .context("missing cold target")?,
                )?,
            ),
            "command" if detail.starts_with("hot=") => (
                Side::Cold,
                raw_target(
                    detail
                        .split_once("; cold=")
                        .context("missing cold target")?
                        .1,
                )?,
            ),
            "target_written" | "target_resent" if detail.starts_with("channel=") => {
                live_target(detail)?
            }
            "target_resent" => {
                let (name, reason) = detail
                    .split_once(" valve target ")
                    .context("invalid manual resend")?;
                let side = match name {
                    "hot" => Side::Hot,
                    "cold" => Side::Cold,
                    _ => bail!("unknown resend valve {name}"),
                };
                let target = if reason == "was unset" {
                    self.targets[side as usize].context("resend before initial target")?
                } else {
                    let (_, raw) = reason
                        .split_once(", wanted ")
                        .context("missing resend target")?;
                    parse_raw(raw)?
                };
                (side, target)
            }
            "target_written" => bail!("missing valve channel in target write"),
            _ => return Ok(None),
        };
        Ok(Some(target))
    }
}

fn raw_target(detail: &str) -> Result<u16> {
    parse_raw(
        detail
            .strip_suffix(" register units")
            .context("missing target units")?,
    )
}

fn parse_raw(raw: &str) -> Result<u16> {
    let raw = raw.parse().context("parse raw valve target")?;
    ensure!(
        raw <= a20::FULL_SCALE,
        "raw target outside valve range: {raw}"
    );
    Ok(raw)
}

fn live_target(detail: &str) -> Result<(Side, u16)> {
    let (channel, demand) = detail
        .strip_prefix("channel=")
        .and_then(|detail| detail.split_once("; demand=ValveDemand { "))
        .context("missing live write channel or demand")?;
    let (side, field) = match channel {
        "0" => (Side::Hot, "hot_per_mille: "),
        "1" => (Side::Cold, "cold_per_mille: "),
        _ => bail!("invalid mixing valve channel {channel}"),
    };
    let position = demand
        .split(", ")
        .find_map(|entry| entry.strip_prefix(field))
        .context("missing live valve position")?
        .parse()
        .context("parse live valve position")?;
    Ok((
        side,
        a20::encode_per_mille(position).context("live position exceeds 1000 per mille")?,
    ))
}

#[derive(Default)]
struct ErrorStats {
    squared: f64,
    count: u32,
}

impl ErrorStats {
    fn add(&mut self, recorded: f64, simulated: f64) -> Result<()> {
        let squared = self.squared + (recorded - simulated).powi(2);
        ensure!(squared.is_finite(), "non-finite squared replay error");
        self.squared = squared;
        self.count += 1;
        Ok(())
    }

    fn rms(&self) -> Result<f64> {
        ensure!(self.count != 0, "no comparable observations");
        Ok((self.squared / f64::from(self.count)).sqrt())
    }
}

#[derive(Default)]
struct FlowError {
    previous: Option<(Duration, f64, f64)>,
    stats: ErrorStats,
}

impl FlowError {
    fn interval(
        &mut self,
        at: Duration,
        recorded: f64,
        simulated: f64,
    ) -> Result<Option<(f64, f64)>> {
        if let Some((before, prior_recorded, prior_simulated)) =
            self.previous.replace((at, recorded, simulated))
        {
            ensure!(at > before, "meter reply times must increase");
            let recorded = recorded - prior_recorded;
            let simulated = simulated - prior_simulated;
            if recorded >= 0.0 && simulated >= 0.0 {
                let per_minute = 60.0 / (at - before).as_secs_f64();
                return Ok(Some((recorded * per_minute, simulated * per_minute)));
            }
        }
        Ok(None)
    }
}

pub(super) fn fitted_cold_supply(run: &str) -> Result<Option<SupplyStrength>> {
    let drift_start = match run {
        "valve 71 hold 1" => Some(220),
        "valve 71 hold 2" => Some(160),
        "valve 71 hold 3" => None,
        _ => return Ok(None),
    };
    let strength = SupplyStrength::new(43.0..50.0, 1.18)?;
    Ok(Some(match drift_start {
        Some(start) => strength.with_drift(
            Duration::from_secs(start)..Duration::from_secs(start + 60),
            1.205,
        )?,
        None => strength,
    }))
}

#[derive(Clone, Default)]
struct Scenario {
    cold_strength: Option<SupplyStrength>,
    inlet_temperatures: Option<[f64; 2]>,
    bench_valves: bool,
    calibration_readout: bool,
}

impl Scenario {
    fn fitted(run: &str) -> Result<Self> {
        let inlet_temperatures = match run {
            "streams" => Some([52.2, 19.5]),
            "grid" => Some([52.0, 19.2]),
            "fronts" => Some([52.0, 19.2]),
            "dynamics" => Some([52.0, 19.5]),
            _ => None,
        };
        Ok(Self {
            cold_strength: fitted_cold_supply(run)?,
            inlet_temperatures,
            ..Self::default()
        })
    }
}

#[derive(Default)]
struct ReplayErrors {
    flows: [FlowError; 2],
    feedback: [ErrorStats; 2],
    display: [ErrorStats; 2],
    temperature: ErrorStats,
    windows: [WindowErrors; 3],
}

#[derive(Default)]
struct WindowErrors {
    flows: [ErrorStats; 2],
    feedback: [ErrorStats; 2],
    temperature: ErrorStats,
}

#[derive(Default)]
struct Windows {
    fronts: Vec<RangeInclusive<Duration>>,
    reversals: Vec<RangeInclusive<Duration>>,
    target_losses: Vec<RangeInclusive<Duration>>,
}

impl Windows {
    const LABELS: [&str; 3] = ["front", "reversal", "observed target loss"];

    fn from_events(events: &[TimedEvent]) -> Self {
        let mut windows = Self::default();
        let mut targets = [0; 2];
        let mut directions = [0; 2];
        let mut last_set = [None; 2];
        let mut lost_target = [None; 2];
        for &TimedEvent { at, event, .. } in events {
            match event {
                Event::Target(side, target) => {
                    let i = side as usize;
                    if let Some((before, _)) = lost_target[i].take() {
                        windows.target_losses.push(before..=at);
                    }
                    let direction = (i32::from(target) - i32::from(targets[i])).signum();
                    if direction != 0 {
                        windows
                            .fronts
                            .push(at..=at.saturating_add(Duration::from_secs(22)));
                        if directions[i] == -direction {
                            windows
                                .reversals
                                .push(at..=at.saturating_add(Duration::from_secs(5)));
                        }
                        directions[i] = direction;
                        targets[i] = target;
                    }
                }
                Event::Feedback(side, _, Some(a20::UNSET_TARGET)) => {
                    let i = side as usize;
                    if let Some(before) = last_set[i].take() {
                        lost_target[i] = Some((before, at));
                    } else if let Some((_, last_unset)) = &mut lost_target[i] {
                        *last_unset = at;
                    }
                }
                Event::Feedback(side, _, Some(_)) => {
                    let i = side as usize;
                    if let Some((before, _)) = lost_target[i].take() {
                        windows.target_losses.push(before..=at);
                    }
                    last_set[i] = Some(at);
                }
                _ => {}
            }
        }
        windows.target_losses.extend(
            lost_target
                .into_iter()
                .flatten()
                .map(|(start, end)| start..=end),
        );
        windows
    }

    fn at<'a>(
        &self,
        at: Duration,
        stats: &'a mut [WindowErrors; 3],
    ) -> impl Iterator<Item = &'a mut WindowErrors> {
        let included = [&self.fronts, &self.reversals, &self.target_losses]
            .map(|ranges| ranges.iter().any(|range| range.contains(&at)));
        stats
            .iter_mut()
            .zip(included)
            .filter_map(|(stats, included)| included.then_some(stats))
    }
}

async fn replay(
    config: &ServiceConfig,
    events: &[TimedEvent],
    windows: &Windows,
    scenario: Scenario,
) -> Result<ReplayErrors> {
    const PLANT_TICK: Duration = Duration::from_millis(50);

    let installation = Installation::open(config.clone(), Mode::Simulate).await?;
    let config = installation.config();
    let outlet = config
        .outlets
        .iter()
        .find(|outlet| outlet.id == OUTLET)
        .context("missing shower outlet")?;
    let OutletKind::Mixing {
        hot, cold, probe, ..
    } = &outlet.kind
    else {
        bail!("shower outlet does not mix hot and cold water");
    };
    let simulator = installation
        .simulator()
        .context("missing replay simulator")?;
    if let Some([hot_c, cold_c]) = scenario.inlet_temperatures {
        simulator.set_warming_supply(hot_c, cold_c)?;
    }
    let valves = [hot, cold].map(|id| {
        let branch = config
            .branches
            .iter()
            .find(|branch| &branch.id == id)
            .with_context(|| format!("missing shower branch {id}"))?;
        config
            .valves
            .iter()
            .find(|valve| valve.id == branch.valve)
            .with_context(|| format!("missing valve on {id}"))
    });
    let [hot_valve, cold_valve] = valves;
    let cold_valve = cold_valve?;
    if let Some(strength) = scenario.cold_strength {
        simulator.set_supply_strength(&cold_valve.gateway, cold_valve.unit, strength)?;
    }
    if scenario.bench_valves {
        for (valve, profile) in [
            (hot_valve?, a20::BenchFeedback::Valve70Wet),
            (cold_valve, a20::BenchFeedback::Valve71),
        ] {
            simulator.use_bench_valve_feedback(&valve.gateway, valve.unit, profile)?;
        }
    }
    if scenario.calibration_readout {
        let branch = config
            .branches
            .iter()
            .find(|branch| &branch.id == cold)
            .context("missing shower cold branch")?;
        let meter = config
            .flowmeters
            .iter()
            .find(|meter| Some(&meter.id) == branch.flowmeter.as_ref())
            .context("missing shower cold meter")?;
        simulator.use_calibration_meter_readout(&meter.gateway, meter.unit)?;
    }
    let branches = [
        BranchHandle::new(&installation, hot)?,
        BranchHandle::new(&installation, cold)?,
    ];
    let probe = config.locate_probe(probe)?;
    let probe_bus = installation.bus_index(&probe.endpoint)?;
    let mut errors = ReplayErrors::default();
    let started = Instant::now();
    for &TimedEvent { at, line, event } in events {
        // A large clock jump would integrate the entire gap at the valve's final flow.
        while let Some(wait) = at
            .checked_sub(started.elapsed())
            .filter(|wait| !wait.is_zero())
        {
            crate::advance_test_time(wait.min(PLANT_TICK)).await;
        }
        async {
            match event {
                Event::Target(side, target) => {
                    branches[side as usize]
                        .valve()
                        .set_target(&installation, target)
                        .await
                }
                Event::Feedback(side, recorded, _) => {
                    let simulated = branches[side as usize]
                        .valve()
                        .read_valve(&installation)
                        .await?
                        .feedback;
                    let (recorded, simulated) = (f64::from(recorded), f64::from(simulated));
                    for window in windows.at(at, &mut errors.windows) {
                        window.feedback[side as usize].add(recorded, simulated)?;
                    }
                    errors.feedback[side as usize].add(recorded, simulated)
                }
                Event::Meter(side, recorded, display) => {
                    let simulated = branches[side as usize]
                        .meter()
                        .context("missing branch meter")?
                        .read_meter(&installation)
                        .await?
                        .0;
                    let flow = &mut errors.flows[side as usize];
                    if let Some((recorded, simulated)) =
                        flow.interval(at, recorded, simulated.measured_liters)?
                    {
                        flow.stats.add(recorded, simulated)?;
                        for window in windows.at(at, &mut errors.windows) {
                            window.flows[side as usize].add(recorded, simulated)?;
                        }
                    }
                    if let Some(display) = display {
                        errors.display[side as usize].add(display, simulated.flow_lpm)?;
                    }
                    Ok(())
                }
                Event::Temperature(recorded) => {
                    let simulated = installation
                        .bus(probe_bus)
                        .await?
                        .read_probe_temperature(probe.unit)
                        .await?;
                    for window in windows.at(at, &mut errors.windows) {
                        window.temperature.add(recorded, simulated)?;
                    }
                    errors.temperature.add(recorded, simulated)
                }
            }
        }
        .await
        .with_context(|| format!("replay CSV line {line} at {:.3} s", at.as_secs_f64()))?;
    }
    Ok(errors)
}

#[tokio::test]
#[ignore = "requires the local bench and live CSV traces"]
async fn recorded_shower_baseline() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let config = ServiceConfig::load(&root.join("config.toml"))?;
    for (run, path) in TRACES {
        let path = root.join(path);
        let input = File::open(&path).with_context(|| format!("open trace {}", path.display()))?;
        let events =
            Timeline::read(input).with_context(|| format!("parse trace {}", path.display()))?;
        let windows = Windows::from_events(&events);
        let baseline = replay(&config, &events, &windows, Scenario::default())
            .await
            .with_context(|| format!("replay {run}"))?;
        report(run, baseline)?;
        let scenario = Scenario::fitted(run)?;
        if scenario.cold_strength.is_some() || scenario.inlet_temperatures.is_some() {
            let fitted = replay(&config, &events, &windows, scenario.clone())
                .await
                .with_context(|| format!("replay {run} with fitted supply"))?;
            report(&format!("{run} (fitted supply)"), fitted)?;
        }
        let bench_valves = Scenario {
            bench_valves: true,
            ..scenario
        };
        let fitted = replay(&config, &events, &windows, bench_valves.clone())
            .await
            .with_context(|| format!("replay {run} with bench valves"))?;
        report(&format!("{run} (bench valves)"), fitted)?;
        let calibration = replay(
            &config,
            &events,
            &windows,
            Scenario {
                calibration_readout: true,
                ..bench_valves
            },
        )
        .await
        .with_context(|| format!("replay {run} with the calibration readout"))?;
        report(&format!("{run} (calibration readout)"), calibration)?;
    }
    Ok(())
}

fn report(run: &str, errors: ReplayErrors) -> Result<()> {
    let [hot, cold] = errors.flows.map(|flow| flow.stats);
    let [hot_feedback, cold_feedback] = errors.feedback;
    let [hot_display, cold_display] = errors.display;
    let probe = errors.temperature;
    println!(
        "{run}: hot {:.2} L/min (n={}), cold {:.2} L/min (n={}), probe {:.2} C (n={})",
        hot.rms().with_context(|| format!("{run} hot flow"))?,
        hot.count,
        cold.rms().with_context(|| format!("{run} cold flow"))?,
        cold.count,
        probe
            .rms()
            .with_context(|| format!("{run} probe temperature"))?,
        probe.count,
    );
    println!(
        "{run}: hot indicated {:.2} L/min (n={}), cold indicated {:.2} L/min (n={})",
        hot_display
            .rms()
            .with_context(|| format!("{run} hot indicated flow"))?,
        hot_display.count,
        cold_display
            .rms()
            .with_context(|| format!("{run} cold indicated flow"))?,
        cold_display.count,
    );
    println!(
        "{run}: hot feedback {:.1} counts (n={}), cold feedback {:.1} counts (n={})",
        hot_feedback
            .rms()
            .with_context(|| format!("{run} hot feedback"))?,
        hot_feedback.count,
        cold_feedback
            .rms()
            .with_context(|| format!("{run} cold feedback"))?,
        cold_feedback.count,
    );
    for (label, stats) in Windows::LABELS.into_iter().zip(errors.windows) {
        let formatted = |stats: ErrorStats| {
            if stats.count == 0 {
                "no samples".to_owned()
            } else {
                format!(
                    "{:.2} (n={})",
                    (stats.squared / f64::from(stats.count)).sqrt(),
                    stats.count
                )
            }
        };
        let [hot_flow, cold_flow] = stats.flows.map(formatted);
        let [hot_feedback, cold_feedback] = stats.feedback.map(formatted);
        println!(
            "{run}, {label}: probe {} C, flow hot {hot_flow}/cold {cold_flow} L/min, feedback hot {hot_feedback}/cold {cold_feedback} counts",
            formatted(stats.temperature)
        );
    }
    Ok(())
}

#[test]
fn manual_replay_times_each_write_and_observation() -> Result<()> {
    let input = concat!(
        "elapsed_s,event,detail,hot_meter_s,hot_measured_l,cold_meter_s,cold_measured_l,probe_s,probe_temperature_c\n",
        "1.0,step_start,hot=24%; cold=22%; hold=45s,,,,,,\n",
        "1.2,write_acknowledged,cold target=2200 register units,,,,,,\n",
        "1.7,target_resent,hot valve target was unset,,,,,,\n",
        "1.8,,,1.5,0.008,1.6,0.01,1.75,28\n",
        "2.0,step_start,hot=25%; cold=23%; hold=45s,,,,,,\n",
        "2.2,command,hot=2500; cold=2300 register units,,,,,,\n",
        "3.0,closing,,,,,,,\n",
    );
    let events = Timeline::read(input.as_bytes())?;
    let actual: Vec<_> = events
        .into_iter()
        .map(|event| (event.at.as_millis(), event.event))
        .collect();
    assert_eq!(
        actual,
        [
            (1000, Event::Target(Side::Hot, 2400)),
            (1200, Event::Target(Side::Cold, 2200)),
            (1500, Event::Meter(Side::Hot, 0.008, None)),
            (1600, Event::Meter(Side::Cold, 0.01, None)),
            (1700, Event::Target(Side::Hot, 2400)),
            (1750, Event::Temperature(28.0)),
            (2000, Event::Target(Side::Hot, 2500)),
            (2200, Event::Target(Side::Cold, 2300)),
            (3000, Event::Target(Side::Hot, 0)),
            (3000, Event::Target(Side::Cold, 0)),
        ]
    );
    Ok(())
}

#[test]
fn live_replay_uses_the_acknowledged_channels_not_setpoints() -> Result<()> {
    let input = concat!(
        "elapsed_s,event,detail,outlet,command_received_s\n",
        "1.0,command,SetFlow(6.5),shower,0.9\n",
        "1.1,target_written,\"channel=1; demand=ValveDemand { hot_per_mille: 235, cold_per_mille: 176, clean_per_mille: 0 }\",shower,\n",
        "1.2,target_written,\"channel=0; demand=ValveDemand { hot_per_mille: 0, cold_per_mille: 0, clean_per_mille: 200 }\",clean,\n",
        "1.4,target_resent,\"channel=0; demand=ValveDemand { hot_per_mille: 240, cold_per_mille: 176, clean_per_mille: 0 }\",shower,\n",
    );
    let events = Timeline::read(input.as_bytes())?;
    let actual: Vec<_> = events.into_iter().map(|event| event.event).collect();
    assert_eq!(
        actual,
        [
            Event::Target(Side::Cold, 1760),
            Event::Target(Side::Hot, 2400)
        ]
    );
    Ok(())
}

#[test]
fn windows_distinguish_reversals_and_observed_target_loss_from_resends() {
    use Side::Hot;

    let events: Vec<_> = [
        (0, Event::Feedback(Hot, 0, Some(a20::UNSET_TARGET))),
        (1, Event::Target(Hot, 2400)),
        (3, Event::Feedback(Hot, 2000, Some(2400))),
        (4, Event::Target(Hot, 2400)),
        (8, Event::Target(Hot, 1200)),
        (9, Event::Feedback(Hot, 2100, Some(a20::UNSET_TARGET))),
        (10, Event::Feedback(Hot, 0, Some(a20::UNSET_TARGET))),
        (11, Event::Target(Hot, 1200)),
    ]
    .into_iter()
    .map(|(seconds, event)| TimedEvent {
        at: Duration::from_secs(seconds),
        line: 0,
        event,
    })
    .collect();
    let windows = Windows::from_events(&events);
    let range = |start, end| Duration::from_secs(start)..=Duration::from_secs(end);
    assert_eq!(windows.fronts, [range(1, 23), range(8, 30)]);
    assert_eq!(windows.reversals, [range(8, 13)]);
    assert_eq!(windows.target_losses, [range(3, 11)]);
}

#[test]
fn flow_rms_uses_reply_intervals_and_does_not_bridge_a_reset() -> Result<()> {
    let mut flow = FlowError::default();
    for (at, recorded, simulated) in [
        (0, 100.0, 1.0),
        (1, 101.0, 1.5),
        (4, 102.5, 4.5),
        (5, 0.0, 5.0),
        (7, 1.0, 6.0),
    ] {
        if let Some((recorded, simulated)) =
            flow.interval(Duration::from_secs(at), recorded, simulated)?
        {
            flow.stats.add(recorded, simulated)?;
        }
    }
    assert_eq!(flow.stats.count, 3);
    assert!((flow.stats.rms()? - 600.0_f64.sqrt()).abs() < 1e-9);
    Ok(())
}
