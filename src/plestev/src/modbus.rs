use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use futures_util::future::join_all;
use thiserror::Error;
use tokio::{
    sync::Mutex as AsyncMutex,
    time::{Instant, sleep_until, timeout},
};
use tokio_modbus::{
    ExceptionCode,
    client::{Context as ModbusContext, tcp},
    prelude::{Reader, Slave, SlaveContext, Writer},
};

use crate::config::{OutletKind, ServiceConfig};
use crate::controller::{OutletReading, ValveDemand};
use crate::device_io::{
    BranchHandle, CloseBranch, DeviceHandle, MixingHandle, MixingSample, close_and_verify,
    valve_at_rest, valve_reports_closed,
};
use crate::installation::{Installation, Mode};
use crate::meter_progress::MeterProgress;
use plestev_devices::{
    RegisterRange, a20,
    k24::{self, INSTANTANEOUS_FLOW_RANGE, decode_flow_lpm},
    sbwr,
};
#[cfg(test)]
use plestev_sim::Simulator;

pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(1);
const WRITE_QUIET: Duration = Duration::from_millis(200);
const PROBE_SAMPLE_INTERVAL: u64 = 3;
pub(crate) const UNANSWERED_READS: u8 = 2;

/// A Modbus exception answered by a unit; the connection stays usable.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{what} on unit {unit}: Modbus exception {code:?}")]
pub struct DeviceException {
    pub unit: u8,
    pub code: ExceptionCode,
    what: String,
}

/// A request that got no reply in time; the connection is dropped, so the next request
/// reconnects.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("timed out: {what} on unit {unit}")]
pub struct NoReply {
    pub unit: u8,
    what: String,
}

/// Counts consecutive unanswered reads of one device.
#[derive(Default)]
pub(crate) struct Unanswered(u8);

impl Unanswered {
    /// Allows up to two missing replies, leaving the caller in charge of retry timing.
    pub(crate) fn tolerate<T>(&mut self, read: Result<T>) -> Result<Option<T>> {
        match read {
            Ok(reply) => {
                self.0 = 0;
                Ok(Some(reply))
            }
            Err(error) if error.is::<NoReply>() && self.0 < UNANSWERED_READS => {
                self.0 += 1;
                tracing::warn!(
                    error = format_args!("{error:#}"),
                    in_a_row = self.0,
                    "read went unanswered; reading again"
                );
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

/// Tracks targets re-sent after the valve controller restarts.
#[derive(Default)]
pub(crate) struct Resends(u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetOutcome {
    Unchanged,
    Written,
    ResentAfterRestart,
}

impl Resends {
    pub(crate) fn count(&self) -> u32 {
        self.0
    }

    pub(crate) async fn resend(&mut self, bus: &mut Bus, unit: u8, target: u16) -> Result<()> {
        self.0 += 1;
        tracing::warn!(
            unit,
            target,
            resends = self.0,
            "valve lost its target; re-sending it"
        );
        bus.set_valve_target(unit, target).await
    }

    /// Returns whether a write was needed. Feedback within the dead band of an unset
    /// target is sufficient for regulation; a close always needs an explicit zero target.
    pub(crate) async fn reconcile(
        &mut self,
        bus: &mut Bus,
        unit: u8,
        status: a20::Status,
        target: u16,
    ) -> Result<TargetOutcome> {
        if status.target == target {
            return Ok(TargetOutcome::Unchanged);
        }
        if status.target == a20::UNSET_TARGET {
            if target != 0
                && (i32::from(status.feedback) - i32::from(target)).unsigned_abs()
                    <= u32::from(a20::DEAD_BAND)
            {
                return Ok(TargetOutcome::Unchanged);
            }
            self.resend(bus, unit, target).await?;
            Ok(TargetOutcome::ResentAfterRestart)
        } else {
            bus.set_valve_target(unit, target).await?;
            Ok(TargetOutcome::Written)
        }
    }
}

/// One Modbus TCP connection shared by every unit behind an endpoint. Requests run one at a
/// time; transport failures drop the connection so the next request reconnects.
pub struct Bus {
    endpoint: SocketAddr,
    timeout: Duration,
    context: Option<ModbusContext>,
    write_quiet: Duration,
    quiet_until: Option<Instant>,
}

impl Bus {
    pub fn new(endpoint: SocketAddr, timeout: Duration) -> Self {
        Self {
            endpoint,
            timeout,
            context: None,
            write_quiet: WRITE_QUIET,
            quiet_until: None,
        }
    }

    pub(crate) fn new_simulated(endpoint: SocketAddr, timeout: Duration) -> Self {
        let mut bus = Self::new(endpoint, timeout);
        bus.write_quiet = Duration::ZERO;
        bus
    }

    async fn context(&mut self) -> Result<ModbusContext> {
        match self.context.take() {
            Some(context) => Ok(context),
            None => {
                let endpoint = self.endpoint;
                timeout(self.timeout, tcp::connect(endpoint))
                    .await
                    .with_context(|| format!("timed out connecting to Modbus endpoint {endpoint}"))?
                    .with_context(|| format!("connect to Modbus endpoint {endpoint}"))
            }
        }
    }

    async fn transact<T>(
        &mut self,
        unit: u8,
        what: &str,
        quiet_after: Duration,
        request: impl AsyncFnOnce(&mut ModbusContext) -> tokio_modbus::Result<T>,
    ) -> Result<T> {
        if let Some(deadline) = self.quiet_until {
            sleep_until(deadline).await;
            self.quiet_until = None;
        }
        let mut context = self.context().await?;
        context.set_slave(Slave(unit));
        if !quiet_after.is_zero() {
            // A cancelled write can still reach the device.
            self.quiet_until = Some(Instant::now() + self.timeout + quiet_after);
        }
        let response = timeout(self.timeout, request(&mut context)).await;
        if !quiet_after.is_zero() {
            self.quiet_until = Some(Instant::now() + quiet_after);
        }
        let response = match response {
            Err(_) => {
                return Err(NoReply {
                    unit,
                    what: what.to_owned(),
                }
                .into());
            }
            Ok(Err(error)) => {
                return Err(anyhow::Error::new(error).context(format!("{what} on unit {unit}")));
            }
            Ok(Ok(response)) => response,
        };
        match response {
            Ok(value) => {
                self.context = Some(context);
                Ok(value)
            }
            Err(code) => {
                self.context = Some(context);
                Err(DeviceException {
                    unit,
                    code,
                    what: what.to_owned(),
                }
                .into())
            }
        }
    }

    pub async fn read_holding(&mut self, unit: u8, address: u16, count: u16) -> Result<Vec<u16>> {
        let what = format!("read holding registers {address:#06x}+{count}");
        let registers = self
            .transact(unit, &what, Duration::ZERO, async |context| {
                context.read_holding_registers(address, count).await
            })
            .await?;
        self.expect_len(unit, &what, registers, count)
    }

    pub async fn read_input(&mut self, unit: u8, address: u16, count: u16) -> Result<Vec<u16>> {
        let what = format!("read input registers {address:#06x}+{count}");
        let registers = self
            .transact(unit, &what, Duration::ZERO, async |context| {
                context.read_input_registers(address, count).await
            })
            .await?;
        self.expect_len(unit, &what, registers, count)
    }

    fn expect_len(
        &mut self,
        unit: u8,
        what: &str,
        registers: Vec<u16>,
        count: u16,
    ) -> Result<Vec<u16>> {
        if registers.len() != usize::from(count) {
            self.context = None;
            bail!("{what} on unit {unit}: got {} registers", registers.len());
        }
        Ok(registers)
    }

    async fn read_range(&mut self, unit: u8, range: RegisterRange) -> Result<Vec<u16>> {
        self.read_holding(unit, range.address, range.count).await
    }

    pub async fn write_register(&mut self, unit: u8, address: u16, value: u16) -> Result<()> {
        let what = format!("write register {address:#06x}={value}");
        self.transact(unit, &what, Duration::ZERO, async |context| {
            context.write_single_register(address, value).await
        })
        .await
    }

    pub async fn write_registers(&mut self, unit: u8, address: u16, values: &[u16]) -> Result<()> {
        let what = format!("write registers {address:#06x}={values:?}");
        self.transact(unit, &what, self.write_quiet, async |context| {
            context.write_multiple_registers(address, values).await
        })
        .await
    }

    pub async fn read_flow_lpm(&mut self, unit: u8) -> Result<f64> {
        let registers = self.read_range(unit, INSTANTANEOUS_FLOW_RANGE).await?;
        decode_flow_lpm(&registers).with_context(|| format!("decode the flow of K24 unit {unit}"))
    }

    pub async fn read_flowmeter(&mut self, unit: u8) -> Result<k24::Snapshot> {
        Ok(self.read_flowmeter_timed(unit).await?.0)
    }

    /// Timestamp the reply carrying the measured volume, not the later flow read.
    pub(crate) async fn read_flowmeter_timed(
        &mut self,
        unit: u8,
    ) -> Result<(k24::Snapshot, Instant)> {
        let info = self.read_range(unit, k24::INFO_RANGE).await?;
        let received = Instant::now();
        let flow = self.read_range(unit, INSTANTANEOUS_FLOW_RANGE).await?;
        let snapshot = k24::Snapshot::decode(&info, &flow)
            .with_context(|| format!("decode the registers of K24 unit {unit}"))?;
        Ok((snapshot, received))
    }

    pub async fn read_probe_temperature(&mut self, unit: u8) -> Result<f64> {
        Ok(self.read_probe_snapshot(unit).await?.temperature_c)
    }

    pub async fn read_probe_snapshot(&mut self, unit: u8) -> Result<sbwr::Snapshot> {
        let registers = self.read_range(unit, sbwr::REGISTERS).await?;
        sbwr::Snapshot::decode(&registers).with_context(|| format!("decode SBWR probe unit {unit}"))
    }

    pub async fn read_valve(&mut self, unit: u8) -> Result<a20::Status> {
        let registers = self.read_range(unit, a20::STATUS_RANGE).await?;
        a20::Status::decode(&registers).context("decode A20-485 status")
    }

    /// Communication-loss delay (seconds) and the target applied when it expires.
    pub async fn read_valve_loss(&mut self, unit: u8) -> Result<(u16, u16)> {
        let registers = self.read_range(unit, a20::LOSS_RANGE).await?;
        Ok((registers[0], registers[1]))
    }

    /// Uses function 16: A20-485 valves do not answer function 6.
    pub async fn set_valve_target(&mut self, unit: u8, target: u16) -> Result<()> {
        self.write_registers(unit, a20::POSITION_SETTING, &[target])
            .await
    }
}

enum ChannelLayout {
    Mixing {
        outlet: MixingHandle,
        hot_resends: Arc<AsyncMutex<Resends>>,
        cold_resends: Arc<AsyncMutex<Resends>>,
    },
    Clean {
        valve: DeviceHandle,
        meter: Option<DeviceHandle>,
        resends: Arc<AsyncMutex<Resends>>,
    },
}

struct OutletLayout {
    id: String,
    channels: ChannelLayout,
}

#[derive(Debug, Error)]
#[error("read outlet {outlet}: {source:#}")]
pub struct ReadError {
    outlet: String,
    #[source]
    source: anyhow::Error,
}

#[derive(Clone, Copy, Debug)]
pub struct OutletSample {
    pub reading: OutletReading,
    pub valves: ValveFeedback,
    pub meters: MeterFeedback,
    pub probe: Option<(sbwr::Snapshot, Instant)>,
}

impl OutletSample {
    pub(crate) fn valve_feedback_fresh(&self, last_write_at: [Option<Instant>; 2]) -> [bool; 2] {
        self.valves.feedback_fresh(last_write_at)
    }
}

impl ValveFeedback {
    pub(crate) fn feedback_fresh(self, last_write_at: [Option<Instant>; 2]) -> [bool; 2] {
        match self {
            Self::Mixing { received_at, .. } => std::array::from_fn(|index| {
                last_write_at[index].is_none_or(|write_at| received_at[index] >= write_at)
            }),
            Self::Clean { received_at, .. } => [
                last_write_at[0].is_none_or(|write_at| received_at >= write_at),
                true,
            ],
        }
    }
}

pub enum SampleUpdate {
    ValveFeedback {
        index: usize,
        feedback: ValveFeedback,
    },
    Samples(Vec<Result<OutletSample, ReadError>>),
}

impl From<MixingSample> for OutletSample {
    fn from(sample: MixingSample) -> Self {
        let MixingSample {
            hot_valve,
            cold_valve,
            hot_meter: hot,
            cold_meter: cold,
            probe,
            received_at:
                [
                    hot_valve_at,
                    cold_valve_at,
                    hot_received_at,
                    cold_received_at,
                ],
        } = sample;
        let valves = ValveFeedback::Mixing {
            hot: hot_valve,
            cold: cold_valve,
            received_at: [hot_valve_at, cold_valve_at],
        };
        Self {
            reading: OutletReading {
                hot_flow_lpm: hot.flow_lpm,
                cold_flow_lpm: cold.flow_lpm,
                mixed_temperature_c: probe.map(|(probe, _)| probe.temperature_c),
                clean_flow_lpm: None,
                hot_measured_liters: Some(hot.measured_liters),
                cold_measured_liters: Some(cold.measured_liters),
                valves_at_rest: valves.all_closed(),
            },
            valves,
            meters: MeterFeedback::Mixing {
                hot: TimedMeterReading {
                    snapshot: hot,
                    received_at: hot_received_at,
                },
                cold: TimedMeterReading {
                    snapshot: cold,
                    received_at: cold_received_at,
                },
            },
            probe,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ValveFeedback {
    Clean {
        valve: a20::Status,
        received_at: Instant,
    },
    Mixing {
        hot: a20::Status,
        cold: a20::Status,
        received_at: [Instant; 2],
    },
}

impl ValveFeedback {
    pub(crate) fn all_closed(self) -> bool {
        self.statuses().all(valve_reports_closed)
    }

    /// Whether each valve holds its rest target, per mille by channel (hot or clean, cold).
    pub(crate) fn at_rest(self, targets: [u16; 2]) -> bool {
        self.statuses()
            .zip(targets)
            .all(|(status, target)| valve_at_rest(status, target))
    }

    pub(crate) fn statuses(self) -> impl Iterator<Item = a20::Status> {
        match self {
            Self::Clean { valve, .. } => [Some(valve), None],
            Self::Mixing { hot, cold, .. } => [Some(hot), Some(cold)],
        }
        .into_iter()
        .flatten()
    }

    pub(crate) fn merge_fresh(self, newer: Self, fresh: [bool; 2]) -> Self {
        match (self, newer) {
            (
                Self::Mixing {
                    hot: old_hot,
                    cold: old_cold,
                    received_at: old_at,
                },
                Self::Mixing {
                    hot: new_hot,
                    cold: new_cold,
                    received_at: new_at,
                },
            ) => Self::Mixing {
                hot: if fresh[0] { new_hot } else { old_hot },
                cold: if fresh[1] { new_cold } else { old_cold },
                received_at: std::array::from_fn(|index| {
                    if fresh[index] {
                        new_at[index]
                    } else {
                        old_at[index]
                    }
                }),
            },
            (
                Self::Clean {
                    valve: old_valve,
                    received_at: old_at,
                },
                Self::Clean {
                    valve: new_valve,
                    received_at: new_at,
                },
            ) => Self::Clean {
                valve: if fresh[0] { new_valve } else { old_valve },
                received_at: if fresh[0] { new_at } else { old_at },
            },
            _ => unreachable!("outlet feedback layouts match"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TimedMeterReading {
    pub snapshot: k24::Snapshot,
    pub received_at: Instant,
}

#[derive(Clone, Copy, Debug)]
pub enum MeterFeedback {
    Clean {
        meter: TimedMeterReading,
    },
    Mixing {
        hot: TimedMeterReading,
        cold: TimedMeterReading,
    },
}

#[derive(Clone)]
pub struct ModbusReader {
    installation: Arc<Installation>,
    outlets: Arc<Vec<OutletLayout>>,
    probe_cache: Arc<Vec<AsyncMutex<CachedProbeSample>>>,
    sample_count: Arc<AtomicU64>,
}

type CachedProbeSample = Option<(sbwr::Snapshot, Instant)>;

#[derive(Clone)]
struct ModbusWriter {
    installation: Arc<Installation>,
    outlets: Arc<Vec<OutletLayout>>,
}

pub struct ModbusAdapter {
    reader: ModbusReader,
    writer: ModbusWriter,
}

impl ModbusAdapter {
    /// Connects to the configured installation in the selected mode.
    pub async fn connect(config: &ServiceConfig, mode: Mode) -> Result<Self> {
        Self::new(Installation::open(config.clone(), mode).await?)
    }

    pub(crate) fn new(installation: Installation) -> Result<Self> {
        let installation = Arc::new(installation);
        let config = installation.config();
        let mut outlets = Vec::with_capacity(config.outlets.len());
        for outlet in &config.outlets {
            let layout = match &outlet.kind {
                OutletKind::Mixing {
                    hot, cold, probe, ..
                } => ChannelLayout::Mixing {
                    outlet: MixingHandle::new(&installation, hot, cold, probe)?,
                    hot_resends: Arc::new(AsyncMutex::new(Resends::default())),
                    cold_resends: Arc::new(AsyncMutex::new(Resends::default())),
                },
                OutletKind::Clean { branch } => {
                    let branch = BranchHandle::new(&installation, branch)?;
                    ChannelLayout::Clean {
                        valve: branch.valve(),
                        meter: branch.meter(),
                        resends: Arc::new(AsyncMutex::new(Resends::default())),
                    }
                }
            };
            outlets.push(OutletLayout {
                id: outlet.id.clone(),
                channels: layout,
            });
        }
        let outlets = Arc::new(outlets);
        let reader = ModbusReader {
            installation: Arc::clone(&installation),
            probe_cache: Arc::new((0..outlets.len()).map(|_| AsyncMutex::new(None)).collect()),
            sample_count: Arc::new(AtomicU64::new(0)),
            outlets: Arc::clone(&outlets),
        };
        let writer = ModbusWriter {
            installation,
            outlets,
        };
        Ok(Self { reader, writer })
    }

    pub fn reader(&self) -> ModbusReader {
        self.reader.clone()
    }

    #[cfg(test)]
    pub(crate) fn simulator(&self) -> Option<&Simulator> {
        self.reader.installation.simulator()
    }

    pub async fn read_all(&self) -> Vec<Result<OutletSample, ReadError>> {
        self.reader.read_all().await
    }

    pub async fn write_valves(&self, index: usize, demand: ValveDemand) -> Result<()> {
        self.writer.write_valves(index, demand).await
    }

    pub(crate) async fn close_outlet(
        &self,
        index: usize,
        progress: &[MeterProgress; 2],
        limit: Duration,
    ) -> Result<()> {
        self.writer.close_outlet(index, progress, limit).await
    }

    pub async fn apply_valves(
        &self,
        index: usize,
        demand: ValveDemand,
        sample: Option<&OutletSample>,
    ) -> Result<Vec<TargetOutcome>> {
        self.writer
            .apply_valves(index, demand, sample.map(|sample| sample.valves), [true; 2])
            .await
    }

    pub(crate) async fn apply_valves_with_freshness(
        &self,
        index: usize,
        demand: ValveDemand,
        sample: Option<&OutletSample>,
        feedback_fresh: [bool; 2],
    ) -> Result<Vec<TargetOutcome>> {
        self.writer
            .apply_valves(
                index,
                demand,
                sample.map(|sample| sample.valves),
                feedback_fresh,
            )
            .await
    }

    pub(crate) async fn apply_valve_feedback(
        &self,
        index: usize,
        demand: ValveDemand,
        feedback: ValveFeedback,
        feedback_fresh: [bool; 2],
    ) -> Result<Vec<TargetOutcome>> {
        self.writer
            .apply_valves(index, demand, Some(feedback), feedback_fresh)
            .await
    }
}

impl ModbusReader {
    pub(crate) async fn read_all(&self) -> Vec<Result<OutletSample, ReadError>> {
        self.read_all_inner(None).await
    }

    pub(crate) async fn read_all_with_updates(
        &self,
        updates: tokio::sync::mpsc::Sender<SampleUpdate>,
    ) -> Vec<Result<OutletSample, ReadError>> {
        self.read_all_inner(Some(updates)).await
    }

    async fn read_all_inner(
        &self,
        updates: Option<tokio::sync::mpsc::Sender<SampleUpdate>>,
    ) -> Vec<Result<OutletSample, ReadError>> {
        let installation = &self.installation;
        let read_probe = self
            .sample_count
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(PROBE_SAMPLE_INTERVAL);
        join_all(self.outlets.iter().enumerate().map(|(index, outlet)| {
            let updates = updates.clone();
            async move {
                let result: Result<OutletSample> = async {
                    match &outlet.channels {
                        ChannelLayout::Mixing { outlet, .. } => {
                            let mut sample: OutletSample = outlet
                                .sample(
                                    installation,
                                    false,
                                    read_probe,
                                    updates.as_ref().map(|sender| (index, sender.clone())),
                                )
                                .await?
                                .into();
                            let mut cache = self.probe_cache[index].lock().await;
                            if let Some(probe) = sample.probe {
                                *cache = Some(probe);
                            }
                            let (probe, received_at) = cache
                                .as_ref()
                                .copied()
                                .context("probe sample cache is empty")?;
                            sample.probe = Some((probe, received_at));
                            sample.reading.mixed_temperature_c = Some(probe.temperature_c);
                            Ok(sample)
                        }
                        ChannelLayout::Clean { valve, meter, .. } => {
                            let valve_status = valve.read_valve(installation).await?;
                            let valve_received_at = Instant::now();
                            let valves = ValveFeedback::Clean {
                                valve: valve_status,
                                received_at: valve_received_at,
                            };
                            if let Some(sender) = &updates {
                                sender
                                    .send(SampleUpdate::ValveFeedback {
                                        index,
                                        feedback: valves,
                                    })
                                    .await
                                    .context("publish early valve feedback")?;
                            }
                            let meter = meter
                                .as_ref()
                                .context("branch has no configured flowmeter")?;
                            let (meter, received_at) = meter.read_meter(installation).await?;
                            Ok(OutletSample {
                                reading: OutletReading {
                                    hot_flow_lpm: 0.0,
                                    cold_flow_lpm: 0.0,
                                    mixed_temperature_c: None,
                                    clean_flow_lpm: Some(meter.flow_lpm),
                                    hot_measured_liters: None,
                                    cold_measured_liters: None,
                                    valves_at_rest: valves.all_closed(),
                                },
                                valves,
                                meters: MeterFeedback::Clean {
                                    meter: TimedMeterReading {
                                        snapshot: meter,
                                        received_at,
                                    },
                                },
                                probe: None,
                            })
                        }
                    }
                }
                .await;
                result.map_err(|source| ReadError {
                    outlet: outlet.id.clone(),
                    source,
                })
            }
        }))
        .await
    }
}

impl ModbusWriter {
    async fn write_valves(&self, index: usize, demand: ValveDemand) -> Result<()> {
        let layout = self
            .outlets
            .get(index)
            .context("outlet index is out of range")?;
        match &layout.channels {
            ChannelLayout::Clean { valve, .. } => {
                let position = a20::encode_per_mille(demand.clean_per_mille)
                    .context("clean-water valve demand exceeds 1000 per mille")?;
                valve.set_target(&self.installation, position).await
            }
            ChannelLayout::Mixing { outlet, .. } => {
                let hot = a20::encode_per_mille(demand.hot_per_mille)
                    .context("hot valve demand exceeds 1000 per mille")?;
                let cold = a20::encode_per_mille(demand.cold_per_mille)
                    .context("cold valve demand exceeds 1000 per mille")?;
                let hot_result = outlet.hot.valve().set_target(&self.installation, hot).await;
                if hot_result.is_err() && (hot != 0 || cold != 0) {
                    return hot_result;
                }
                let cold_result = outlet
                    .cold
                    .valve()
                    .set_target(&self.installation, cold)
                    .await;
                match (hot_result, cold_result) {
                    (Err(hot), Err(cold)) => {
                        Err(hot.context(format!("both valve writes failed; cold: {cold:#}")))
                    }
                    (hot, cold) => hot.and(cold),
                }
            }
        }
    }

    async fn close_outlet(
        &self,
        index: usize,
        progress: &[MeterProgress; 2],
        limit: Duration,
    ) -> Result<()> {
        let layout = self
            .outlets
            .get(index)
            .context("outlet index is out of range")?;
        let branch = |valve, meter, last_proven| CloseBranch {
            valve,
            meter,
            last_proven,
        };
        match &layout.channels {
            ChannelLayout::Clean { valve, meter, .. } => {
                close_and_verify(
                    &self.installation,
                    [branch(*valve, *meter, progress[0].last_proven())],
                    limit,
                )
                .await
            }
            ChannelLayout::Mixing { outlet, .. } => {
                close_and_verify(
                    &self.installation,
                    [
                        branch(
                            outlet.hot.valve(),
                            outlet.hot.meter(),
                            progress[0].last_proven(),
                        ),
                        branch(
                            outlet.cold.valve(),
                            outlet.cold.meter(),
                            progress[1].last_proven(),
                        ),
                    ],
                    limit,
                )
                .await
            }
        }
    }

    async fn apply_valves(
        &self,
        index: usize,
        demand: ValveDemand,
        feedback: Option<ValveFeedback>,
        feedback_fresh: [bool; 2],
    ) -> Result<Vec<TargetOutcome>> {
        let channels = &self
            .outlets
            .get(index)
            .context("outlet index is out of range")?
            .channels;
        let Some(feedback) = feedback else {
            self.write_valves(index, demand).await?;
            let count = match channels {
                ChannelLayout::Clean { .. } => 1,
                ChannelLayout::Mixing { .. } => 2,
            };
            return Ok(vec![TargetOutcome::Written; count]);
        };

        let layout = self
            .outlets
            .get(index)
            .context("outlet index is out of range")?;
        match (&layout.channels, feedback) {
            (
                ChannelLayout::Clean { valve, resends, .. },
                ValveFeedback::Clean { valve: status, .. },
            ) => {
                if !feedback_fresh[0] {
                    return Ok(vec![TargetOutcome::Unchanged]);
                }
                let target = a20::encode_per_mille(demand.clean_per_mille)
                    .context("clean-water valve demand exceeds 1000 per mille")?;
                let mut resends = resends.lock().await;
                Ok(vec![
                    valve
                        .reconcile_target(&self.installation, status, target, &mut resends)
                        .await?,
                ])
            }
            (
                ChannelLayout::Mixing {
                    outlet,
                    hot_resends,
                    cold_resends,
                },
                ValveFeedback::Mixing {
                    hot: hot_status,
                    cold: cold_status,
                    ..
                },
            ) => {
                let hot_target = a20::encode_per_mille(demand.hot_per_mille)
                    .context("hot valve demand exceeds 1000 per mille")?;
                let cold_target = a20::encode_per_mille(demand.cold_per_mille)
                    .context("cold valve demand exceeds 1000 per mille")?;
                let hot = if feedback_fresh[0] {
                    let mut resends = hot_resends.lock().await;
                    outlet
                        .hot
                        .valve()
                        .reconcile_target(&self.installation, hot_status, hot_target, &mut resends)
                        .await
                        .context("reconcile hot valve target")?
                } else {
                    TargetOutcome::Unchanged
                };
                let cold = if feedback_fresh[1] {
                    let mut resends = cold_resends.lock().await;
                    outlet
                        .cold
                        .valve()
                        .reconcile_target(
                            &self.installation,
                            cold_status,
                            cold_target,
                            &mut resends,
                        )
                        .await
                        .context("reconcile cold valve target")?
                } else {
                    TargetOutcome::Unchanged
                };
                Ok(vec![hot, cold])
            }
            _ => bail!("outlet sample valve layout does not match the configured outlet"),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{
        FlowmeterInventory, OutletConfig, OutletKind, PhysicalBranch, ValveInventory,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
    };

    use super::*;
    use plestev_sim::{BenchBus, ReadLoss, Simulator};

    #[tokio::test]
    async fn seeded_gateway_loss_times_out_and_next_read_reconnects() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&path).unwrap();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        simulator
            .use_bench_bus(
                "waveshare",
                BenchBus::SplitValves,
                Some(ReadLoss::Independent(std::num::NonZeroU32::MIN)),
                42,
            )
            .unwrap();
        let mut bus = Bus::new_simulated(simulator.address("waveshare").unwrap(), IO_TIMEOUT);

        bus.set_valve_target(70, 2400).await.unwrap();
        let error = bus.read_valve(70).await.unwrap_err();
        assert_eq!(error.downcast_ref::<NoReply>().unwrap().unit, 70);
        assert!(bus.context.is_none());

        simulator
            .use_bench_bus("waveshare", BenchBus::SplitValves, None, 42)
            .unwrap();
        let requested_at = Instant::now();
        assert_eq!(bus.read_valve(70).await.unwrap().target, 2400);
        assert!(requested_at.elapsed() >= Duration::from_millis(200));
    }

    #[tokio::test]
    async fn another_unit_waits_after_a_multiple_register_write() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&path).unwrap();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let mut bus = Bus::new(simulator.address("waveshare").unwrap(), IO_TIMEOUT);

        bus.set_valve_target(70, 0).await.unwrap();
        let acknowledged_at = Instant::now();
        bus.read_valve(71).await.unwrap();
        assert!(acknowledged_at.elapsed() >= Duration::from_millis(200));
    }

    #[tokio::test]
    async fn reconcile_writes_changed_targets_and_ignores_unset_within_dead_band() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&path).unwrap();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let mut bus = Bus::new(simulator.address("waveshare").unwrap(), IO_TIMEOUT);
        let mut resends = Resends::default();
        let unset = bus.read_valve(70).await.unwrap();
        assert_eq!((unset.target, unset.feedback), (a20::UNSET_TARGET, 0));

        assert_eq!(
            resends.reconcile(&mut bus, 70, unset, 110).await.unwrap(),
            TargetOutcome::Unchanged
        );
        assert_eq!(bus.read_valve(70).await.unwrap().target, a20::UNSET_TARGET);
        assert_eq!(
            resends.reconcile(&mut bus, 70, unset, 5000).await.unwrap(),
            TargetOutcome::ResentAfterRestart
        );
        let set = bus.read_valve(70).await.unwrap();
        assert_eq!(set.target, 5000);
        assert_eq!(resends.count(), 1);

        assert_eq!(
            resends.reconcile(&mut bus, 70, set, 5000).await.unwrap(),
            TargetOutcome::Unchanged
        );
        assert_eq!(
            resends.reconcile(&mut bus, 70, set, 0).await.unwrap(),
            TargetOutcome::Written
        );
        assert_eq!(bus.read_valve(70).await.unwrap().target, 0);
        assert_eq!(resends.count(), 1);
    }

    #[tokio::test]
    async fn cancelling_a_read_discards_its_connection_before_the_next_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let (request_seen, seen) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (mut abandoned, _) = listener.accept().await.unwrap();
            let mut first_request = [0; 12];
            abandoned.read_exact(&mut first_request).await.unwrap();
            request_seen.send(()).unwrap();

            let (mut reconnected, _) = listener.accept().await.unwrap();
            let mut second_request = [0; 12];
            reconnected.read_exact(&mut second_request).await.unwrap();
            assert_eq!(second_request[6..8], [50, 3]);

            let mut response = [0; 11];
            response[..2].copy_from_slice(&second_request[..2]);
            response[5] = 5;
            response[6..11].copy_from_slice(&[50, 3, 2, 0x12, 0x34]);
            reconnected.write_all(&response).await.unwrap();
        });

        let mut bus = Bus::new(endpoint, Duration::from_secs(5));
        {
            let request = bus.read_holding(50, 0, 1);
            tokio::pin!(request);
            tokio::select! {
                result = &mut request => panic!("read unexpectedly completed: {result:?}"),
                result = seen => result.unwrap(),
            }
        }

        assert_eq!(bus.read_holding(50, 0, 1).await.unwrap(), [0x1234]);
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn adapter_uses_configured_gateway_units_and_probe() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&path).unwrap();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let adapter = ModbusAdapter::new(
            Installation::with_simulator(config, simulator, IO_TIMEOUT)
                .await
                .unwrap(),
        )
        .unwrap();
        let readings = adapter.read_all().await;
        assert_eq!(readings.len(), 1);
        let sample = readings[0].as_ref().unwrap();
        assert!(matches!(sample.valves, ValveFeedback::Mixing { .. }));
        let reading = sample.reading;
        assert_eq!(reading.mixed_temperature_c, Some(22.9));
        assert_eq!(reading.total_flow_lpm(), 0.0);
        adapter
            .write_valves(
                0,
                ValveDemand {
                    hot_per_mille: 500,
                    cold_per_mille: 250,
                    ..ValveDemand::default()
                },
            )
            .await
            .unwrap();
        for _ in 0..80 {
            crate::advance_test_time(Duration::from_millis(50)).await;
        }
        let mut valve_bus = Bus::new_simulated(
            adapter.simulator().unwrap().address("waveshare").unwrap(),
            IO_TIMEOUT,
        );
        assert!(valve_bus.read_valve(70).await.unwrap().feedback > 0);
        assert!(valve_bus.read_valve(71).await.unwrap().feedback > 0);
        let flows = adapter.read_all().await;
        let flows = flows[0].as_ref().unwrap().reading;
        assert!(flows.hot_flow_lpm > 0.0, "{flows:?}");
        assert!(flows.cold_flow_lpm > 0.0, "{flows:?}");
        let mut bus = Bus::new_simulated(
            adapter.simulator().unwrap().address("waveshare").unwrap(),
            IO_TIMEOUT,
        );
        assert_eq!(bus.read_valve(70).await.unwrap().target, 5000);
        assert_eq!(bus.read_valve(71).await.unwrap().target, 2500);
    }

    #[tokio::test]
    async fn apply_uses_sampled_targets_and_forces_zero_from_an_unset_target() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&path).unwrap();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let adapter = ModbusAdapter::new(
            Installation::with_simulator(config, simulator, IO_TIMEOUT)
                .await
                .unwrap(),
        )
        .unwrap();
        let demand = ValveDemand {
            hot_per_mille: 500,
            cold_per_mille: 250,
            ..ValveDemand::default()
        };
        let initial = adapter.read_all().await;
        let initial = initial[0].as_ref().unwrap();
        assert!(matches!(
            initial.valves,
            ValveFeedback::Mixing {
                hot: a20::Status {
                    target: a20::UNSET_TARGET,
                    ..
                },
                cold: a20::Status {
                    target: a20::UNSET_TARGET,
                    ..
                },
                ..
            }
        ));
        let cold_only = ValveDemand {
            cold_per_mille: demand.cold_per_mille,
            ..ValveDemand::default()
        };
        assert_eq!(
            adapter
                .apply_valves(0, cold_only, Some(initial))
                .await
                .unwrap(),
            [
                TargetOutcome::ResentAfterRestart,
                TargetOutcome::ResentAfterRestart
            ]
        );
        let cold_only = adapter.read_all().await;
        let cold_only = cold_only[0].as_ref().unwrap();
        assert!(!cold_only.reading.valves_at_rest);
        assert_eq!(
            adapter
                .apply_valves(0, ValveDemand::default(), Some(cold_only))
                .await
                .unwrap(),
            [TargetOutcome::Unchanged, TargetOutcome::Written]
        );

        let closed = adapter.read_all().await;
        assert!(closed[0].as_ref().unwrap().reading.valves_at_rest);
        assert!(matches!(
            closed[0].as_ref().unwrap().valves,
            ValveFeedback::Mixing {
                hot: a20::Status { target: 0, .. },
                cold: a20::Status { target: 0, .. },
                ..
            }
        ));
        assert_eq!(
            adapter
                .apply_valves(0, ValveDemand::default(), closed[0].as_ref().ok())
                .await
                .unwrap(),
            [TargetOutcome::Unchanged, TargetOutcome::Unchanged]
        );
        assert_eq!(
            adapter
                .apply_valves(0, demand, closed[0].as_ref().ok())
                .await
                .unwrap(),
            [TargetOutcome::Written, TargetOutcome::Written]
        );
        let set = adapter.read_all().await;
        assert_eq!(
            adapter
                .apply_valves(0, demand, set[0].as_ref().ok())
                .await
                .unwrap(),
            [TargetOutcome::Unchanged, TargetOutcome::Unchanged]
        );
    }

    #[tokio::test]
    async fn stale_valve_feedback_does_not_reconcile_that_valve() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&path).unwrap();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let adapter = ModbusAdapter::new(
            Installation::with_simulator(config, simulator, IO_TIMEOUT)
                .await
                .unwrap(),
        )
        .unwrap();
        let sample = adapter.read_all().await;
        let sample = sample[0].as_ref().unwrap();
        let feedback_fresh =
            sample.valve_feedback_fresh([Some(Instant::now() + Duration::from_secs(1)), None]);
        assert_eq!(feedback_fresh, [false, true]);
        let demand = ValveDemand {
            hot_per_mille: 500,
            cold_per_mille: 250,
            ..ValveDemand::default()
        };

        assert_eq!(
            adapter
                .apply_valves_with_freshness(0, demand, Some(sample), feedback_fresh)
                .await
                .unwrap(),
            [TargetOutcome::Unchanged, TargetOutcome::ResentAfterRestart]
        );
        let updated = adapter.read_all().await;
        let ValveFeedback::Mixing { hot, cold, .. } = updated[0].as_ref().unwrap().valves else {
            panic!("expected mixing feedback");
        };
        assert_eq!(hot.target, a20::UNSET_TARGET);
        assert_eq!(
            cold.target,
            a20::encode_per_mille(demand.cold_per_mille).unwrap()
        );
    }

    #[tokio::test]
    async fn reader_reuses_probe_data_for_two_samples_then_refreshes_it() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&path).unwrap();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let adapter = ModbusAdapter::new(
            Installation::with_simulator(config, simulator, IO_TIMEOUT)
                .await
                .unwrap(),
        )
        .unwrap();

        let mut probe_times = Vec::new();
        for _ in 0..4 {
            let samples = adapter.read_all().await;
            probe_times.push(samples[0].as_ref().unwrap().probe.unwrap().1);
        }
        assert_eq!(probe_times[0], probe_times[1]);
        assert_eq!(probe_times[1], probe_times[2]);
        assert!(probe_times[3] > probe_times[2]);
    }

    #[tokio::test]
    async fn meter_read_failure_is_isolated_to_its_outlet() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let mut config = ServiceConfig::load(&path).unwrap();
        config.valves.push(ValveInventory {
            id: "valve-72".to_owned(),
            gateway: "waveshare".to_owned(),
            unit: 72,
            nominal_diameter_mm: 15,
            v_port_angle_degrees: 30,
            curve: None,
            parking: false,
            installed: None,
            flow_model: plestev_devices::curve::ValveFlowModel::Linear,
        });
        config.flowmeters.push(FlowmeterInventory {
            id: "flowmeter-52".to_owned(),
            gateway: "dr134".to_owned(),
            unit: 52,
        });
        config.branches.push(PhysicalBranch {
            id: "tap-cold".to_owned(),
            valve: "valve-72".to_owned(),
            flowmeter: Some("flowmeter-52".to_owned()),
            calibration_limits: Default::default(),
        });
        config.outlets.push(OutletConfig {
            id: "tap".to_owned(),
            name: "Tap".to_owned(),
            min_flow_lpm: 1.0,
            default_flow_lpm: 3.0,
            max_flow_lpm: 8.0,
            max_run_seconds: 900,
            kind: OutletKind::Clean {
                branch: "tap-cold".to_owned(),
            },
            flow_models: [
                plestev_devices::curve::ValveFlowModel::Linear,
                plestev_devices::curve::ValveFlowModel::Linear,
            ],
        });
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        simulator
            .leave_flowmeter_reads_unanswered("dr134", 50, 1)
            .unwrap();

        let adapter = ModbusAdapter::new(
            Installation::with_simulator(config, simulator, IO_TIMEOUT)
                .await
                .unwrap(),
        )
        .unwrap();
        let samples = adapter.read_all().await;
        assert!(samples[0].is_err());
        assert!(samples[1].is_ok());
    }

    #[tokio::test]
    async fn nonconfigured_device_units_are_not_addressable() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&path).unwrap();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let mut bus = Bus::new(simulator.address("waveshare").unwrap(), IO_TIMEOUT);
        let missing = bus.read_valve(129).await.unwrap_err();
        assert_eq!(
            missing.downcast_ref::<DeviceException>().unwrap().code,
            ExceptionCode::GatewayTargetDevice
        );
    }

    #[tokio::test]
    async fn bus_decodes_devices_and_reports_exceptions_as_typed_errors() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml");
        let config = ServiceConfig::load(&path).unwrap();
        let simulator = Simulator::start(config.simulated_installation().unwrap())
            .await
            .unwrap();
        let mut bus = Bus::new(simulator.address("waveshare").unwrap(), IO_TIMEOUT);
        let error = bus.set_valve_target(70, 10_001).await.unwrap_err();
        let exception = error.downcast_ref::<DeviceException>().unwrap();
        assert_eq!(
            (exception.unit, exception.code),
            (70, ExceptionCode::IllegalDataValue)
        );
        assert!(bus.context.is_some(), "an exception must not drop the link");

        bus.set_valve_target(70, 2500).await.unwrap();
        let status = bus.read_valve(70).await.unwrap();
        assert_eq!((status.address, status.target, status.error), (70, 2500, 0));
        assert_eq!(bus.read_valve_loss(70).await.unwrap(), (0, 0));
        let mut meter_bus = Bus::new(simulator.address("dr134").unwrap(), IO_TIMEOUT);
        let meter = meter_bus.read_flowmeter(50).await.unwrap();
        assert_eq!((meter.address, meter.baud_rate), (50, 9600));
        let missing = bus.read_valve(200).await.unwrap_err();
        assert_eq!(
            missing.downcast_ref::<DeviceException>().unwrap().code,
            ExceptionCode::GatewayTargetDevice
        );
    }
}
