use crate::spec::Mib;

/// What the live holds leave of `headroom`: the headroom less the reserve and each hold's
/// remaining growth, max(0, need − footprint), where each item of `reserved` is a hold's need and
/// footprint and a footprint of 0 (not known) counts the whole need. It may be negative, so that a
/// caller sees by how much a need misses it.
pub fn room_of(headroom: Mib, reserve: Mib, reserved: impl Iterator<Item = (Mib, Mib)>) -> i64 {
    let start = i128::from(headroom.0) - i128::from(reserve.0);
    let room = reserved.fold(start, |room, (need, footprint)| {
        room.saturating_sub(i128::from(need.saturating_sub(footprint).0))
    });
    i64::try_from(room).unwrap_or(if room < 0 { i64::MIN } else { i64::MAX })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holds(list: &[(u64, u64)]) -> impl Iterator<Item = (Mib, Mib)> + '_ {
        list.iter()
            .map(|&(need, footprint)| (Mib(need), Mib(footprint)))
    }

    // The headroom less the reserve and each hold's max(0, need − footprint). Mutations: clamping
    // max(0, Σneed − Σfootprint) over all holds instead of per hold reddens "one hold over, one
    // under its need"; dropping the max(0, …) per hold reddens "hold past its need"; forgetting
    // the reserve reddens every row.
    #[test]
    fn room_subtracts_remaining_growth() {
        for (name, headroom, list, room) in [
            ("no holds", 12000, &[][..], 10976),
            ("one hold", 8192, &[(2048, 512)], 5632),
            ("unmeasured hold counts whole", 12000, &[(3200, 0)], 7776),
            ("hold past its need", 12000, &[(3200, 4000)], 10976),
            (
                "one hold over, one under its need",
                12000,
                &[(3200, 4000), (3200, 0)],
                7776,
            ),
        ] {
            assert_eq!(
                room_of(Mib(headroom), Mib(1024), holds(list)),
                room,
                "{name}"
            );
        }
    }

    // A room below zero is not clamped. At the ends of the range it saturates instead of
    // overflowing.
    #[test]
    fn room_can_be_negative() {
        assert_eq!(room_of(Mib(1000), Mib(1024), holds(&[(3200, 0)])), -3224);
        assert_eq!(room_of(Mib(u64::MAX), Mib(0), holds(&[])), i64::MAX);
        let huge = [(u64::MAX, 0); 3];
        assert_eq!(room_of(Mib(0), Mib(u64::MAX), holds(&huge)), i64::MIN);
    }
}
