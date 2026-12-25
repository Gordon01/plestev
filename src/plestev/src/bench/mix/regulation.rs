use anyhow::{Context, Result, bail, ensure};
use tokio::time::{Duration, Instant, sleep_until, timeout_at};

use super::{
    Rig, SAMPLE_INTERVAL, Setup,
    plan::{Demand, Plan},
};
use crate::{
    config::ServiceConfig,
    controller::{OutletController, OutletState},
    modbus::{ModbusAdapter, OutletSample, ReadError, ValveFeedback},
    runner::OutletRunner,
    trace::{Event, Trace},
};

pub(super) async fn run(
    rig: Rig,
    config: &ServiceConfig,
    setup: &Setup,
    plan: &Plan,
    trace: &mut Trace,
    deadline: Instant,
) -> Result<()> {
    let io = ModbusAdapter::new(rig.installation)?;
    let mut runner = OutletRunner::start(config, io, &Default::default()).await;
    let result = tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            signal.context("listen for Ctrl+C").and_then(|()| Err(anyhow::anyhow!("mix run interrupted")))
        }
        result = timeout_at(deadline, run_steps(&mut runner, setup, plan, trace)) => {
            result.context("mix plan deadline reached").and_then(|result| result)
        }
    };
    runner.finish(Some(trace), result).await
}

async fn run_steps(
    runner: &mut OutletRunner,
    setup: &Setup,
    plan: &Plan,
    trace: &mut Trace,
) -> Result<()> {
    let supply = runner
        .supply()
        .context("controller plan requires configured supply")?;
    for step in &plan.steps {
        trace.event(
            &setup.id,
            &step.label,
            Event::StepStart,
            &format!("{:?}; hold={}s", step.demand, step.hold_seconds()),
        )?;
        let now = Instant::now().into_std();
        match step.demand {
            Demand::Targets {
                temperature_c,
                flow_lpm,
                start,
            } => {
                let reading = runner.reading(0)?;
                let controller = runner.controller(0)?;
                controller.set_temperature_target(temperature_c, supply)?;
                controller.set_flow_target(flow_lpm)?;
                if start {
                    controller.start(now, true, supply, reading)?;
                }
            }
            Demand::Stop => runner.controller(0)?.stop(now),
            Demand::Openings { .. } => bail!("controller runner requires target steps"),
        }
        let hold_until = Instant::now() + Duration::from_secs(step.hold_seconds().into());
        loop {
            let next = Instant::now() + SAMPLE_INTERVAL;
            runner
                .cycle_step(Some(trace), &step.label, |controller, sample| {
                    check(setup, controller, sample)
                })
                .await?;
            check_fault(&runner.controllers()[0])?;
            if Instant::now() >= hold_until {
                break;
            }
            sleep_until(next.min(hold_until)).await;
        }
    }
    Ok(())
}

fn check(
    setup: &Setup,
    controller: &OutletController,
    sample: &Result<OutletSample, ReadError>,
) -> Result<()> {
    check_fault(controller)?;
    let sample = sample
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error:#}"))?;
    ensure!(
        sample.reading.total_flow_lpm() <= setup.max_flow_lpm,
        "combined flow exceeds the run limit {:.2} L/min",
        setup.max_flow_lpm
    );
    let ValveFeedback::Mixing { hot, cold, .. } = sample.valves else {
        bail!("controller plan requires a mixing outlet");
    };
    ensure!(
        hot.error == 0 && cold.error == 0,
        "mixing valve reported an error"
    );
    let demand = controller.demand();
    ensure!(
        u16::from(setup.max_opening) * 10 >= demand.hot_per_mille.max(demand.cold_per_mille),
        "controller demand exceeds configured opening limit"
    );
    Ok(())
}

fn check_fault(controller: &OutletController) -> Result<()> {
    if let OutletState::Faulted { reason, .. } = controller.state() {
        bail!("outlet tripped: {reason}");
    }
    Ok(())
}
