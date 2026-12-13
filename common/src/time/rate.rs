//! How fast a family's clock advances, as unsigned 32.32 fixed point.

/// Fake nanoseconds per nanosecond of the timebase. Unity is 2^32; zero freezes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rate(pub u64);

/// Unity as a float. A power of two, so the scaling below is exact and precision is only ever lost
/// in the mantissa of the caller's own value.
const SCALE: f64 = 4_294_967_296.0;

/// 2^64: the first magnitude the fixed point cannot hold.
const CEILING: f64 = SCALE * SCALE;

impl Rate {
    /// How many bits of a rate are the fraction. Unity is one shifted this far left.
    pub const FRACTION_BITS: u32 = 32;

    /// One fake nanosecond per genuine nanosecond.
    pub const UNITY: Self = Self(1 << Self::FRACTION_BITS);

    /// A stopped clock.
    pub const FROZEN: Self = Self(0);

    /// The fastest rate the fixed point can hold.
    pub const MAX: Self = Self(u64::MAX);

    /// Converts from the `double` the controller API takes. Negative, NaN, and anything at or past
    /// the ceiling are refused.
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the guards above leave `scaled` finite and inside `0..2^64`, and the fraction \
                  the cast discards is below the fixed point's resolution"
    )]
    pub fn from_f64(value: f64) -> Option<Self> {
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        let scaled = value * SCALE;
        if scaled >= CEILING {
            return None;
        }
        Some(Self(scaled as u64))
    }

    /// Back to a `double`, which cannot hold every rate exactly.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "a double carries 53 bits of the fixed point's 64; this is the lossy direction \
                  of the controller's own API"
    )]
    pub fn as_f64(self) -> f64 {
        self.0 as f64 / SCALE
    }

    /// Scales a duration. Saturating, so an extreme rate gives a wrong clock that stays ordered.
    #[must_use]
    pub fn scale(self, nanos: i64) -> i64 {
        let magnitude =
            (u128::from(nanos.unsigned_abs()) * u128::from(self.0)) >> Self::FRACTION_BITS;
        let clamped = i64::try_from(magnitude).unwrap_or(i64::MAX);
        if nanos < 0 { -clamped } else { clamped }
    }

    /// The other direction: how long a duration of the family's own time takes on the timebase,
    /// which is what a wait is asked for and what it must block for.
    ///
    /// Rounded up to the nanosecond, so at any rate above zero [`Rate::scale`] of the answer is
    /// `nanos` or more: a wait that blocks this long ends once the clock has advanced as far as it
    /// was asked to and no earlier, and a duration with anything in it never comes to nothing. At
    /// a rate above zero and up to one the answer scales back to `nanos` exactly, and above one to
    /// less than a rate's worth of nanoseconds past it.
    ///
    /// Saturating like [`Rate::scale`]. A frozen family gives the longest duration there is: its
    /// clock never advances, so a wait on it is owed every nanosecond we can name. Zero stays zero
    /// at every rate, frozen included, because a wait for no advance at all is already over.
    #[must_use]
    pub fn unscale(self, nanos: i64) -> i64 {
        if nanos == 0 {
            return 0;
        }
        if self.0 == 0 {
            return if nanos < 0 { i64::MIN } else { i64::MAX };
        }
        let magnitude =
            (u128::from(nanos.unsigned_abs()) << Self::FRACTION_BITS).div_ceil(u128::from(self.0));
        let clamped = i64::try_from(magnitude).unwrap_or(i64::MAX);
        if nanos < 0 { -clamped } else { clamped }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Nanos;

    #[test]
    fn unity_is_the_identity() {
        for ns in [0, 1, 1_000_000_000, i64::MAX / 2] {
            assert_eq!(Rate::UNITY.scale(ns), ns);
        }
    }

    #[test]
    fn zero_freezes() {
        assert_eq!(Rate::FROZEN.scale(1_000_000_000), 0);
    }

    #[test]
    fn whole_and_fractional_rates_scale() {
        assert_eq!(Rate::from_f64(2.0).unwrap().scale(1_000), 2_000);
        assert_eq!(Rate::from_f64(0.5).unwrap().scale(1_000), 500);
        assert_eq!(
            Rate::from_f64(10.0).unwrap().scale(1_000_000_000),
            10_000_000_000
        );
    }

    #[test]
    fn scaling_saturates_instead_of_wrapping() {
        assert_eq!(Rate::MAX.scale(i64::MAX), i64::MAX);
        assert_eq!(Rate::MAX.scale(i64::MIN + 1), i64::MIN + 1);
    }

    #[test]
    fn bad_rates_are_refused() {
        assert_eq!(Rate::from_f64(-1.0), None);
        assert_eq!(Rate::from_f64(f64::NAN), None);
        assert_eq!(Rate::from_f64(f64::INFINITY), None);
        assert_eq!(Rate::from_f64(4.3e9), None);
    }

    #[test]
    fn the_smallest_nonzero_rate_is_not_zero() {
        assert_ne!(Rate(1).scale(i64::MAX), 0);
    }

    #[test]
    fn unscaling_undoes_scaling() {
        for rate in [0.5, 1.0, 2.0, 10.0, 0.125] {
            let rate = Rate::from_f64(rate).unwrap();
            for ns in [0, 1_000, Nanos::SECOND, 3_600 * Nanos::SECOND] {
                assert_eq!(rate.unscale(rate.scale(ns)), ns, "{rate:?} of {ns}");
            }
        }
        assert_eq!(
            Rate::from_f64(10.0).unwrap().unscale(Nanos::SECOND),
            100_000_000
        );
        assert_eq!(
            Rate::from_f64(0.5).unwrap().unscale(Nanos::SECOND),
            2 * Nanos::SECOND
        );
    }

    #[test]
    fn a_frozen_family_owes_a_wait_every_nanosecond_there_is() {
        assert_eq!(Rate::FROZEN.unscale(1), i64::MAX);
        assert_eq!(Rate::FROZEN.unscale(-1), i64::MIN);
    }

    #[test]
    fn a_wait_of_nothing_unscales_to_nothing_at_every_rate() {
        for rate in [Rate::FROZEN, Rate(1), Rate::UNITY, Rate::MAX] {
            assert_eq!(rate.unscale(0), 0, "{rate:?}");
        }
    }

    #[test]
    fn unscaling_saturates_instead_of_wrapping() {
        assert_eq!(Rate(1).unscale(i64::MAX), i64::MAX);
        assert_eq!(Rate::MAX.unscale(i64::MAX), 2_147_483_648);
        assert_eq!(Rate::UNITY.unscale(i64::MIN + 1), i64::MIN + 1);
    }

    /// Rates the fixed point holds exactly and rates it does not, either side of one.
    fn uneven_rates() -> Vec<Rate> {
        [
            0.1,
            0.3,
            1.0 / 3.0,
            0.999,
            1.0,
            1.001,
            3.0,
            7.5,
            10.0,
            1e3,
            1e6,
        ]
        .into_iter()
        .map(|rate| Rate::from_f64(rate).unwrap())
        .chain([Rate(1), Rate(3), Rate::MAX])
        .collect()
    }

    #[test]
    fn a_wait_blocks_until_the_clock_has_advanced_as_far_as_it_was_asked_to() {
        for rate in uneven_rates() {
            for asked in [
                1,
                2,
                999,
                1_000,
                999_999_999,
                Nanos::SECOND,
                86_400 * Nanos::SECOND,
            ] {
                let genuine = rate.unscale(asked);
                // The slowest rates owe a long wait more than the longest duration there is.
                if genuine == i64::MAX {
                    continue;
                }
                assert!(
                    rate.scale(genuine) >= asked,
                    "{rate:?}: {asked} ends {genuine} later, after {}",
                    rate.scale(genuine)
                );
                // And no longer than that takes: a nanosecond sooner the clock is not there yet.
                assert!(rate.scale(genuine - 1) < asked, "{rate:?}: {asked}");
            }
        }
    }

    #[test]
    fn a_duration_unscaled_and_scaled_back_is_the_one_asked_for_at_a_rate_of_one_or_below() {
        // What a timer's interval reads back as: armed in genuine time, and queried in the
        // family's own.
        for rate in uneven_rates() {
            if rate > Rate::UNITY {
                continue;
            }
            for asked in [1, 999_999_999, Nanos::SECOND, 3_600 * Nanos::SECOND] {
                let genuine = rate.unscale(asked);
                if genuine < i64::MAX {
                    assert_eq!(rate.scale(genuine), asked, "{rate:?}");
                }
            }
        }
    }

    #[test]
    fn a_duration_with_something_in_it_never_unscales_to_nothing() {
        for rate in uneven_rates() {
            assert!(rate.unscale(1) >= 1, "{rate:?}");
            assert!(rate.unscale(-1) <= -1, "{rate:?}");
        }
    }
}
