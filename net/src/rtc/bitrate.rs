//! Turns the bandwidth estimate into an encoder bitrate.

const MIN_BITRATE: u64 = 300_000;

/// Leaves a tenth of the estimate for retransmissions and headers.
pub fn encoder_bitrate(estimate_bps: u64, cap_bps: u32) -> u32 {
    let share = estimate_bps / 10 * 9;
    share.max(MIN_BITRATE).min(cap_bps.into()) as u32
}

/// Encoders can stumble on a new bitrate, so changes below 5% are not passed on.
pub(super) fn worth_changing(from: u32, to: u32) -> bool {
    u64::from(from.abs_diff(to)) * 20 >= u64::from(from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ninety_percent_within_limits() {
        assert_eq!(encoder_bitrate(10_000_000, 50_000_000), 9_000_000);
        assert_eq!(encoder_bitrate(20_000_000, 10_000_000), 10_000_000);
        assert_eq!(encoder_bitrate(100_000, 50_000_000), 300_000);
        assert_eq!(encoder_bitrate(0, 50_000_000), 300_000);
        assert_eq!(encoder_bitrate(u64::MAX, u32::MAX), u32::MAX);
        // The user's cap wins over the floor.
        assert_eq!(encoder_bitrate(10_000_000, 200_000), 200_000);
    }

    #[test]
    fn small_changes_are_ignored() {
        assert!(!worth_changing(10_000_000, 10_000_000));
        assert!(!worth_changing(10_000_000, 10_499_999));
        assert!(!worth_changing(10_000_000, 9_500_001));
        assert!(worth_changing(10_000_000, 10_500_000));
        assert!(worth_changing(10_000_000, 9_500_000));
        assert!(worth_changing(0, 300_000));
    }
}
