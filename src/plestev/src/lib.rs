//! Local water-mixing service and control library.

pub mod bench;
pub mod config;
pub mod controller;
mod device_io;
pub mod gateway;
pub mod installation;
mod meter_progress;
pub mod modbus;
pub mod mqtt;
mod net;
pub mod parking;
pub mod runner;
pub mod state;
pub mod trace;

#[cfg(test)]
mod simulation;

#[cfg(test)]
async fn advance_test_time(elapsed: std::time::Duration) {
    // Move the plant clock between requests, not while a socket timeout is active.
    tokio::time::pause();
    tokio::time::advance(elapsed).await;
    tokio::time::resume();
}
