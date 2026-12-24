//! Attitude and heading simulation
//!
//! Estimates roll, pitch and heading from gyro, accelerometer and optional
//! magnetometer samples with the complementary filter of `imu.c` in
//! betaflight/blackbox-tools (`--simulate-imu`). Arithmetic stays in `f32`
//! and keeps the C evaluation order so results match the reference.

use crate::types::BBLHeader;

const GYRO_CMPF_FACTOR: f32 = 600.0;
const GYRO_CMPFM_FACTOR: f32 = 250.0;
const TWO_PI_F32: f32 = (2.0 * std::f64::consts::PI) as f32;

/// Options for the attitude simulation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ImuOptions {
    /// Ignore magnetometer samples and integrate heading from the gyro only
    pub ignore_mag: bool,
    /// Magnetic declination in decimal degrees added to the heading
    pub declination_degrees: f64,
    /// Label the columns `roll (deg), pitch (deg), heading (deg)`
    pub include_degrees_label: bool,
}

/// Converts a `degrees.minutes` declination (for example `-12.58`) to decimal degrees.
pub fn parse_degrees_minutes(value: f64) -> f64 {
    let combined = (value * 100.0).round() as i32;
    let degrees = combined / 100;
    let minutes = combined % 100;
    f64::from(degrees) + f64::from(minutes) / 60.0
}

/// Estimated attitude in radians.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Attitude {
    pub roll: f32,
    pub pitch: f32,
    pub heading: f32,
}

/// Sensor scaling read from the log header.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImuScaling {
    /// Raw accelerometer count for 1 g (`acc_1G`)
    pub acc_1g: u16,
    /// Gyro scale in radians per microsecond per raw count
    pub gyro_scale: f32,
}

impl Default for ImuScaling {
    fn default() -> Self {
        Self {
            acc_1g: 1,
            gyro_scale: 1.0,
        }
    }
}

/// Reads `acc_1G` and `gyro_scale` from the log headers.
///
/// Every firmware except legacy Baseflight logs gyro samples in degrees per
/// second with a `gyro_scale` of 1.0, so the scale becomes radians per
/// microsecond (`scale * pi / 180 * 1e-6`). Betaflight, EmuFlight and INAV all
/// take this path. With `blackbox_high_resolution` the firmware logs gyro
/// samples ten times larger, so the scale shrinks by ten.
pub fn imu_scaling_from_header(header: &BBLHeader) -> ImuScaling {
    let mut scaling = ImuScaling::default();
    let mut raw_gyro_scale = None;
    let mut legacy_scale = false;
    let mut high_resolution = false;
    for line in &header.all_headers {
        let Some((name, value)) = line
            .trim()
            .strip_prefix("H ")
            .and_then(|l| l.split_once(':'))
        else {
            continue;
        };
        let value = value.trim();
        match name.trim() {
            "acc_1G" => {
                if let Ok(v) = value.parse::<i32>() {
                    scaling.acc_1g = v as u16;
                }
            }
            "gyro.scale" | "gyro_scale" => {
                let digits = value.trim_start_matches("0x").trim_start_matches("0X");
                if let Ok(bits) = u32::from_str_radix(digits, 16) {
                    raw_gyro_scale = Some(f32::from_bits(bits));
                }
            }
            "Firmware type" => legacy_scale = value.eq_ignore_ascii_case("Baseflight"),
            "blackbox_high_resolution" => {
                high_resolution = value.parse::<i32>().is_ok_and(|v| v > 0);
            }
            _ => {}
        }
    }
    if let Some(scale) = raw_gyro_scale {
        let converted = if legacy_scale {
            scale
        } else {
            (f64::from(scale) * (std::f64::consts::PI / 180.0) * 0.000001) as f32
        };
        scaling.gyro_scale = if high_resolution {
            converted / 10.0
        } else {
            converted
        };
    }
    scaling
}

#[derive(Debug, Clone, Copy, Default)]
struct Vec3 {
    x: f32,
    y: f32,
    z: f32,
}

impl Vec3 {
    fn a(&self, axis: usize) -> f32 {
        [self.x, self.y, self.z][axis]
    }

    fn set(&mut self, axis: usize, value: f32) {
        match axis {
            0 => self.x = value,
            1 => self.y = value,
            _ => self.z = value,
        }
    }
}

fn rotate_vector(v: &mut Vec3, delta: &[f32; 3]) {
    let v_tmp = *v;

    let cosx = delta[0].cos();
    let sinx = delta[0].sin();
    let cosy = delta[1].cos();
    let siny = delta[1].sin();
    let cosz = delta[2].cos();
    let sinz = delta[2].sin();

    let coszcosx = cosz * cosx;
    let sinzcosx = sinz * cosx;
    let coszsinx = sinx * cosz;
    let sinzsinx = sinx * sinz;

    let m00 = cosz * cosy;
    let m01 = -cosy * sinz;
    let m02 = siny;
    let m10 = sinzcosx + (coszsinx * siny);
    let m11 = coszcosx - (sinzsinx * siny);
    let m12 = -sinx * cosy;
    let m20 = sinzsinx - (coszcosx * siny);
    let m21 = coszsinx + (sinzcosx * siny);
    let m22 = cosy * cosx;

    v.x = v_tmp.x * m00 + v_tmp.y * m10 + v_tmp.z * m20;
    v.y = v_tmp.x * m01 + v_tmp.y * m11 + v_tmp.z * m21;
    v.z = v_tmp.x * m02 + v_tmp.y * m12 + v_tmp.z * m22;
}

fn normalize_vector(v: &mut Vec3) {
    let length = (v.x * v.x + v.y * v.y + v.z * v.z).sqrt();
    if length != 0.0 {
        v.x /= length;
        v.y /= length;
        v.z /= length;
    }
}

fn calculate_heading(vec: &Vec3, roll: f32, pitch: f32, declination: f32) -> f32 {
    let cosine_roll = roll.cos();
    let sine_roll = roll.sin();
    let cosine_pitch = pitch.cos();
    let sine_pitch = pitch.sin();
    let xh =
        vec.x * cosine_pitch + vec.y * sine_roll * sine_pitch + vec.z * sine_pitch * cosine_roll;
    let yh = vec.y * cosine_roll - vec.z * sine_roll;
    let mut hd = yh.atan2(xh) + declination;
    if hd < 0.0 {
        hd += TWO_PI_F32;
    }
    hd
}

/// Complementary-filter attitude estimator.
#[derive(Debug, Clone)]
pub struct ImuEstimator {
    est_g: Vec3,
    est_m: Vec3,
    est_n: Vec3,
    previous_time: u32,
    declination: f32,
}

impl ImuEstimator {
    /// Creates an estimator with the given magnetic declination in decimal degrees.
    ///
    /// The gravity and magnetometer references start at zero so the first
    /// filtered sample is a scalar multiple of the real sensor sample; the
    /// gyro-only heading reference starts as the unit X vector.
    pub fn new(declination_degrees: f64) -> Self {
        Self {
            est_g: Vec3::default(),
            est_m: Vec3::default(),
            est_n: Vec3 {
                x: 1.0,
                y: 0.0,
                z: 0.0,
            },
            previous_time: 0,
            declination: (declination_degrees * (std::f64::consts::PI / 180.0)) as f32,
        }
    }

    /// Updates the estimate from one main frame.
    ///
    /// `time_us` is the frame time truncated to 32 bits. Pass `None` for `mag`
    /// to estimate heading from the gyro only. A zero `scaling.acc_1g` makes the
    /// accelerometer magnitude 0, so the accelerometer never corrects the estimate.
    pub fn update(
        &mut self,
        gyro: [i16; 3],
        acc: [i16; 3],
        mag: Option<[i16; 3]>,
        time_us: u32,
        scaling: &ImuScaling,
    ) -> Attitude {
        let delta_time = if self.previous_time == 0 {
            1
        } else {
            time_us.wrapping_sub(self.previous_time)
        };
        let scale = delta_time as f32 * scaling.gyro_scale;
        self.previous_time = time_us;

        let mut delta_gyro_angle = [0f32; 3];
        let mut acc_mag: i32 = 0;
        for axis in 0..3 {
            delta_gyro_angle[axis] = f32::from(gyro[axis]) * scale;
            acc_mag = acc_mag.wrapping_add(i32::from(acc[axis]).wrapping_mul(i32::from(acc[axis])));
        }
        let one_g = i32::from(scaling.acc_1g);
        acc_mag = acc_mag
            .wrapping_mul(100)
            .checked_div(one_g.wrapping_mul(one_g))
            .unwrap_or(0);

        rotate_vector(&mut self.est_g, &delta_gyro_angle);

        // Skip the accelerometer correction when its magnitude is far from 1 g
        let acc_mag_u16 = acc_mag as u16;
        if 72 < acc_mag_u16 && acc_mag_u16 < 133 {
            let inv = 1.0f32 / (GYRO_CMPF_FACTOR + 1.0f32);
            for (axis, sample) in acc.iter().enumerate() {
                let value = (self.est_g.a(axis) * GYRO_CMPF_FACTOR + f32::from(*sample)) * inv;
                self.est_g.set(axis, value);
            }
        }

        let roll = self.est_g.y.atan2(self.est_g.z);
        let pitch = (-self.est_g.x)
            .atan2((self.est_g.y * self.est_g.y + self.est_g.z * self.est_g.z).sqrt());

        let heading = if let Some(mag) = mag {
            rotate_vector(&mut self.est_m, &delta_gyro_angle);
            let inv = 1.0f32 / (GYRO_CMPFM_FACTOR + 1.0f32);
            for (axis, sample) in mag.iter().enumerate() {
                let value = (self.est_m.a(axis) * GYRO_CMPFM_FACTOR + f32::from(*sample)) * inv;
                self.est_m.set(axis, value);
            }
            calculate_heading(&self.est_m, roll, pitch, self.declination)
        } else {
            rotate_vector(&mut self.est_n, &delta_gyro_angle);
            normalize_vector(&mut self.est_n);
            calculate_heading(&self.est_n, roll, pitch, self.declination)
        };

        Attitude {
            roll,
            pitch,
            heading,
        }
    }
}

/// Radians to degrees with the C evaluation order: `float * 180` then `/ M_PI` in double.
pub fn radians_to_degrees(radians: f32) -> f64 {
    f64::from(radians * 180.0f32) / std::f64::consts::PI
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE_G: ImuScaling = ImuScaling {
        acc_1g: 2048,
        gyro_scale: 0.0,
    };

    #[test]
    fn level_still_sensor_gives_zero_roll_and_pitch_immediately() {
        let mut imu = ImuEstimator::new(0.0);
        let a = imu.update([0; 3], [0, 0, 2048], None, 1_000, &ONE_G);
        assert_eq!(a.roll, 0.0);
        assert_eq!(a.pitch, 0.0);
    }

    #[test]
    fn tilted_accelerometer_gives_matching_roll_from_first_frame() {
        // 1 g split equally between Y and Z: roll = atan2(1, 1) = 45 degrees
        let mut imu = ImuEstimator::new(0.0);
        let a = imu.update([0; 3], [0, 1448, 1448], None, 1_000, &ONE_G);
        assert!((radians_to_degrees(a.roll) - 45.0).abs() < 0.01);
    }

    #[test]
    fn magnetometer_heading_is_correct_from_first_frame() {
        // Level, field along +Y: heading = atan2(Yh, Xh) = 90 degrees
        let mut imu = ImuEstimator::new(0.0);
        let a = imu.update([0; 3], [0, 0, 2048], Some([0, 100, 0]), 1_000, &ONE_G);
        assert!((radians_to_degrees(a.heading) - 90.0).abs() < 0.01);
    }

    #[test]
    fn declination_shifts_heading_and_wraps_negative_to_positive() {
        let mut imu = ImuEstimator::new(-10.0);
        let a = imu.update([0; 3], [0, 0, 2048], Some([100, 0, 0]), 1_000, &ONE_G);
        // atan2(0, 100) = 0, minus 10 degrees wraps to 350
        assert!((radians_to_degrees(a.heading) - 350.0).abs() < 0.01);
    }

    #[test]
    fn extreme_inputs_do_not_panic() {
        let mut imu = ImuEstimator::new(0.0);
        let s = ImuScaling {
            acc_1g: u16::MAX,
            gyro_scale: f32::MAX,
        };
        imu.update(
            [i16::MAX; 3],
            [i16::MIN; 3],
            Some([i16::MAX; 3]),
            u32::MAX,
            &s,
        );
        imu.update([i16::MIN; 3], [i16::MAX; 3], None, 5, &s);
    }

    #[test]
    fn degrees_minutes_parse_matches_reference() {
        assert!((parse_degrees_minutes(-12.58) - (-12.0 - 58.0 / 60.0)).abs() < 1e-12);
        assert!((parse_degrees_minutes(5.30) - 5.5).abs() < 1e-12);
    }

    fn header_with(lines: &[&str]) -> BBLHeader {
        BBLHeader {
            all_headers: lines.iter().map(|s| s.to_string()).collect(),
            ..BBLHeader::default()
        }
    }

    #[test]
    fn scaling_converts_degrees_per_second_for_every_modern_firmware() {
        // 0x3f800000 = 1.0; result is radians per microsecond per raw count
        let expected = std::f64::consts::PI / 180.0 * 1e-6;
        for firmware in ["Cleanflight", "Betaflight"] {
            let h = header_with(&[
                &format!("H Firmware type:{firmware}"),
                "H gyro_scale:0x3f800000",
                "H acc_1G:2048",
            ]);
            let s = imu_scaling_from_header(&h);
            assert_eq!(s.acc_1g, 2048);
            assert!(
                (f64::from(s.gyro_scale) - expected).abs() < 1e-14,
                "{firmware}"
            );
        }
    }

    #[test]
    fn scaling_divides_by_ten_for_high_resolution_logs() {
        let h = header_with(&[
            "H Firmware type:Betaflight",
            "H gyro_scale:0x3f800000",
            "H blackbox_high_resolution:1",
        ]);
        let expected = std::f64::consts::PI / 180.0 * 1e-6 / 10.0;
        assert!((f64::from(imu_scaling_from_header(&h).gyro_scale) - expected).abs() < 1e-15);
        let off = header_with(&[
            "H Firmware type:Betaflight",
            "H gyro_scale:0x3f800000",
            "H blackbox_high_resolution:0",
        ]);
        assert!(f64::from(imu_scaling_from_header(&off).gyro_scale) > expected * 5.0);
    }

    #[test]
    fn scaling_keeps_legacy_scale_and_defaults() {
        let h = header_with(&["H Firmware type:Baseflight", "H gyro_scale:0x3f800000"]);
        assert_eq!(imu_scaling_from_header(&h).gyro_scale, 1.0);
        assert_eq!(
            imu_scaling_from_header(&header_with(&[])),
            ImuScaling::default()
        );
    }
}
