use std::{fs::File, io::Write, path::Path};

use anyhow::{Context, Result};
use plestev_devices::{a20, k24};
use tokio::time::Instant;

use crate::{
    device_io::MixingSample,
    modbus::{SampleChannels, TargetOutcome},
};

const HEADER: &str = concat!(
    "elapsed_s,event,step,hot_target,hot_feedback,hot_error,hot_valve_s,",
    "cold_target,cold_feedback,cold_error,cold_valve_s,",
    "hot_flow_lpm,hot_total_l,hot_measured_l,hot_clock,hot_meter_s,",
    "cold_flow_lpm,cold_total_l,cold_measured_l,cold_clock,cold_meter_s,",
    "probe_temperature_c,probe_r7,probe_r9,probe_s,probe_changed_registers,detail,",
    "outlet,clean_target,clean_feedback,clean_error,clean_flow_lpm,clean_total_l,",
    "clean_measured_l,clean_clock,clean_meter_s,command_received_s"
);

pub struct Trace<W = File> {
    writer: W,
    started: Instant,
}

#[derive(Clone, Copy)]
pub enum Event {
    Settings,
    PreflightPassed,
    PreflightFailed,
    StepStart,
    CommandReceived,
    Command,
    CommandRejected,
    CommandSuperseded,
    TargetWritten,
    TargetResent,
    ProbeRegisterChange,
    ClosingEdgeCandidate,
    ParkLeak,
    ParkReleased,
    ParkHeld,
    ReadFailed,
    Abort,
    Trip,
    StopEvidence,
    Closing,
    ClosedVerified,
    FlowUnverified,
    ClosureUnverified,
}

impl Event {
    pub(crate) fn for_target(outcome: TargetOutcome) -> Option<Self> {
        match outcome {
            TargetOutcome::Unchanged => None,
            TargetOutcome::Written => Some(Self::TargetWritten),
            TargetOutcome::ResentAfterRestart => Some(Self::TargetResent),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::PreflightPassed => "preflight_passed",
            Self::PreflightFailed => "preflight_failed",
            Self::StepStart => "step_start",
            Self::CommandReceived => "command_received",
            Self::Command => "command",
            Self::CommandRejected => "command_rejected",
            Self::CommandSuperseded => "command_superseded",
            Self::TargetWritten => "target_written",
            Self::TargetResent => "target_resent",
            Self::ProbeRegisterChange => "probe_register_change",
            Self::ClosingEdgeCandidate => "closing_edge_candidate",
            Self::ParkLeak => "park_leak",
            Self::ParkReleased => "park_released",
            Self::ParkHeld => "park_held",
            Self::ReadFailed => "read_failed",
            Self::Abort => "abort",
            Self::Trip => "trip",
            Self::StopEvidence => "stop_evidence",
            Self::Closing => "closing",
            Self::ClosedVerified => "closed_verified",
            Self::FlowUnverified => "flow_unverified",
            Self::ClosureUnverified => "closure_unverified",
        }
    }
}

impl Trace {
    pub fn create(path: &Path) -> Result<Self> {
        let file =
            File::create_new(path).with_context(|| format!("create trace {}", path.display()))?;
        Self::new(file).with_context(|| format!("write trace header to {}", path.display()))
    }
}

impl<W: Write> Trace<W> {
    pub(crate) fn new(mut writer: W) -> Result<Self> {
        writeln!(writer, "{HEADER}")?;
        writer.flush()?;
        Ok(Self {
            writer,
            started: Instant::now(),
        })
    }

    pub fn event(&mut self, outlet: &str, step: &str, event: Event, detail: &str) -> Result<()> {
        let mut row = self.row(outlet, step);
        row[1] = event.name().to_owned();
        row[26] = detail.to_owned();
        self.write(row)
    }

    pub fn command_received(
        &mut self,
        outlet: &str,
        command: &str,
        received_at: Instant,
    ) -> Result<()> {
        let mut row = self.row(outlet, "");
        row[1] = Event::CommandReceived.name().to_owned();
        row[26] = command.to_owned();
        row[36] = self.elapsed(received_at);
        self.write(row)
    }

    pub(crate) fn sample(
        &mut self,
        outlet: &str,
        step: &str,
        sample: SampleChannels,
        changed: &[usize],
    ) -> Result<()> {
        let mut row = self.row(outlet, step);
        let probe = match sample {
            SampleChannels::Mixing(MixingSample { hot, cold, probe }) => {
                for (branch, valve_col, meter_col) in [(hot, 3, 11), (cold, 7, 16)] {
                    valve(&mut row[valve_col..valve_col + 3], branch.valve);
                    row[valve_col + 3] = self.elapsed(branch.valve_at);
                    meter(&mut row[meter_col..meter_col + 4], branch.meter.snapshot);
                    row[meter_col + 4] = self.elapsed(branch.meter.received_at);
                }
                probe
            }
            SampleChannels::Clean(branch) => {
                valve(&mut row[28..31], branch.valve);
                meter(&mut row[31..35], branch.meter.snapshot);
                row[35] = self.elapsed(branch.meter.received_at);
                None
            }
        };
        if let Some((probe, received_at)) = probe {
            row[21] = format!("{:.1}", probe.temperature_c);
            row[22] = probe.registers[7].to_string();
            row[23] = probe.registers[9].to_string();
            row[24] = self.elapsed(received_at);
            row[25] = changed
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(";");
        }
        self.write(row)
    }

    fn elapsed(&self, at: Instant) -> String {
        format!(
            "{:.3}",
            at.saturating_duration_since(self.started).as_secs_f64()
        )
    }

    fn row(&self, outlet: &str, step: &str) -> [String; 37] {
        let mut row = std::array::from_fn(|_| String::new());
        row[0] = self.elapsed(Instant::now());
        row[2] = step.to_owned();
        row[27] = outlet.to_owned();
        row
    }

    fn write(&mut self, row: [String; 37]) -> Result<()> {
        for (index, field) in row.iter().enumerate() {
            if index > 0 {
                self.writer.write_all(b",")?;
            }
            if field.contains([',', '"', '\n', '\r']) {
                write!(self.writer, "\"{}\"", field.replace('"', "\"\""))?;
            } else {
                self.writer.write_all(field.as_bytes())?;
            }
        }
        writeln!(self.writer)?;
        self.writer.flush().context("flush outlet trace")
    }
}

fn valve(fields: &mut [String], status: a20::Status) {
    fields[0] = status.target.to_string();
    fields[1] = status.feedback.to_string();
    fields[2] = status.error.to_string();
}

fn meter(fields: &mut [String], snapshot: k24::Snapshot) {
    fields[0] = format!("{:.3}", snapshot.flow_lpm);
    fields[1] = format!("{:.3}", snapshot.total_liters);
    fields[2] = format!("{:.3}", snapshot.measured_liters);
    fields[3] = snapshot.timestamp.to_string();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modbus::{BranchSample, TimedMeterReading};
    use tokio::time::Duration;

    #[test]
    fn mixing_trace_pairs_each_device_with_its_own_reply_time() {
        let mut trace = Trace::new(Vec::new()).unwrap();
        let branch = |target, flow, valve_s, meter_s| BranchSample {
            valve: a20::Status {
                address: 70,
                target,
                error: 0,
                feedback: 0,
            },
            valve_at: trace.started + Duration::from_secs(valve_s),
            meter: TimedMeterReading {
                snapshot: k24::Snapshot::decode(&[0; 23], &[0, flow, 1]).unwrap(),
                received_at: trace.started + Duration::from_secs(meter_s),
            },
        };
        let sample = SampleChannels::Mixing(MixingSample {
            hot: branch(100, 125, 1, 2),
            cold: branch(200, 250, 3, 4),
            probe: None,
        });
        trace.sample("shower", "", sample, &[]).unwrap();
        let csv = String::from_utf8(trace.writer).unwrap();
        let mut lines = csv.lines().map(|line| line.split(','));
        let row: std::collections::HashMap<_, _> =
            lines.next().unwrap().zip(lines.next().unwrap()).collect();
        for (name, value) in [
            ("hot_target", "100"),
            ("hot_valve_s", "1.000"),
            ("hot_flow_lpm", "1.250"),
            ("hot_meter_s", "2.000"),
            ("cold_target", "200"),
            ("cold_valve_s", "3.000"),
            ("cold_flow_lpm", "2.500"),
            ("cold_meter_s", "4.000"),
        ] {
            assert_eq!(row[name], value, "{name}");
        }
    }

    #[test]
    fn records_mqtt_arrival_separately_from_trace_processing_time() {
        let mut output = Vec::new();
        {
            let mut trace = Trace::new(&mut output).unwrap();
            trace
                .command_received("shower", "SetFlow(0)", Instant::now())
                .unwrap();
        }

        let output = String::from_utf8(output).unwrap();
        let mut lines = output.lines();
        let header = lines.next().unwrap().split(',').collect::<Vec<_>>();
        let command = lines.next().unwrap().split(',').collect::<Vec<_>>();
        assert_eq!(header.len(), 37);
        assert_eq!(header[36], "command_received_s");
        assert_eq!(command[1], "command_received");
        assert!(command[36].parse::<f64>().unwrap() >= 0.0);
    }
}
