//! Virtual current meter simulation
//!
//! Estimates current draw from the throttle command for logs without a
//! measured current. Ports `currentMeterUpdateVirtual` from `battery.c` in
//! betaflight/blackbox-tools (`--simulate-current-meter`).

use crate::types::BBLHeader;

/// Idle current offset used when the log has no `currentMeter` header (centiamps).
pub const DEFAULT_CURRENT_METER_OFFSET: i16 = 0;
/// Throttle scale used when the log has no `currentMeter` header.
pub const DEFAULT_CURRENT_METER_SCALE: i16 = 400;

const MILLIAMPS_PER_CENTIAMP: i32 = 10;
const MICROSECONDS_PER_HOUR: f64 = 3_600_000_000.0;

/// Optional overrides for the virtual current meter parameters.
///
/// `None` selects the value from the log header (`currentMeter:<offset>,<scale>`),
/// or the default when the header is absent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CurrentMeterParams {
    /// Idle current in centiamps (`--sim-current-meter-offset`)
    pub offset: Option<i16>,
    /// Throttle scale (`--sim-current-meter-scale`)
    pub scale: Option<i16>,
}

/// Running state of the virtual current meter.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VirtualCurrentMeter {
    last_time: u32,
    /// Estimated current in milliamps after the latest update
    pub current_milliamps: i32,
    /// Energy integrated from the estimated current, in mAh
    pub energy_milliamp_hours: f64,
}

impl VirtualCurrentMeter {
    /// Creates a meter at zero current and zero energy.
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates the estimate from one main frame.
    ///
    /// `throttle` is `rcCommand[3]`; `time_us` is the frame time truncated to
    /// 32 bits. Energy integrates only after the first update with a non-zero time.
    pub fn update(&mut self, offset: i16, scale: i16, throttle: i16, time_us: u32) {
        let throttle_offset = i32::from(throttle).wrapping_sub(1000);
        let throttle_factor =
            throttle_offset.wrapping_add(throttle_offset.wrapping_mul(throttle_offset) / 50);

        self.current_milliamps = i32::from(offset)
            .wrapping_mul(MILLIAMPS_PER_CENTIAMP)
            .wrapping_add(throttle_factor.wrapping_mul(i32::from(scale)) / 100);

        if self.last_time != 0 {
            self.energy_milliamp_hours += f64::from(self.current_milliamps)
                * f64::from(time_us.wrapping_sub(self.last_time))
                / MICROSECONDS_PER_HOUR;
        }
        self.last_time = time_us;
    }
}

/// Reads `currentMeter:<offset>,<scale>` from the log headers.
///
/// Returns the defaults for a missing or malformed line. The `currentSensor`
/// header is ignored: firmware writes it for an ADC sensor, whose offset and
/// scale have different units.
pub fn header_current_meter_params(header: &BBLHeader) -> (i16, i16) {
    header
        .all_headers
        .iter()
        .find_map(|line| {
            let rest = line
                .trim()
                .strip_prefix("H ")?
                .strip_prefix("currentMeter:")?;
            let (offset, scale) = rest.split_once(',')?;
            Some((offset.trim().parse().ok()?, scale.trim().parse().ok()?))
        })
        .unwrap_or((DEFAULT_CURRENT_METER_OFFSET, DEFAULT_CURRENT_METER_SCALE))
}

/// Converts a logged `rcCommand[3]` to the 1000 to 2000 throttle range the
/// virtual meter formula expects.
///
/// Newer firmware logs `rcCommand` normalized and multiplied by the header
/// `rc_command_scale`, and by 10 more when `blackbox_high_resolution` is set.
/// Older firmware logs the 1000 to 2000 value directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThrottleScaling {
    command_scale: Option<i32>,
    divisor: i32,
}

impl ThrottleScaling {
    /// Reads `rc_command_scale` and `blackbox_high_resolution` from the log headers.
    pub fn from_header(header: &BBLHeader) -> Self {
        let mut command_scale = None;
        let mut divisor = 1;
        for line in &header.all_headers {
            let Some((name, value)) = line
                .trim()
                .strip_prefix("H ")
                .and_then(|l| l.split_once(':'))
            else {
                continue;
            };
            match (name.trim(), value.trim().parse::<i32>()) {
                ("rc_command_scale", Ok(v)) if v > 0 => command_scale = Some(v),
                ("blackbox_high_resolution", Ok(v)) if v > 0 => divisor = 10,
                _ => {}
            }
        }
        Self {
            command_scale,
            divisor,
        }
    }

    /// Returns the throttle in the 1000 to 2000 range for a logged `rcCommand[3]`.
    pub fn throttle(&self, raw: i32) -> i16 {
        let value = raw / self.divisor;
        let throttle = match self.command_scale {
            Some(scale) => 1000 + (i64::from(value) * 1000 / i64::from(scale)),
            None => i64::from(value),
        };
        throttle.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
    }
}

/// Resolves the parameters to use: override, else header, else default.
pub fn resolve_current_meter_params(
    header: &BBLHeader,
    overrides: &CurrentMeterParams,
) -> (i16, i16) {
    let (offset, scale) = header_current_meter_params(header);
    (
        overrides.offset.unwrap_or(offset),
        overrides.scale.unwrap_or(scale),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_with(lines: &[&str]) -> BBLHeader {
        BBLHeader {
            all_headers: lines.iter().map(|s| s.to_string()).collect(),
            ..BBLHeader::default()
        }
    }

    #[test]
    fn idle_throttle_yields_offset_current_only() {
        let mut m = VirtualCurrentMeter::new();
        m.update(50, 400, 1000, 1_000_000);
        assert_eq!(m.current_milliamps, 500); // 50 cA * 10
    }

    #[test]
    fn full_throttle_matches_spec_formula() {
        // offset 0, scale 400, throttle 2000: factor = 1000 + 1000*1000/50 = 21000
        // 21000 * 400 / 100 = 84000 mA
        let mut m = VirtualCurrentMeter::new();
        m.update(0, 400, 2000, 1_000_000);
        assert_eq!(m.current_milliamps, 84_000);
    }

    #[test]
    fn energy_skips_first_sample_and_integrates_after() {
        let mut m = VirtualCurrentMeter::new();
        m.update(0, 400, 2000, 1_000_000);
        assert_eq!(m.energy_milliamp_hours, 0.0);
        // 84000 mA for 3.6 s = 84000 * 3.6 / 3600 = 84 mAh
        m.update(0, 400, 2000, 4_600_000);
        assert!((m.energy_milliamp_hours - 84.0).abs() < 1e-9);
    }

    #[test]
    fn extreme_inputs_do_not_panic() {
        let mut m = VirtualCurrentMeter::new();
        m.update(i16::MAX, i16::MAX, i16::MAX, u32::MAX);
        m.update(i16::MIN, i16::MIN, i16::MIN, 5);
    }

    #[test]
    fn header_params_read_current_meter_only() {
        let h = header_with(&["H currentMeter:12,350", "H currentSensor:0,250"]);
        assert_eq!(header_current_meter_params(&h), (12, 350));
        let h = header_with(&["H currentSensor:0,250"]);
        assert_eq!(
            header_current_meter_params(&h),
            (DEFAULT_CURRENT_METER_OFFSET, DEFAULT_CURRENT_METER_SCALE)
        );
        let h = header_with(&["H currentMeter:abc"]);
        assert_eq!(
            header_current_meter_params(&h),
            (DEFAULT_CURRENT_METER_OFFSET, DEFAULT_CURRENT_METER_SCALE)
        );
    }

    #[test]
    fn throttle_scaling_covers_legacy_normalized_and_high_resolution() {
        let legacy = ThrottleScaling::from_header(&header_with(&[]));
        assert_eq!(legacy.throttle(1500), 1500);
        let normalized = ThrottleScaling::from_header(&header_with(&["H rc_command_scale:1000"]));
        assert_eq!(normalized.throttle(0), 1000);
        assert_eq!(normalized.throttle(911), 1911);
        assert_eq!(normalized.throttle(1000), 2000);
        let high_res = ThrottleScaling::from_header(&header_with(&[
            "H rc_command_scale:1000",
            "H blackbox_high_resolution:1",
        ]));
        assert_eq!(high_res.throttle(9110), 1911);
        let off = ThrottleScaling::from_header(&header_with(&["H blackbox_high_resolution:0"]));
        assert_eq!(off.throttle(1500), 1500);
        // Malformed or zero scale falls back to the legacy reading
        let bad = ThrottleScaling::from_header(&header_with(&["H rc_command_scale:0"]));
        assert_eq!(bad.throttle(1500), 1500);
        // Out-of-range raw values clamp instead of overflowing
        assert_eq!(normalized.throttle(i32::MAX), i16::MAX);
    }

    #[test]
    fn overrides_win_over_header() {
        let h = header_with(&["H currentMeter:12,350"]);
        let o = CurrentMeterParams {
            offset: None,
            scale: Some(100),
        };
        assert_eq!(resolve_current_meter_params(&h, &o), (12, 100));
    }
}
