//! Learned no-flow parking positions, one per valve, kept with the fault state.
//!
//! A normal Stop closes a valve with `parking = true` to the lowest of its recent closing-edge
//! candidates instead of zero. Volume counted while parked lowers the position. Without
//! enough fresh evidence the valve closes to zero, as it always does on startup, faults and
//! service shutdown.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    config::{OutletKind, ServiceConfig},
    state,
};

/// Bench Stops put the same valve's closing edge several percent apart, so park at the
/// lowest of the latest few.
const RECENT_CANDIDATES: usize = 5;
const MIN_STOP_CANDIDATES: usize = 2;
/// Seat wear moves the closing edge; old evidence does not describe the valve today.
const MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// The bench valves' closing edges lie between 10 and 20 %; never park above that.
const MAX_PARK_PER_MILLE: u16 = 150;
/// How far below a leaking position the next park goes.
const LEAK_STEP_PER_MILLE: u16 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    /// A normal Stop's closing edge, less a margin.
    Stop,
    /// A step below a position that counted volume while parked.
    Leak,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    per_mille: u16,
    at_unix_s: u64,
    source: Source,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ValveRecord {
    gateway: String,
    unit: u8,
    candidates: Vec<Candidate>,
    /// Time parked with flat meters since the last leak: evidence, not yet acted on.
    flat_seconds: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct ValveKey {
    id: String,
    gateway: String,
    unit: u8,
}

#[derive(Default)]
pub struct ParkingStore {
    path: Option<PathBuf>,
    records: BTreeMap<String, ValveRecord>,
    /// The parking-enabled valve behind each outlet's hot (or clean) and cold channel.
    channels: Vec<[Option<ValveKey>; 2]>,
}

impl ParkingStore {
    /// Reads learned positions from `path`; a missing file means nothing is learned yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or holds an invalid position.
    pub fn load(path: &Path, config: &ServiceConfig) -> Result<Self> {
        let records = match fs::read_to_string(path) {
            Ok(contents) => serde_json::from_str::<BTreeMap<String, ValveRecord>>(&contents)
                .with_context(|| format!("parse learned parking positions {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read learned parking positions {}", path.display()));
            }
        };
        for (id, record) in &records {
            ensure!(
                record
                    .candidates
                    .iter()
                    .all(|candidate| candidate.per_mille <= 1000),
                "learned parking position for {id} is above 1000 per mille"
            );
        }
        Ok(Self {
            path: Some(path.to_owned()),
            ..Self::in_memory(config, records)
        })
    }

    fn in_memory(config: &ServiceConfig, records: BTreeMap<String, ValveRecord>) -> Self {
        let valve = |branch_id: &str| {
            let branch = config
                .branches
                .iter()
                .find(|branch| branch.id == branch_id)?;
            let valve = config
                .valves
                .iter()
                .find(|valve| valve.id == branch.valve && valve.parking)?;
            Some(ValveKey {
                id: valve.id.clone(),
                gateway: valve.gateway.clone(),
                unit: valve.unit,
            })
        };
        Self {
            path: None,
            records,
            channels: config
                .outlets
                .iter()
                .map(|outlet| match &outlet.kind {
                    OutletKind::Mixing { hot, cold, .. } => [valve(hot), valve(cold)],
                    OutletKind::Clean { branch } => [valve(branch), None],
                })
                .collect(),
        }
    }

    fn key(&self, outlet: usize, channel: usize) -> Option<&ValveKey> {
        self.channels.get(outlet)?.get(channel)?.as_ref()
    }

    fn record(&self, key: &ValveKey) -> Option<&ValveRecord> {
        self.records
            .get(&key.id)
            .filter(|record| record.gateway == key.gateway && record.unit == key.unit)
    }

    /// Where a normal Stop parks this channel's valve, in per mille; zero when the valve
    /// does not park or its evidence is too thin or too old.
    pub(crate) fn position(&self, outlet: usize, channel: usize, now: SystemTime) -> u16 {
        let Some(record) = self.key(outlet, channel).and_then(|key| self.record(key)) else {
            return 0;
        };
        let now = unix_seconds(now);
        let recent: Vec<_> = record
            .candidates
            .iter()
            .filter(|candidate| fresh(candidate, now))
            .rev()
            .take(RECENT_CANDIDATES)
            .collect();
        let stops = recent
            .iter()
            .filter(|candidate| candidate.source == Source::Stop)
            .count();
        if stops < MIN_STOP_CANDIDATES {
            return 0;
        }
        recent
            .iter()
            .map(|candidate| candidate.per_mille)
            .min()
            .unwrap_or(0)
            .min(MAX_PARK_PER_MILLE)
    }

    /// Adds a Stop's closing-edge candidate. Returns whether the channel learns at all.
    pub(crate) fn record_stop(
        &mut self,
        outlet: usize,
        channel: usize,
        per_mille: u16,
        now: SystemTime,
    ) -> Result<bool> {
        self.add(outlet, channel, Source::Stop, per_mille, now)
    }

    /// Lowers the position after `parked_per_mille` counted volume. Returns the new candidate.
    pub(crate) fn record_leak(
        &mut self,
        outlet: usize,
        channel: usize,
        parked_per_mille: u16,
        now: SystemTime,
    ) -> Result<u16> {
        let lowered = parked_per_mille.saturating_sub(LEAK_STEP_PER_MILLE);
        self.add(outlet, channel, Source::Leak, lowered, now)?;
        Ok(lowered)
    }

    fn add(
        &mut self,
        outlet: usize,
        channel: usize,
        source: Source,
        per_mille: u16,
        now: SystemTime,
    ) -> Result<bool> {
        let Some(key) = self.key(outlet, channel).cloned() else {
            return Ok(false);
        };
        let now = unix_seconds(now);
        let record = self
            .records
            .entry(key.id.clone())
            .and_modify(|record| {
                if record.gateway != key.gateway || record.unit != key.unit {
                    record.candidates.clear();
                    record.flat_seconds = 0;
                }
            })
            .or_insert_with(|| ValveRecord {
                gateway: key.gateway.clone(),
                unit: key.unit,
                candidates: Vec::new(),
                flat_seconds: 0,
            });
        record.gateway = key.gateway;
        record.unit = key.unit;
        record.candidates.retain(|candidate| fresh(candidate, now));
        record.candidates.push(Candidate {
            per_mille,
            at_unix_s: now,
            source,
        });
        let excess = record.candidates.len().saturating_sub(RECENT_CANDIDATES);
        record.candidates.drain(..excess);
        if source == Source::Leak {
            record.flat_seconds = 0;
        }
        self.save()?;
        Ok(true)
    }

    /// Credits time parked with flat meters to the valve's current position.
    pub(crate) fn record_flat(
        &mut self,
        outlet: usize,
        channel: usize,
        flat: Duration,
    ) -> Result<()> {
        let Some(key) = self.key(outlet, channel).cloned() else {
            return Ok(());
        };
        let Some(record) = self
            .records
            .get_mut(&key.id)
            .filter(|record| record.gateway == key.gateway && record.unit == key.unit)
        else {
            return Ok(());
        };
        record.flat_seconds = record.flat_seconds.saturating_add(flat.as_secs());
        self.save()
    }

    pub(crate) fn flat_seconds(&self, outlet: usize, channel: usize) -> u64 {
        self.key(outlet, channel)
            .and_then(|key| self.record(key))
            .map_or(0, |record| record.flat_seconds)
    }

    fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let serialized = serde_json::to_vec_pretty(&self.records)
            .context("serialize learned parking positions")?;
        state::write_atomically(path, &serialized).context("save learned parking positions")
    }
}

fn fresh(candidate: &Candidate, now: u64) -> bool {
    now.saturating_sub(candidate.at_unix_s) <= MAX_AGE.as_secs()
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
impl ParkingStore {
    pub(crate) fn for_test(config: &ServiceConfig) -> Self {
        Self::in_memory(config, BTreeMap::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(parking: [bool; 2]) -> ServiceConfig {
        let mut config =
            ServiceConfig::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml"))
                .unwrap();
        for (valve, parking) in config.valves.iter_mut().zip(parking) {
            valve.parking = parking;
        }
        config
    }

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
    }

    #[test]
    fn parks_at_the_lowest_recent_candidate_once_two_stops_agree() {
        let mut store = ParkingStore::for_test(&config([true, true]));
        assert!(store.record_stop(0, 1, 92, at(0)).unwrap());
        assert_eq!(store.position(0, 1, at(1)), 0);
        store.record_stop(0, 1, 29, at(2)).unwrap();
        assert_eq!(store.position(0, 1, at(3)), 29);
        for (index, per_mille) in [60, 70, 80, 90].into_iter().enumerate() {
            store
                .record_stop(0, 1, per_mille, at(4 + index as u64))
                .unwrap();
        }
        assert_eq!(store.position(0, 1, at(10)), 29);
        store.record_stop(0, 1, 400, at(11)).unwrap();
        assert_eq!(
            store.position(0, 1, at(12)),
            60,
            "only the latest five count"
        );
        assert_eq!(store.position(0, 0, at(12)), 0, "channels learn separately");
    }

    #[test]
    fn disabled_valves_never_park_and_old_evidence_expires() {
        let mut store = ParkingStore::for_test(&config([false, true]));
        assert!(!store.record_stop(0, 0, 90, at(0)).unwrap());
        assert_eq!(store.position(0, 0, at(1)), 0);
        store.record_stop(0, 1, 80, at(0)).unwrap();
        store.record_stop(0, 1, 90, at(1)).unwrap();
        assert_eq!(store.position(0, 1, at(MAX_AGE.as_secs())), 80);
        assert_eq!(store.position(0, 1, at(MAX_AGE.as_secs() + 2)), 0);
        store.record_stop(0, 1, 120, at(10_000)).unwrap();
        assert_eq!(store.position(0, 1, at(10_001)), 80);
        assert_eq!(store.position(0, 1, at(10_001 + MAX_AGE.as_secs())), 0);
    }

    #[test]
    fn a_leak_lowers_the_position_and_forgets_flat_time() {
        let mut store = ParkingStore::for_test(&config([true, true]));
        store.record_stop(0, 0, 90, at(0)).unwrap();
        store.record_stop(0, 0, 100, at(1)).unwrap();
        store.record_flat(0, 0, Duration::from_secs(3600)).unwrap();
        assert_eq!(store.flat_seconds(0, 0), 3600);
        assert_eq!(store.record_leak(0, 0, 90, at(2)).unwrap(), 60);
        assert_eq!(store.position(0, 0, at(3)), 60);
        assert_eq!(store.flat_seconds(0, 0), 0);
        assert_eq!(store.record_leak(0, 0, 20, at(4)).unwrap(), 0);
        assert_eq!(store.position(0, 0, at(5)), 0);
    }

    #[test]
    fn a_valve_at_another_address_starts_over_and_positions_survive_a_restart() {
        let config = config([true, true]);
        let path =
            std::env::temp_dir().join(format!("plestev-parking-{}.json", std::process::id()));
        let mut store = ParkingStore::load(&path, &config).unwrap();
        store.record_stop(0, 1, 80, at(0)).unwrap();
        store.record_stop(0, 1, 90, at(1)).unwrap();
        assert_eq!(
            ParkingStore::load(&path, &config)
                .unwrap()
                .position(0, 1, at(2)),
            80
        );

        let mut moved = config.clone();
        moved.valves[1].unit = 72;
        let mut store = ParkingStore::load(&path, &moved).unwrap();
        assert_eq!(store.position(0, 1, at(2)), 0);
        store.record_stop(0, 1, 50, at(3)).unwrap();
        store.record_stop(0, 1, 60, at(4)).unwrap();
        assert_eq!(store.position(0, 1, at(5)), 50);
        fs::remove_file(path).unwrap();
    }
}
