//! Local water-mixing service and control library.

pub mod bench;
pub mod config;
pub mod controller;
pub mod modbus;
pub mod mqtt;

#[cfg(test)]
mod simulation;
