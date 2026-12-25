//! Learned no-flow parking positions, one per valve, kept with the fault state.
//!
//! A normal Stop closes a valve with `parking = true` above zero, where flow stopped. Each
//! Stop proposes a closing edge from a few seconds of flat meters, and the valve parks at the
//! lowest of the recent proposals. Hours of flat meters while parked are far stronger
//! evidence: once a position has held long enough, it is trusted, and later Stops cannot drag
//! the valve below it. Volume counted while parked lowers the position and voids the trust at
//! and above it. Without enough fresh evidence the valve closes to zero, as it always does on
//! startup, faults and service shutdown.

use std::{
    cmp::Reverse,
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tracing::info;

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
/// Flat parked time that makes a position trusted. Over an hour, one 3.1 mL meter pulse
/// would show a leak; a Stop's five-second window cannot.
pub(crate) const TRUSTED_FLAT: Duration = Duration::from_secs(60 * 60);
/// Parked positions remembered per valve.
const MAX_HOLDS: usize = 8;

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

/// Time a valve sat parked at one position with flat meters.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hold {
    per_mille: u16,
    flat_seconds: u64,
    last_unix_s: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ValveRecord {
    /// The configured install date this evidence was learned under.
    installed: String,
    candidates: Vec<Candidate>,
    holds: Vec<Hold>,
}

impl ValveRecord {
    fn new(installed: String) -> Self {
        Self {
            installed,
            candidates: Vec::new(),
            holds: Vec::new(),
        }
    }

    /// The lowest recent candidate, once enough Stops have proposed one.
    fn proposed(&self, now: u64) -> u16 {
        let recent: Vec<_> = self
            .candidates
            .iter()
            .filter(|candidate| fresh(candidate.at_unix_s, now))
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
    }

    /// The highest position with [`TRUSTED_FLAT`] of flat parked time at or above it: a valve
    /// that passes nothing at one opening passes nothing further closed.
    fn trusted(&self, now: u64) -> u16 {
        let mut holds: Vec<_> = self
            .holds
            .iter()
            .filter(|hold| fresh(hold.last_unix_s, now))
            .collect();
        holds.sort_by_key(|hold| Reverse(hold.per_mille));
        let mut flat_seconds = 0;
        for hold in holds {
            flat_seconds += hold.flat_seconds;
            if flat_seconds >= TRUSTED_FLAT.as_secs() {
                return hold.per_mille;
            }
        }
        0
    }

    /// Flat parked time vouching for `per_mille`.
    fn support(&self, per_mille: u16, now: u64) -> u64 {
        self.holds
            .iter()
            .filter(|hold| hold.per_mille >= per_mille && fresh(hold.last_unix_s, now))
            .map(|hold| hold.flat_seconds)
            .sum()
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ValveKey {
    id: String,
    installed: String,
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
    /// Evidence learned under another install date belongs to a replaced valve and is dropped.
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
                    .map(|candidate| candidate.per_mille)
                    .chain(record.holds.iter().map(|hold| hold.per_mille))
                    .all(|per_mille| per_mille <= 1000),
                "learned parking position for {id} is above 1000 per mille"
            );
        }
        let mut store = Self {
            path: Some(path.to_owned()),
            ..Self::in_memory(config, records)
        };
        let replaced: Vec<_> = store
            .channels
            .iter()
            .flatten()
            .flatten()
            .filter(|key| {
                store
                    .records
                    .get(&key.id)
                    .is_some_and(|record| record.installed != key.installed)
            })
            .cloned()
            .collect();
        for key in replaced {
            let record = store.records.remove(&key.id).expect("filtered above");
            info!(
                valve = key.id,
                learned_under = record.installed,
                installed = key.installed,
                "valve was replaced; forgetting its parking position"
            );
            store.save()?;
        }
        Ok(store)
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
                installed: valve
                    .installed
                    .expect("validated: parking valves have an install date")
                    .to_string(),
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

    fn record(&self, outlet: usize, channel: usize) -> Option<&ValveRecord> {
        let key = self.key(outlet, channel)?;
        self.records
            .get(&key.id)
            .filter(|record| record.installed == key.installed)
    }

    fn record_mut(&mut self, outlet: usize, channel: usize) -> Option<&mut ValveRecord> {
        let key = self.channels.get(outlet)?.get(channel)?.as_ref()?;
        let record = self
            .records
            .entry(key.id.clone())
            .or_insert_with(|| ValveRecord::new(key.installed.clone()));
        if record.installed != key.installed {
            *record = ValveRecord::new(key.installed.clone());
        }
        Some(record)
    }

    /// Where a normal Stop parks this channel's valve, in per mille; zero when the valve
    /// does not park or its evidence is too thin or too old.
    pub(crate) fn position(&self, outlet: usize, channel: usize, now: SystemTime) -> u16 {
        let Some(record) = self.record(outlet, channel) else {
            return 0;
        };
        let now = unix_seconds(now);
        record
            .proposed(now)
            .max(record.trusted(now))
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

    /// Lowers the position after `parked_per_mille` counted volume, and forgets the parked
    /// time at and above it. Returns the new candidate.
    pub(crate) fn record_leak(
        &mut self,
        outlet: usize,
        channel: usize,
        parked_per_mille: u16,
        now: SystemTime,
    ) -> Result<u16> {
        if let Some(record) = self.record_mut(outlet, channel) {
            record
                .holds
                .retain(|hold| hold.per_mille < parked_per_mille);
        }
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
        let now = unix_seconds(now);
        let Some(record) = self.record_mut(outlet, channel) else {
            return Ok(false);
        };
        record
            .candidates
            .retain(|candidate| fresh(candidate.at_unix_s, now));
        record.candidates.push(Candidate {
            per_mille,
            at_unix_s: now,
            source,
        });
        let excess = record.candidates.len().saturating_sub(RECENT_CANDIDATES);
        record.candidates.drain(..excess);
        self.save()?;
        Ok(true)
    }

    /// Credits time parked at `per_mille` with flat meters. Returns the flat time now
    /// vouching for that position.
    pub(crate) fn record_flat(
        &mut self,
        outlet: usize,
        channel: usize,
        per_mille: u16,
        flat: Duration,
        now: SystemTime,
    ) -> Result<u64> {
        let now = unix_seconds(now);
        let Some(record) = self.record_mut(outlet, channel) else {
            return Ok(0);
        };
        record.holds.retain(|hold| fresh(hold.last_unix_s, now));
        match record
            .holds
            .iter_mut()
            .find(|hold| hold.per_mille == per_mille)
        {
            Some(hold) => {
                hold.flat_seconds = hold.flat_seconds.saturating_add(flat.as_secs());
                hold.last_unix_s = now;
            }
            None => record.holds.push(Hold {
                per_mille,
                flat_seconds: flat.as_secs(),
                last_unix_s: now,
            }),
        }
        record.holds.sort_by_key(|hold| Reverse(hold.last_unix_s));
        record.holds.truncate(MAX_HOLDS);
        let support = record.support(per_mille, now);
        self.save()?;
        Ok(support)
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

fn fresh(at_unix_s: u64, now: u64) -> bool {
    now.saturating_sub(at_unix_s) <= MAX_AGE.as_secs()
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
    use toml::value::Date;

    use super::*;

    fn config(parking: [bool; 2]) -> ServiceConfig {
        let mut config =
            ServiceConfig::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.toml"))
                .unwrap();
        for (valve, parking) in config.valves.iter_mut().zip(parking) {
            valve.parking = parking;
            valve.installed = Some(Date {
                year: 2026,
                month: 12,
                day: 22,
            });
        }
        config
    }

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
    }

    const HOUR: Duration = TRUSTED_FLAT;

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
    fn an_hour_parked_flat_outweighs_later_low_stops() {
        let mut store = ParkingStore::for_test(&config([true, true]));
        store.record_stop(0, 1, 80, at(0)).unwrap();
        store.record_stop(0, 1, 90, at(1)).unwrap();
        let half = HOUR / 2;
        assert_eq!(store.record_flat(0, 1, 80, half, at(2)).unwrap(), 1800);
        store.record_stop(0, 1, 20, at(3)).unwrap();
        assert_eq!(store.position(0, 1, at(4)), 20, "half an hour is not trust");

        store.record_flat(0, 1, 20, half, at(5)).unwrap();
        assert_eq!(
            store.record_flat(0, 1, 80, half, at(6)).unwrap(),
            HOUR.as_secs()
        );
        store.record_stop(0, 1, 10, at(7)).unwrap();
        assert_eq!(store.position(0, 1, at(8)), 80);
    }

    #[test]
    fn a_leak_lowers_the_position_and_voids_trust_at_and_above_it() {
        let mut store = ParkingStore::for_test(&config([true, true]));
        store.record_stop(0, 0, 90, at(0)).unwrap();
        store.record_stop(0, 0, 100, at(1)).unwrap();
        store.record_flat(0, 0, 60, HOUR, at(2)).unwrap();
        store.record_flat(0, 0, 90, HOUR, at(3)).unwrap();
        assert_eq!(store.position(0, 0, at(4)), 90);

        assert_eq!(store.record_leak(0, 0, 90, at(5)).unwrap(), 60);
        assert_eq!(store.position(0, 0, at(6)), 60, "the hour at 6 % stands");
        assert_eq!(store.record_leak(0, 0, 60, at(7)).unwrap(), 30);
        assert_eq!(store.position(0, 0, at(8)), 30);
        assert_eq!(store.record_leak(0, 0, 20, at(9)).unwrap(), 0);
        assert_eq!(store.position(0, 0, at(10)), 0);
    }

    #[test]
    fn a_new_install_date_forgets_the_old_valve_and_positions_survive_a_restart() {
        let config = config([true, true]);
        let path =
            std::env::temp_dir().join(format!("plestev-parking-{}.json", std::process::id()));
        let mut store = ParkingStore::load(&path, &config).unwrap();
        store.record_stop(0, 1, 80, at(0)).unwrap();
        store.record_stop(0, 1, 90, at(1)).unwrap();
        store.record_flat(0, 1, 80, HOUR, at(2)).unwrap();
        assert_eq!(
            ParkingStore::load(&path, &config)
                .unwrap()
                .position(0, 1, at(3)),
            80
        );

        let mut readdressed = config.clone();
        readdressed.valves[1].unit = 72;
        let store = ParkingStore::load(&path, &readdressed).unwrap();
        assert_eq!(store.position(0, 1, at(3)), 80, "the same valve, moved");

        let mut replaced = config.clone();
        replaced.valves[1].installed = Some(Date {
            year: 2027,
            month: 1,
            day: 5,
        });
        let mut store = ParkingStore::load(&path, &replaced).unwrap();
        assert_eq!(store.position(0, 1, at(3)), 0);
        store.record_stop(0, 1, 50, at(4)).unwrap();
        store.record_stop(0, 1, 60, at(5)).unwrap();
        assert_eq!(store.position(0, 1, at(6)), 50);
        assert_eq!(
            ParkingStore::load(&path, &config)
                .unwrap()
                .position(0, 1, at(6)),
            0,
            "the old valve's evidence is gone"
        );
        fs::remove_file(path).unwrap();
    }
}
