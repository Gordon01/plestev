//! Unit-ID plan of the shared bus: the controller is unit 1, followed by one K24 flowmeter
//! per branch (hot, then cold) of every channel, then the default valve addresses.

pub const MAX_CHANNELS: usize = 63;

const CONTROLLER_UNIT: u8 = 1;
const FIRST_FLOWMETER_UNIT: u8 = 2;
const FIRST_VALVE_UNIT: u8 = FIRST_FLOWMETER_UNIT + 2 * MAX_CHANNELS as u8;
const MAX_VALVE_UNIT: usize = 254;

const _: () = assert!(
    FIRST_VALVE_UNIT as usize + 2 * MAX_CHANNELS - 1 <= MAX_VALVE_UNIT,
    "every default valve address must fit the A20-485 range 1-254"
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Branch {
    Hot,
    Cold,
}

/// A flowmeter address. Construction validates the channel, so [`FlowmeterId::unit_id`]
/// cannot fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlowmeterId {
    channel: usize,
    branch: Branch,
}

impl FlowmeterId {
    pub fn new(channel: usize, branch: Branch) -> Option<Self> {
        (channel < MAX_CHANNELS).then_some(Self { channel, branch })
    }

    pub fn channel(self) -> usize {
        self.channel
    }

    pub fn branch(self) -> Branch {
        self.branch
    }

    pub fn unit_id(self) -> u8 {
        let branch = match self.branch {
            Branch::Hot => 0,
            Branch::Cold => 1,
        };
        FIRST_FLOWMETER_UNIT + (self.channel * 2 + branch) as u8
    }
}

pub fn default_valve_unit(channel: usize, branch: Branch) -> Option<u8> {
    let meter = FlowmeterId::new(channel, branch)?;
    Some(FIRST_VALVE_UNIT + (meter.unit_id() - FIRST_FLOWMETER_UNIT))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceId {
    Controller,
    Flowmeter(FlowmeterId),
}

impl DeviceId {
    pub fn unit_id(self) -> u8 {
        match self {
            Self::Controller => CONTROLLER_UNIT,
            Self::Flowmeter(id) => id.unit_id(),
        }
    }

    pub fn from_unit_id(unit: u8) -> Option<Self> {
        if unit == CONTROLLER_UNIT {
            return Some(Self::Controller);
        }
        let offset = usize::from(unit.checked_sub(FIRST_FLOWMETER_UNIT)?);
        let branch = if offset % 2 == 0 {
            Branch::Hot
        } else {
            Branch::Cold
        };
        FlowmeterId::new(offset / 2, branch).map(Self::Flowmeter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_ids_round_trip_for_every_channel() {
        assert_eq!(DeviceId::Controller.unit_id(), 1);
        assert_eq!(DeviceId::from_unit_id(1), Some(DeviceId::Controller));
        for channel in 0..MAX_CHANNELS {
            for branch in [Branch::Hot, Branch::Cold] {
                let id = FlowmeterId::new(channel, branch).unwrap();
                assert_eq!(
                    DeviceId::from_unit_id(id.unit_id()),
                    Some(DeviceId::Flowmeter(id))
                );
            }
        }
    }

    #[test]
    fn unit_ids_follow_the_documented_plan() {
        let hot = FlowmeterId::new(0, Branch::Hot).unwrap();
        let cold = FlowmeterId::new(0, Branch::Cold).unwrap();
        let next_hot = FlowmeterId::new(1, Branch::Hot).unwrap();
        assert_eq!(
            [hot.unit_id(), cold.unit_id(), next_hot.unit_id()],
            [2, 3, 4]
        );
    }

    #[test]
    fn foreign_units_and_channels_are_rejected() {
        assert_eq!(DeviceId::from_unit_id(0), None);
        assert_eq!(DeviceId::from_unit_id(2 + 2 * MAX_CHANNELS as u8), None);
        assert_eq!(DeviceId::from_unit_id(255), None);
        assert_eq!(FlowmeterId::new(MAX_CHANNELS, Branch::Hot), None);
    }

    #[test]
    fn default_valves_follow_the_meter_block_without_collisions() {
        assert_eq!(default_valve_unit(0, Branch::Hot), Some(128));
        assert_eq!(default_valve_unit(0, Branch::Cold), Some(129));
        assert_eq!(default_valve_unit(62, Branch::Cold), Some(253));
        assert_eq!(default_valve_unit(63, Branch::Hot), None);
        for channel in 0..MAX_CHANNELS {
            for branch in [Branch::Hot, Branch::Cold] {
                let unit = default_valve_unit(channel, branch).unwrap();
                assert_eq!(DeviceId::from_unit_id(unit), None);
            }
        }
    }
}
