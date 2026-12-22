//! Local water-mixing service and control library.

pub mod bench;
pub mod config;
pub mod controller;
pub mod gateway;
pub mod modbus;
pub mod mqtt;
pub mod net;

#[cfg(test)]
mod simulation;
