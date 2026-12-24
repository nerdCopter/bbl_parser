//! Export functionality for BBL data
//!
//! Contains functions for exporting parsed BBL data to various formats
//! including CSV, GPX, and Event files.

use crate::conversion::*;
#[cfg(feature = "csv")]
use crate::current_meter::{
    resolve_current_meter_params, CurrentMeterParams, ThrottleScaling, VirtualCurrentMeter,
};
#[cfg(feature = "csv")]
use crate::imu::{imu_scaling_from_header, radians_to_degrees, ImuEstimator, ImuOptions};
use crate::types::*;
#[cfg(feature = "csv")]
use anyhow::Context;
use anyhow::Result;
#[cfg(feature = "csv")]
use std::collections::HashMap;
use std::fs::File;
#[cfg(feature = "csv")]
use std::io::BufWriter;
use std::io::Write;
use std::path::Path;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Export options for various output formats
///
/// Controls which export formats are generated and where files are written.
///
/// # Fields
/// - `csv`: Export flight data to CSV format (requires `csv` feature)
/// - `gpx`: Export GPS coordinates to GPX format for mapping
/// - `event`: Export events to JSON format
/// - `output_dir`: Optional custom output directory (defaults to input file's parent directory)
/// - `force_export`: Skip all filtering heuristics and always export
///
/// # Examples
/// ```rust
/// use bbl_parser::ExportOptions;
///
/// // Export everything to CSV with default location
/// let opts = ExportOptions {
///     csv: true,
///     gpx: false,
///     event: false,
///     output_dir: None,
///     force_export: false,
/// };
/// ```
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExportOptions {
    /// Enable CSV export of flight data
    pub csv: bool,
    /// Enable GPX export of GPS coordinates
    pub gpx: bool,
    /// Enable JSON export of flight events
    pub event: bool,
    /// Optional custom output directory (defaults to input file parent)
    pub output_dir: Option<String>,
    /// If true, export all logs without applying filtering heuristics
    pub force_export: bool,
}

/// Optional derived CSV columns, off by default.
///
/// Mirrors the `blackbox_decode` simulation flags. Assign fields on a
/// `SimulationOptions::default()`; new simulations may add fields.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct SimulationOptions {
    /// Add `currentVirtual (A)` and `energyCumulativeVirtual (mAh)` columns,
    /// estimated from `rcCommand[3]`. `None` leaves them out.
    #[cfg(feature = "csv")]
    pub current_meter: Option<CurrentMeterParams>,
    /// Add `roll`, `pitch` and `heading` columns (degrees) estimated from gyro,
    /// accelerometer and magnetometer fields. `None` leaves them out. A log
    /// without gyro or accelerometer fields gets no columns.
    #[cfg(feature = "csv")]
    pub imu: Option<ImuOptions>,
}

/// Main-frame field names that feed the attitude simulation.
#[cfg(feature = "csv")]
struct ImuKeys {
    gyro: [String; 3],
    acc: [String; 3],
    mag: Option<[String; 3]>,
}

#[cfg(feature = "csv")]
fn imu_keys(header: &BBLHeader) -> Option<ImuKeys> {
    let names = &header.i_frame_def.field_names;
    let last_match = |candidates: [String; 2]| -> Option<String> {
        names
            .iter()
            .rev()
            .map(|n| n.trim())
            .find(|n| candidates.iter().any(|c| c == n))
            .map(str::to_string)
    };
    let triple = |prefixes: &[&str]| -> Option<[String; 3]> {
        let mut out: [String; 3] = Default::default();
        for (axis, slot) in out.iter_mut().enumerate() {
            let a = format!("{}[{axis}]", prefixes[0]);
            let b = format!("{}[{axis}]", prefixes.get(1).unwrap_or(&prefixes[0]));
            *slot = last_match([a, b])?;
        }
        Some(out)
    };
    Some(ImuKeys {
        gyro: triple(&["gyroADC", "gyroData"])?,
        acc: triple(&["accSmooth"])?,
        mag: triple(&["magADC"]),
    })
}

/// Result of an export operation, containing paths of all files that were created.
///
/// Any path that is `None` indicates that export format was not requested, no data
/// was available for export (e.g., empty GPS coordinates for GPX export), or the
/// log was skipped by `should_skip_export` filtering heuristics.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExportReport {
    /// Path to the main CSV data file (None if CSV export was not performed)
    pub csv_path: Option<std::path::PathBuf>,
    /// Path to the CSV headers file (None if CSV export was not performed)
    pub headers_path: Option<std::path::PathBuf>,
    /// Path to the GPX file (None if GPX export was not performed or GPS data was empty)
    pub gpx_path: Option<std::path::PathBuf>,
    /// Path to the event JSON file (None if event export was not performed or no events were found)
    pub event_path: Option<std::path::PathBuf>,
    /// Reason the CSV export was skipped by `should_skip_export` filtering (None if not skipped)
    pub skip_reason: Option<String>,
}

/// Extract the base filename from an input path with consistent fallback.
/// Used by all export functions and path computation helpers to ensure
/// consistent naming across CSV, GPX, and event exports.
///
/// Always returns "blackbox" as fallback for missing or non-UTF-8 filenames,
/// ensuring compute_export_paths() predictions match actual export filenames.
fn extract_base_name(input_path: &Path) -> &str {
    input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("blackbox")
}

/// Sanitize a `base_name_override` value for safe use in file path construction.
/// Returns the final path component only, preventing directory traversal via `../`
/// segments or absolute paths. Returns `None` if the value is empty or ends in `..`.
fn sanitize_base_name_override(base_name_override: Option<&str>) -> Option<&str> {
    let raw = base_name_override?;
    Path::new(raw).file_name().and_then(|s| s.to_str())
}

/// Return a human-readable vendor name for a known filename prefix.
/// Falls back to `"Unknown"` for unrecognised prefixes.
pub fn vendor_name_for_prefix(prefix: &str) -> &'static str {
    match prefix {
        "EMUF_" => "EmuFlight",
        "BTFL_" => "Betaflight",
        "INAV_" => "iNav",
        "QUIC_" => "Quicksilver",
        _ => "Unknown",
    }
}

/// Known firmware vendor filename prefixes mapped to their revision keywords.
/// To add a new firmware: append `("PREFIX_", "keyword")` where keyword is a
/// lowercase substring of that firmware's `H Firmware revision:` header value.
/// For forks that share a base firmware's revision string, add an entry here
/// for filename detection and add a corresponding entry to `FORK_REVISION_MAP`.
const KNOWN_FIRMWARE_PREFIXES: &[(&str, &str)] = &[
    ("EMUF_", "emuflight"),
    ("BTFL_", "betaflight"),
    ("INAV_", "inav"),
    ("QUIC_", "quicksilver"), // Quicksilver; see FORK_REVISION_MAP for rename exemption
];

/// Fork firmware prefixes that intentionally report another vendor's revision string.
/// Sessions in files with these prefixes are NOT renamed even when the revision string
/// maps to a different canonical prefix — the mismatch is by design.
///
/// Each entry is `(file_prefix, reported_canonical_prefix)`.
/// To add a fork: append `("FORK_", "BASE_")` where BASE_ is what
/// `firmware_prefix_for_revision` returns for that fork's revision headers.
const FORK_REVISION_MAP: &[(&str, &str)] = &[
    // Quicksilver writes Betaflight revision headers for Blackbox Explorer compatibility.
    ("QUIC_", "BTFL_"),
];

/// Return the canonical filename prefix for a firmware revision string (e.g. `"BTFL_"`),
/// or `None` if the vendor is not recognised.
pub fn firmware_prefix_for_revision(revision: &str) -> Option<&'static str> {
    let rev_lower = revision.trim().to_lowercase();
    for &(prefix, keyword) in KNOWN_FIRMWARE_PREFIXES {
        if rev_lower.contains(keyword) {
            return Some(prefix);
        }
    }
    None
}

fn detect_bbl_filename_prefix(stem: &str) -> Option<&'static str> {
    KNOWN_FIRMWARE_PREFIXES
        .iter()
        .find(|&&(prefix, _)| stem.starts_with(prefix))
        .map(|&(prefix, _)| prefix)
}

/// Compute a corrected base name for a session whose firmware vendor differs from
/// the BBL filename prefix.  Returns `Some(corrected_stem)` when a replacement is
/// needed; `None` when the vendors match, either is unrecognised, or the file prefix
/// is a known fork that intentionally uses a different base firmware's revision string.
///
/// # Examples
/// - `EMUF_BLACKBOX_LOG_...BBL` + `EmuFlight 0.4.3`          → `None` (matches)
/// - `EMUF_BLACKBOX_LOG_...BBL` + `Betaflight 2025.12.0-beta` → `Some("BTFL_BLACKBOX_LOG_...")`
/// - `QUIC_Twiglet_...BFL`      + `Betaflight 4.3.0`          → `None` (fork exemption)
pub fn corrected_session_base_name(bbl_path: &Path, firmware_revision: &str) -> Option<String> {
    let stem = bbl_path.file_stem()?.to_str()?;
    let bbl_prefix = detect_bbl_filename_prefix(stem)?;
    let session_prefix = firmware_prefix_for_revision(firmware_revision)?;
    if bbl_prefix == session_prefix {
        return None;
    }
    // Known fork: the revision mismatch is by design — do not rename
    if FORK_REVISION_MAP
        .iter()
        .any(|&(fp, bp)| fp == bbl_prefix && bp == session_prefix)
    {
        return None;
    }
    Some(format!("{}{}", session_prefix, &stem[bbl_prefix.len()..]))
}

/// Helper to compute export file paths with consistent naming across all export types.
/// Ensures CLI status messages match actual filenames written by export functions.
///
/// # Arguments
/// * `input_path` - Path to the input BBL file (used to extract base filename)
/// * `export_options` - Export configuration with optional output directory
/// * `log_number` - 1-based log number (for .NN suffix when multiple logs)
/// * `total_logs` - Total number of logs in the file
/// * `base_name_override` - Optional replacement stem (e.g. from `corrected_session_base_name`)
///
/// # Returns
/// Tuple of (csv_path, headers_path, gpx_path, event_path) using consistent naming
pub fn compute_export_paths(
    input_path: &Path,
    export_options: &ExportOptions,
    log_number: usize,
    total_logs: usize,
    base_name_override: Option<&str>,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let base_name = sanitize_base_name_override(base_name_override)
        .unwrap_or_else(|| extract_base_name(input_path));

    let output_dir = if let Some(ref dir) = export_options.output_dir {
        std::path::Path::new(dir)
    } else {
        input_path.parent().unwrap_or(std::path::Path::new("."))
    };

    let log_suffix = if total_logs > 1 {
        format!(".{:02}", log_number)
    } else {
        String::new()
    };

    let csv_path = output_dir.join(format!("{}{}.csv", base_name, log_suffix));
    let headers_path = output_dir.join(format!("{}{}.headers.csv", base_name, log_suffix));
    let gpx_path = output_dir.join(format!("{}{}.gps.gpx", base_name, log_suffix));
    let event_path = output_dir.join(format!("{}{}.event", base_name, log_suffix));

    (csv_path, headers_path, gpx_path, event_path)
}

/// Pre-computed CSV field mapping for performance
#[cfg(feature = "csv")]
#[derive(Debug)]
struct CsvFieldMap {
    field_name_to_lookup: Vec<(String, String)>, // (csv_name, lookup_name)
}

#[cfg(feature = "csv")]
impl CsvFieldMap {
    fn new(header: &BBLHeader, simulation: &SimulationOptions) -> Self {
        let mut field_name_to_lookup = Vec::new();

        // I frame fields
        for field_name in &header.i_frame_def.field_names {
            let trimmed = field_name.trim();
            let csv_name = if trimmed == "time" {
                "time (us)".to_string()
            } else if trimmed == "vbatLatest" {
                "vbatLatest (V)".to_string()
            } else if trimmed == "amperageLatest" {
                "amperageLatest (A)".to_string()
            } else {
                trimmed.to_string()
            };

            field_name_to_lookup.push((csv_name.clone(), trimmed.to_string()));
        }

        if simulation.imu.is_some() && imu_keys(header).is_some() {
            let label = if simulation.imu.is_some_and(|o| o.include_degrees_label) {
                " (deg)"
            } else {
                ""
            };
            for axis in ["roll", "pitch", "heading"] {
                field_name_to_lookup.push((format!("{axis}{label}"), format!("#imu_{axis}")));
            }
        }

        // Add computed fields IMMEDIATELY after I frame fields (like blackbox_decode does)
        if field_name_to_lookup
            .iter()
            .any(|(_, lookup)| lookup == "amperageLatest")
        {
            field_name_to_lookup.push(("energyCumulative (mAh)".to_string(), "".to_string()));
        }

        if simulation.current_meter.is_some() {
            field_name_to_lookup.push(("currentVirtual (A)".to_string(), "".to_string()));
            field_name_to_lookup
                .push(("energyCumulativeVirtual (mAh)".to_string(), "".to_string()));
        }

        // S frame fields (with flag formatting)
        for field_name in &header.s_frame_def.field_names {
            let trimmed = field_name.trim();
            if trimmed == "time" {
                continue;
            } // Skip duplicate

            let csv_name = if trimmed.contains("Flag") || trimmed == "failsafePhase" {
                format!("{trimmed} (flags)")
            } else {
                trimmed.to_string()
            };

            field_name_to_lookup.push((csv_name.clone(), trimmed.to_string()));
        }

        Self {
            field_name_to_lookup,
        }
    }
}

/// Export BBL log to CSV format
///
/// Applies the same low-value-flight filtering heuristics as the CLI
/// (see [`crate::filters::should_skip_export`]), gated by
/// `export_options.force_export`. A skipped log returns an `ExportReport`
/// with all paths `None` and `skip_reason` set, rather than an error.
///
/// # Returns
/// An `ExportReport` containing paths to the CSV and headers files that were created,
/// or an error if the export failed.
#[cfg(feature = "csv")]
pub fn export_to_csv(
    log: &BBLLog,
    input_path: &Path,
    export_options: &ExportOptions,
    base_name_override: Option<&str>,
) -> Result<ExportReport> {
    export_to_csv_with_simulation(
        log,
        input_path,
        export_options,
        base_name_override,
        &SimulationOptions::default(),
    )
}

/// Export BBL log to CSV format with optional simulated columns.
///
/// Behaves like [`export_to_csv`]; `simulation` adds the columns it enables.
#[cfg(feature = "csv")]
pub fn export_to_csv_with_simulation(
    log: &BBLLog,
    input_path: &Path,
    export_options: &ExportOptions,
    base_name_override: Option<&str>,
    simulation: &SimulationOptions,
) -> Result<ExportReport> {
    let (should_skip, reason) =
        crate::filters::should_skip_export(log, export_options.force_export);
    if should_skip {
        return Ok(ExportReport {
            skip_reason: Some(reason),
            ..ExportReport::default()
        });
    }

    let base_name = sanitize_base_name_override(base_name_override)
        .unwrap_or_else(|| extract_base_name(input_path));

    let output_dir = if let Some(ref dir) = export_options.output_dir {
        Path::new(dir)
    } else {
        input_path.parent().unwrap_or(Path::new("."))
    };

    // Create output directory if it doesn't exist
    if !output_dir.exists() {
        std::fs::create_dir_all(output_dir)?;
    }

    let log_suffix = if log.total_logs > 1 {
        format!(".{:02}", log.log_number)
    } else {
        "".to_string()
    };

    // Export plaintext headers to separate CSV
    let header_csv_path = output_dir.join(format!("{base_name}{log_suffix}.headers.csv"));
    export_headers_to_csv(&log.header, &header_csv_path)?;

    // Export flight data (I, P, S frames) to main CSV
    let flight_csv_path = output_dir.join(format!("{base_name}{log_suffix}.csv"));
    export_flight_data_to_csv(log, &flight_csv_path, simulation)?;

    Ok(ExportReport {
        csv_path: Some(flight_csv_path),
        headers_path: Some(header_csv_path),
        gpx_path: None,
        event_path: None,
        skip_reason: None,
    })
}

/// Export headers to CSV file
#[cfg(feature = "csv")]
fn export_headers_to_csv(header: &BBLHeader, output_path: &Path) -> Result<()> {
    let file = File::create(output_path)
        .with_context(|| format!("Failed to create headers CSV file: {output_path:?}"))?;
    let mut writer = BufWriter::new(file);

    // Write CSV header
    writeln!(writer, "Field,Value")?;

    // Parse and write all header lines
    for header_line in &header.all_headers {
        if let Some(content) = header_line.strip_prefix("H ") {
            // Remove "H " prefix and find the colon separator
            if let Some(colon_pos) = content.find(':') {
                let field_name = content[..colon_pos].trim();
                let field_value = content[colon_pos + 1..].trim();

                // Escape commas in values by wrapping in quotes
                let escaped_value = if field_value.contains(',') {
                    format!("\"{}\"", field_value.replace('"', "\"\""))
                } else {
                    field_value.to_string()
                };

                writeln!(writer, "{field_name},{escaped_value}")?;
            }
        }
    }

    writer
        .flush()
        .with_context(|| format!("Failed to flush headers CSV file: {output_path:?}"))?;

    Ok(())
}

/// Export flight data to CSV file
#[cfg(feature = "csv")]
fn export_flight_data_to_csv(
    log: &BBLLog,
    output_path: &Path,
    simulation: &SimulationOptions,
) -> Result<()> {
    let file = File::create(output_path)
        .with_context(|| format!("Failed to create flight data CSV file: {output_path:?}"))?;
    let mut writer = BufWriter::new(file);

    // Build optimized field mapping
    let csv_map = CsvFieldMap::new(&log.header, simulation);
    let field_names: Vec<String> = csv_map
        .field_name_to_lookup
        .iter()
        .map(|(csv_name, _)| csv_name.clone())
        .collect();

    // Collect all I and P frames in chronological order
    let mut all_frames: Vec<(u64, char, &DecodedFrame)> = Vec::new();

    // Use log.frames which contains all parsed frames
    for frame in &log.frames {
        if frame.frame_type == 'I' || frame.frame_type == 'P' {
            all_frames.push((frame.timestamp_us, frame.frame_type, frame));
        }
    }

    // Sort by timestamp
    all_frames.sort_by_key(|(timestamp, _, _)| *timestamp);

    if all_frames.is_empty() {
        return Ok(()); // No data to export
    }

    // Write field names header
    for (i, field_name) in field_names.iter().enumerate() {
        if i > 0 {
            write!(writer, ", ")?;
        }
        write!(writer, "{field_name}")?;
    }
    writeln!(writer)?;

    // Optimized CSV writing with pre-computed mappings
    let mut cumulative_energy_mah = 0f32;
    let mut virtual_meter = VirtualCurrentMeter::new();
    let throttle_scaling = ThrottleScaling::from_header(&log.header);
    let imu_scaling = imu_scaling_from_header(&log.header);
    let imu_setup = match (simulation.imu, imu_keys(&log.header)) {
        (Some(options), Some(keys)) => {
            if imu_scaling.acc_1g == 0 {
                anyhow::bail!("Cannot simulate the IMU because acc_1G is 0");
            }
            let estimator = ImuEstimator::new(options.declination_degrees);
            Some((options, keys, estimator))
        }
        (Some(_), None) => {
            eprintln!("Can't simulate the IMU because accelerometer or gyroscope data is missing");
            None
        }
        _ => None,
    };
    let mut imu_setup = imu_setup;
    let mut attitude = crate::imu::Attitude::default();
    let virtual_params = simulation
        .current_meter
        .as_ref()
        .map(|overrides| resolve_current_meter_params(&log.header, overrides));
    let mut last_timestamp_us = 0u64;
    let mut latest_s_frame_data: HashMap<String, i32> = HashMap::new();

    for (output_iteration, (timestamp, frame_type, frame)) in all_frames.iter().enumerate() {
        // Update latest S-frame data if this is an S frame
        if *frame_type == 'S' {
            for (key, value) in &frame.data {
                latest_s_frame_data.insert(key.clone(), *value);
            }
        }

        // Calculate energyCumulative for this frame
        if let Some(current_raw) = frame.data.get("amperageLatest").copied() {
            if last_timestamp_us > 0 && *timestamp > last_timestamp_us {
                let time_delta_hours = (*timestamp - last_timestamp_us) as f32 / 3_600_000_000.0;
                let current_amps = convert_amperage_to_amps(current_raw);
                cumulative_energy_mah += current_amps * time_delta_hours * 1000.0;
            }
            last_timestamp_us = *timestamp;
        }

        if let Some((options, keys, estimator)) = imu_setup.as_mut() {
            let read = |key: &String| frame.data.get(key).copied().unwrap_or(0) as i16;
            let gyro = [
                read(&keys.gyro[0]),
                read(&keys.gyro[1]),
                read(&keys.gyro[2]),
            ];
            let acc = [read(&keys.acc[0]), read(&keys.acc[1]), read(&keys.acc[2])];
            let mag = match (&keys.mag, options.ignore_mag) {
                (Some(m), false) => Some([read(&m[0]), read(&m[1]), read(&m[2])]),
                _ => None,
            };
            attitude = estimator.update(gyro, acc, mag, *timestamp as u32, &imu_scaling);
        }

        if let Some((offset, scale)) = virtual_params {
            // Frames without rcCommand[3] leave the estimate unchanged
            if let Some(throttle) = frame.data.get("rcCommand[3]").copied() {
                virtual_meter.update(
                    offset,
                    scale,
                    throttle_scaling.throttle(throttle),
                    *timestamp as u32,
                );
            }
        }

        // Write data row using optimized field mapping
        for (i, (csv_name, lookup_name)) in csv_map.field_name_to_lookup.iter().enumerate() {
            if i > 0 {
                write!(writer, ", ")?;
            }

            // Fast path for special fields using pre-computed indices
            if let Some(axis) = lookup_name.strip_prefix("#imu_") {
                let radians = match axis {
                    "roll" => attitude.roll,
                    "pitch" => attitude.pitch,
                    _ => attitude.heading,
                };
                write!(writer, "{:.2}", radians_to_degrees(radians))?;
            } else if csv_name == "time (us)" {
                write!(writer, "{}", *timestamp as i32)?;
            } else if csv_name == "loopIteration" {
                let value = frame
                    .data
                    .get("loopIteration")
                    .copied()
                    .unwrap_or(output_iteration as i32);
                write!(writer, "{value:4}")?;
            } else if csv_name == "vbatLatest (V)" {
                let raw_value = frame.data.get("vbatLatest").copied().unwrap_or(0);
                write!(
                    writer,
                    "{:4.1}",
                    convert_vbat_to_volts(raw_value, &log.header.firmware_revision)
                )?;
            } else if csv_name == "amperageLatest (A)" {
                let raw_value = frame.data.get("amperageLatest").copied().unwrap_or(0);
                write!(writer, "{:4.2}", convert_amperage_to_amps(raw_value))?;
            } else if csv_name == "energyCumulative (mAh)" {
                write!(writer, "{:5}", cumulative_energy_mah as i32)?;
            } else if csv_name == "currentVirtual (A)" {
                write!(
                    writer,
                    "{:.3}",
                    f64::from(virtual_meter.current_milliamps) / 1000.0
                )?;
            } else if csv_name == "energyCumulativeVirtual (mAh)" {
                write!(
                    writer,
                    "{}",
                    virtual_meter.energy_milliamp_hours.round() as i32
                )?;
            } else if csv_name.ends_with(" (flags)") {
                // Handle flag fields - output text values like blackbox_decode.c
                let raw_value = frame
                    .data
                    .get(lookup_name)
                    .copied()
                    .or_else(|| latest_s_frame_data.get(lookup_name).copied())
                    .unwrap_or(0);

                let formatted = if lookup_name == "flightModeFlags" {
                    format_flight_mode_flags(raw_value)
                } else if lookup_name == "stateFlags" {
                    format_state_flags(raw_value)
                } else if lookup_name == "failsafePhase" {
                    format_failsafe_phase(raw_value)
                } else {
                    raw_value.to_string()
                };
                write!(writer, "{formatted}")?;
            } else {
                // Regular field lookup with S-frame fallback
                let value = frame
                    .data
                    .get(lookup_name)
                    .copied()
                    .or_else(|| latest_s_frame_data.get(lookup_name).copied())
                    .unwrap_or(0);
                write!(writer, "{value:4}")?;
            }
        }
        writeln!(writer)?;
    }

    writer
        .flush()
        .with_context(|| format!("Failed to flush flight data CSV file: {output_path:?}"))?;

    Ok(())
}

/// Export GPS data to GPX format
///
/// # Arguments
/// * `input_path` - Path to the input BBL file (used for output naming)
/// * `log_index` - Index of the current log (0-based)
/// * `total_logs` - Total number of logs in the file
/// * `gps_coordinates` - GPS coordinate data to export
/// * `home_coordinates` - Home coordinates from H frames (used for home waypoint marker)
/// * `export_options` - Export configuration options
/// * `log_start_datetime` - Optional log start datetime from header for accurate timestamps
///
/// # Features
/// When home coordinates are available, adds a home position waypoint to the GPX file.
/// This provides a visual reference point in GPS mapping tools.
///
/// # Performance Notes
/// For very large GPS traces, the `log_start_datetime` is parsed via `generate_gpx_timestamp()`
/// on each trackpoint. Future optimization: consider caching the parsed base epoch once per log
/// to avoid repeated parsing overhead when exporting thousands of GPS points.
#[allow(clippy::too_many_arguments)]
pub fn export_to_gpx(
    input_path: &Path,
    log_index: usize,
    total_logs: usize,
    gps_coordinates: &[GpsCoordinate],
    home_coordinates: &[GpsHomeCoordinate],
    export_options: &ExportOptions,
    log_start_datetime: Option<&str>,
    base_name_override: Option<&str>,
) -> Result<ExportReport> {
    if gps_coordinates.is_empty() {
        return Ok(ExportReport::default());
    }

    // Use compute_export_paths to ensure consistent naming with CSV exports
    let (_, _, gpx_path, _) = compute_export_paths(
        input_path,
        export_options,
        log_index + 1,
        total_logs,
        base_name_override,
    );

    // Create output directory if it doesn't exist (match export_to_csv behavior)
    if let Some(parent) = gpx_path.parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let mut gpx_file = File::create(&gpx_path)?;
    writeln!(gpx_file, r#"<?xml version="1.0" encoding="UTF-8"?>"#)?;
    writeln!(
        gpx_file,
        r#"<gpx creator="BBL Parser (Rust)" version="1.1" xmlns="http://www.topografix.com/GPX/1/1" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://www.topografix.com/GPX/1/1 http://www.topografix.com/GPX/1/1/gpx.xsd">"#
    )?;
    writeln!(
        gpx_file,
        "<metadata><name>Blackbox flight log</name></metadata>"
    )?;

    // Add home position waypoint if available
    if let Some(home) = home_coordinates.first() {
        writeln!(
            gpx_file,
            r#"  <wpt lat="{:.7}" lon="{:.7}">"#,
            home.home_latitude, home.home_longitude
        )?;
        writeln!(gpx_file, r#"    <name>Home</name>"#)?;
        writeln!(gpx_file, r#"    <sym>Flag</sym>"#)?;
        writeln!(gpx_file, r#"    <desc>Home Position</desc>"#)?;
        writeln!(gpx_file, r#"  </wpt>"#)?;
    }

    writeln!(gpx_file, "<trk><name>Blackbox flight log</name><trkseg>")?;

    for coord in gps_coordinates {
        // Only include coordinates with sufficient GPS satellite count (minimum 5)
        if let Some(num_sats) = coord.num_sats {
            if num_sats < 5 {
                continue;
            }
        }

        // Generate GPX timestamp from log_start_datetime + frame timestamp
        // Following blackbox_decode approach: dateTime + (gpsFrameTime / 1000000)
        let timestamp_str = generate_gpx_timestamp(log_start_datetime, coord.timestamp_us);

        writeln!(
            gpx_file,
            r#"  <trkpt lat="{:.7}" lon="{:.7}"><ele>{:.2}</ele><time>{}</time></trkpt>"#,
            coord.latitude, coord.longitude, coord.altitude, timestamp_str
        )?;
    }

    writeln!(gpx_file, "</trkseg></trk>")?;
    writeln!(gpx_file, "</gpx>")?;

    Ok(ExportReport {
        csv_path: None,
        headers_path: None,
        gpx_path: Some(gpx_path),
        event_path: None,
        skip_reason: None,
    })
}

/// Export event data to file
///
/// # Returns
/// An `ExportReport` containing the path to the event file that was created,
/// or an error if the export failed. Returns `None` for `event_path` if no events were exported.
pub fn export_to_event(
    input_path: &Path,
    log_index: usize,
    total_logs: usize,
    event_frames: &[EventFrame],
    export_options: &ExportOptions,
    base_name_override: Option<&str>,
) -> Result<ExportReport> {
    if event_frames.is_empty() {
        return Ok(ExportReport::default());
    }

    // Use compute_export_paths to ensure consistent naming with CSV exports
    let (_, _, _, event_path) = compute_export_paths(
        input_path,
        export_options,
        log_index + 1,
        total_logs,
        base_name_override,
    );

    // Create output directory if it doesn't exist (match export_to_csv behavior)
    if let Some(parent) = event_path.parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let mut event_file = File::create(&event_path)?;

    // Export as JSONL format (individual JSON objects per line) to match blackbox_decode
    for event in event_frames.iter() {
        writeln!(
            event_file,
            r#"{{"name":"{}", "time":{}}}"#,
            event.event_name.replace('"', "\\\""),
            event.timestamp_us
        )?;
    }

    Ok(ExportReport {
        csv_path: None,
        headers_path: None,
        gpx_path: None,
        event_path: Some(event_path),
        skip_reason: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use tempfile::TempDir;

    /// Test helper to create a minimal GPX export and read back the content
    fn export_gpx_and_read(
        gps_coords: &[GpsCoordinate],
        home_coords: &[GpsHomeCoordinate],
    ) -> Result<String> {
        let temp_dir = TempDir::new()?;
        let temp_input_path = temp_dir.path().join("test_input.bbl");

        let export_opts = ExportOptions {
            csv: false,
            gpx: true,
            event: false,
            output_dir: Some(temp_dir.path().to_str().unwrap().to_string()),
            force_export: false,
        };

        export_to_gpx(
            &temp_input_path,
            0,
            1,
            gps_coords,
            home_coords,
            &export_opts,
            None,
            None,
        )?;

        // Read back the generated GPX file
        let gpx_path = temp_dir.path().join("test_input.gps.gpx");
        let mut gpx_content = String::new();
        let mut gpx_file = File::open(&gpx_path)?;
        gpx_file.read_to_string(&mut gpx_content)?;

        Ok(gpx_content)
    }

    #[test]
    fn test_gpx_home_waypoint_with_coordinates() -> Result<()> {
        let home_coords = vec![GpsHomeCoordinate {
            home_latitude: 40.7128,
            home_longitude: -74.0060,
            timestamp_us: 0,
        }];

        let gps_coords = vec![GpsCoordinate {
            latitude: 40.7129,
            longitude: -74.0061,
            altitude: 100.0,
            timestamp_us: 1_000_000,
            num_sats: Some(10),
            speed: Some(5.0),
            ground_course: Some(180.0),
        }];

        let content = export_gpx_and_read(&gps_coords, &home_coords)?;

        // Verify home waypoint element exists
        assert!(
            content.contains(r#"<wpt lat="40.7128000" lon="-74.0060000">"#),
            "Home waypoint coordinates should be formatted to 7 decimal places"
        );

        // Verify home waypoint has correct structure
        assert!(
            content.contains("<name>Home</name>"),
            "Home waypoint should have <name>Home</name>"
        );
        assert!(
            content.contains("<sym>Flag</sym>"),
            "Home waypoint should have <sym>Flag</sym>"
        );
        assert!(
            content.contains("<desc>Home Position</desc>"),
            "Home waypoint should have <desc>Home Position</desc>"
        );

        // Verify closing tag
        assert!(
            content.contains("</wpt>"),
            "Home waypoint should have closing tag"
        );

        Ok(())
    }

    #[test]
    fn test_gpx_home_waypoint_precision() -> Result<()> {
        let home_coords = vec![GpsHomeCoordinate {
            home_latitude: 51.5074123456789,
            home_longitude: -0.1278123456789,
            timestamp_us: 0,
        }];

        let gps_coords = vec![GpsCoordinate {
            latitude: 51.5075,
            longitude: -0.1280,
            altitude: 50.0,
            timestamp_us: 1_000_000,
            num_sats: Some(5),
            speed: None,
            ground_course: None,
        }];

        let content = export_gpx_and_read(&gps_coords, &home_coords)?;

        // Verify coordinates are truncated/rounded to 7 decimal places
        assert!(
            content.contains(r#"lat="51.5074123""#),
            "Latitude should be formatted to 7 decimal places (truncated)"
        );
        assert!(
            content.contains(r#"lon="-0.1278123""#),
            "Longitude should be formatted to 7 decimal places (truncated)"
        );

        Ok(())
    }

    #[test]
    fn test_gpx_no_home_waypoint_when_empty() -> Result<()> {
        let home_coords = vec![];

        let gps_coords = vec![GpsCoordinate {
            latitude: 40.7129,
            longitude: -74.0061,
            altitude: 100.0,
            timestamp_us: 1_000_000,
            num_sats: Some(10),
            speed: Some(5.0),
            ground_course: Some(180.0),
        }];

        let content = export_gpx_and_read(&gps_coords, &home_coords)?;

        // Verify no home waypoint appears when home_coordinates is empty
        assert!(
            !content.contains("<name>Home</name>"),
            "No home waypoint should be present when home_coordinates is empty"
        );
        assert!(
            !content.contains("<wpt"),
            "No waypoint element should be present when home_coordinates is empty"
        );

        Ok(())
    }

    #[test]
    fn test_gpx_home_waypoint_xml_structure() -> Result<()> {
        let home_coords = vec![GpsHomeCoordinate {
            home_latitude: 35.6762,
            home_longitude: 139.6503,
            timestamp_us: 0,
        }];

        let gps_coords = vec![GpsCoordinate {
            latitude: 35.6763,
            longitude: 139.6504,
            altitude: 25.0,
            timestamp_us: 1_000_000,
            num_sats: Some(8),
            speed: Some(2.0),
            ground_course: Some(45.0),
        }];

        let content = export_gpx_and_read(&gps_coords, &home_coords)?;

        // Verify basic GPX structure
        assert!(
            content.contains(r#"<?xml version="1.0" encoding="UTF-8"?>"#),
            "XML declaration should be present"
        );
        assert!(
            content.contains("version=\"1.1\""),
            "GPX version should be 1.1"
        );
        assert!(
            content.contains("xmlns=\"http://www.topografix.com/GPX/1/1\""),
            "GPX namespace should be present"
        );

        // Verify home waypoint appears before track element
        let wpt_index = content.find("<wpt").expect("Should have <wpt element");
        let trk_index = content.find("<trk").expect("Should have <trk element");
        assert!(
            wpt_index < trk_index,
            "Home waypoint should appear before track element in GPX file"
        );

        // Verify proper nesting and indentation
        assert!(
            content.contains("  <wpt"),
            "Home waypoint should be properly indented"
        );
        assert!(
            content.contains("    <name>Home</name>"),
            "Home waypoint child elements should be properly indented"
        );

        Ok(())
    }

    #[test]
    fn test_gpx_home_waypoint_with_negative_coordinates() -> Result<()> {
        let home_coords = vec![GpsHomeCoordinate {
            home_latitude: -33.8688,
            home_longitude: 151.2093,
            timestamp_us: 0,
        }];

        let gps_coords = vec![GpsCoordinate {
            latitude: -33.8689,
            longitude: 151.2094,
            altitude: 150.0,
            timestamp_us: 1_000_000,
            num_sats: Some(12),
            speed: Some(10.0),
            ground_course: Some(270.0),
        }];

        let content = export_gpx_and_read(&gps_coords, &home_coords)?;

        // Verify negative coordinates are correctly formatted
        assert!(
            content.contains(r#"lat="-33.8688000""#),
            "Negative latitude should be correctly formatted"
        );
        assert!(
            content.contains(r#"lon="151.2093000""#),
            "Positive longitude should be correctly formatted"
        );

        // Verify structure is still correct with negative values
        assert!(
            content.contains("<name>Home</name>"),
            "Structure should be correct"
        );
        assert!(content.contains("</wpt>"), "Closing tag should be present");

        Ok(())
    }

    #[test]
    fn test_gpx_only_first_home_coordinate_used() -> Result<()> {
        let home_coords = vec![
            GpsHomeCoordinate {
                home_latitude: 40.7128,
                home_longitude: -74.0060,
                timestamp_us: 0,
            },
            GpsHomeCoordinate {
                home_latitude: 51.5074,
                home_longitude: -0.1278,
                timestamp_us: 1_000_000,
            },
        ];

        let gps_coords = vec![GpsCoordinate {
            latitude: 40.7129,
            longitude: -74.0061,
            altitude: 100.0,
            timestamp_us: 1_000_000,
            num_sats: Some(10),
            speed: Some(5.0),
            ground_course: Some(180.0),
        }];

        let content = export_gpx_and_read(&gps_coords, &home_coords)?;

        // Verify only first coordinate is used
        assert!(
            content.contains(r#"lat="40.7128000""#),
            "First home coordinate should be used"
        );
        // Count occurrences of <wpt to ensure only one home waypoint
        let wpt_count = content.matches("<wpt").count();
        assert_eq!(
            wpt_count, 1,
            "Only one home waypoint should be present when multiple home_coordinates exist"
        );

        Ok(())
    }

    #[test]
    fn test_gpx_empty_gps_coordinates_returns_ok() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let temp_input_path = temp_dir.path().join("test_input.bbl");

        let export_opts = ExportOptions {
            csv: false,
            gpx: true,
            event: false,
            output_dir: Some(temp_dir.path().to_str().unwrap().to_string()),
            force_export: false,
        };

        let home_coords = vec![GpsHomeCoordinate {
            home_latitude: 40.7128,
            home_longitude: -74.0060,
            timestamp_us: 0,
        }];

        // Should return Ok even with empty GPS coordinates
        let result = export_to_gpx(
            &temp_input_path,
            0,
            1,
            &[],
            &home_coords,
            &export_opts,
            None,
            None,
        );
        assert!(
            result.is_ok(),
            "Export should succeed with empty GPS coordinates"
        );

        // Verify no GPX file is created when GPS coordinates are empty
        let gpx_path = temp_dir.path().join("test_input.gps.gpx");
        assert!(
            !gpx_path.exists(),
            "No GPX file should be created when GPS coordinates are empty"
        );

        Ok(())
    }

    #[test]
    fn test_gpx_trackpoints_skip_low_satellite_count() -> Result<()> {
        let home_coords = vec![];

        let gps_coords = vec![
            GpsCoordinate {
                latitude: 40.7129,
                longitude: -74.0061,
                altitude: 100.0,
                timestamp_us: 1_000_000,
                num_sats: Some(3), // Below minimum of 5
                speed: Some(5.0),
                ground_course: Some(180.0),
            },
            GpsCoordinate {
                latitude: 40.7130,
                longitude: -74.0062,
                altitude: 105.0,
                timestamp_us: 2_000_000,
                num_sats: Some(10), // Valid
                speed: Some(5.0),
                ground_course: Some(180.0),
            },
        ];

        let content = export_gpx_and_read(&gps_coords, &home_coords)?;

        // Verify that the trackpoint with low satellite count is not in output
        assert!(
            !content.contains("40.7129"),
            "Trackpoint with low satellite count should be excluded"
        );

        // Verify that the valid trackpoint is in output
        assert!(
            content.contains("40.7130"),
            "Trackpoint with sufficient satellites should be included"
        );

        Ok(())
    }

    #[test]
    fn test_firmware_prefix_for_revision() {
        assert_eq!(
            firmware_prefix_for_revision("EmuFlight 0.4.3"),
            Some("EMUF_")
        );
        assert_eq!(
            firmware_prefix_for_revision("EMUFLIGHT 0.4.3"),
            Some("EMUF_")
        );
        assert_eq!(
            firmware_prefix_for_revision("Betaflight 4.5.0"),
            Some("BTFL_")
        );
        assert_eq!(
            firmware_prefix_for_revision("Betaflight 2025.12.0-beta (abc) STM32H743"),
            Some("BTFL_")
        );
        assert_eq!(firmware_prefix_for_revision("INAV 7.1.2"), Some("INAV_"));
        assert_eq!(firmware_prefix_for_revision(""), None);
        assert_eq!(firmware_prefix_for_revision("Unknown firmware"), None);
    }

    #[test]
    fn test_corrected_session_base_name_matching_vendor() {
        let path = std::path::Path::new("/logs/EMUF_BLACKBOX_LOG_QUAD_20260531.BBL");
        assert_eq!(corrected_session_base_name(path, "EmuFlight 0.4.3"), None);

        let path = std::path::Path::new("/logs/BTFL_BLACKBOX_LOG_QUAD_20260531.BBL");
        assert_eq!(corrected_session_base_name(path, "Betaflight 4.5.0"), None);
    }

    #[test]
    fn test_corrected_session_base_name_mismatched_vendor() {
        let path = std::path::Path::new("/logs/EMUF_BLACKBOX_LOG_QUAD_20260531.BBL");
        assert_eq!(
            corrected_session_base_name(path, "Betaflight 2025.12.0-beta"),
            Some("BTFL_BLACKBOX_LOG_QUAD_20260531".to_string())
        );

        let path = std::path::Path::new("/logs/BTFL_BLACKBOX_LOG_QUAD_20260531.BBL");
        assert_eq!(
            corrected_session_base_name(path, "EmuFlight 0.4.3"),
            Some("EMUF_BLACKBOX_LOG_QUAD_20260531".to_string())
        );
    }

    #[test]
    fn test_corrected_session_base_name_unknown_prefix() {
        // BBL without a known prefix — no correction regardless of firmware
        let path = std::path::Path::new("/logs/BLACKBOX_LOG_QUAD_20260531.BBL");
        assert_eq!(corrected_session_base_name(path, "EmuFlight 0.4.3"), None);
        assert_eq!(corrected_session_base_name(path, "Betaflight 4.5.0"), None);
    }

    #[test]
    fn test_corrected_session_base_name_fork_exemption() {
        // Quicksilver (QUIC_) intentionally writes Betaflight revision headers — must NOT rename
        let path = std::path::Path::new("/logs/QUIC_Twiglet_2026-06-09_file_0.bfl");
        assert_eq!(
            corrected_session_base_name(path, "Betaflight 4.3.0"),
            None,
            "QUIC_ files with Betaflight revision must not be renamed to BTFL_"
        );
        // Sanity: an actual mismatch on a non-fork prefix still renames
        let path = std::path::Path::new("/logs/EMUF_BLACKBOX_LOG_20260531.BBL");
        assert_eq!(
            corrected_session_base_name(path, "Betaflight 4.3.0"),
            Some("BTFL_BLACKBOX_LOG_20260531".to_string())
        );
    }

    #[cfg(feature = "csv")]
    #[test]
    fn test_export_to_csv_reports_skip_reason() -> Result<()> {
        // Default BBLLog has zero duration and zero frames, so should_skip_export
        // takes the "no duration info" fallback path and skips on frame count.
        let log = BBLLog::new(1, 1);
        let temp_dir = TempDir::new()?;
        let input_path = temp_dir.path().join("test_input.bbl");

        let export_opts = ExportOptions {
            csv: true,
            gpx: false,
            event: false,
            output_dir: Some(temp_dir.path().to_str().unwrap().to_string()),
            force_export: false,
        };

        let report = export_to_csv(&log, &input_path, &export_opts, None)?;

        assert!(report.csv_path.is_none(), "skipped log must not write CSV");
        let reason = report
            .skip_reason
            .expect("skipped log must carry a skip_reason");
        assert!(
            reason.contains("too few frames"),
            "expected frame-count skip reason, got: {reason}"
        );
        Ok(())
    }

    #[cfg(feature = "csv")]
    #[test]
    fn test_export_to_csv_no_skip_reason_when_forced() -> Result<()> {
        let log = BBLLog::new(1, 1);
        let temp_dir = TempDir::new()?;
        let input_path = temp_dir.path().join("test_input.bbl");

        let export_opts = ExportOptions {
            csv: true,
            gpx: false,
            event: false,
            output_dir: Some(temp_dir.path().to_str().unwrap().to_string()),
            force_export: true,
        };

        let report = export_to_csv(&log, &input_path, &export_opts, None)?;

        assert!(
            report.skip_reason.is_none(),
            "forced export must not carry a skip_reason"
        );
        Ok(())
    }
    #[cfg(feature = "csv")]
    fn simulated_csv_lines(simulation: &SimulationOptions) -> Result<Vec<String>> {
        simulated_csv_lines_with_headers(&[], 2000, simulation)
    }

    #[cfg(feature = "csv")]
    fn simulated_csv_lines_with_headers(
        headers: &[&str],
        throttle_value: i32,
        simulation: &SimulationOptions,
    ) -> Result<Vec<String>> {
        let mut log = BBLLog::new(1, 1);
        log.header.all_headers = headers.iter().map(|s| s.to_string()).collect();
        log.header.i_frame_def.field_names = ["loopIteration", "time", "rcCommand[3]"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        for (iteration, time, throttle) in [
            (0, 1_000_000u64, throttle_value),
            (1, 4_600_000, throttle_value),
        ] {
            log.frames.push(DecodedFrame {
                frame_type: if iteration == 0 { 'I' } else { 'P' },
                timestamp_us: time,
                loop_iteration: iteration,
                data: HashMap::from([
                    ("loopIteration".to_string(), iteration as i32),
                    ("time".to_string(), time as i32),
                    ("rcCommand[3]".to_string(), throttle),
                ]),
            });
        }
        let temp_dir = TempDir::new()?;
        let export_opts = ExportOptions {
            csv: true,
            gpx: false,
            event: false,
            output_dir: Some(temp_dir.path().to_str().unwrap().to_string()),
            force_export: true,
        };
        let report = export_to_csv_with_simulation(
            &log,
            &temp_dir.path().join("sim.bbl"),
            &export_opts,
            None,
            simulation,
        )?;
        let text = std::fs::read_to_string(report.csv_path.unwrap())?;
        Ok(text.lines().map(str::to_string).collect())
    }

    #[test]
    #[cfg(feature = "csv")]
    fn test_simulated_current_meter_columns() -> Result<()> {
        let simulation = SimulationOptions {
            current_meter: Some(CurrentMeterParams::default()),
            ..SimulationOptions::default()
        };
        let lines = simulated_csv_lines(&simulation)?;
        assert!(lines[0].ends_with("currentVirtual (A), energyCumulativeVirtual (mAh)"));
        // Defaults offset 0, scale 400, throttle 2000: 84.000 A; 3.6 s gives 84 mAh
        assert!(lines[1].ends_with("84.000, 0"), "{}", lines[1]);
        assert!(lines[2].ends_with("84.000, 84"), "{}", lines[2]);
        Ok(())
    }

    #[test]
    #[cfg(feature = "csv")]
    fn test_simulation_off_adds_no_columns() -> Result<()> {
        let lines = simulated_csv_lines(&SimulationOptions::default())?;
        assert!(!lines[0].contains("Virtual"));
        assert_eq!(lines[0].split(", ").count(), 3);
        Ok(())
    }

    #[test]
    #[cfg(feature = "csv")]
    fn test_simulated_current_meter_scale_override() -> Result<()> {
        let simulation = SimulationOptions {
            current_meter: Some(CurrentMeterParams {
                offset: None,
                scale: Some(-100),
            }),
            ..SimulationOptions::default()
        };
        let lines = simulated_csv_lines(&simulation)?;
        // 21000 * -100 / 100 = -21000 mA
        assert!(lines[2].ends_with("-21.000, -21"), "{}", lines[2]);
        Ok(())
    }
    #[test]
    #[cfg(feature = "csv")]
    fn test_simulated_current_meter_normalized_throttle() -> Result<()> {
        let simulation = SimulationOptions {
            current_meter: Some(CurrentMeterParams::default()),
            ..SimulationOptions::default()
        };
        // rc_command_scale 1000: a logged 1000 is full throttle (2000 equivalent)
        let lines =
            simulated_csv_lines_with_headers(&["H rc_command_scale:1000"], 1000, &simulation)?;
        assert!(lines[2].ends_with("84.000, 84"), "{}", lines[2]);
        // Logged 0 is zero throttle: idle current only
        let lines = simulated_csv_lines_with_headers(&["H rc_command_scale:1000"], 0, &simulation)?;
        assert!(lines[2].ends_with("0.000, 0"), "{}", lines[2]);
        Ok(())
    }

    #[cfg(feature = "csv")]
    fn imu_csv_result(
        fields: &[&str],
        extra_headers: &[&str],
        options: ImuOptions,
    ) -> Result<Vec<String>> {
        let mut log = BBLLog::new(1, 1);
        log.header.i_frame_def.field_names = fields.iter().map(|s| s.to_string()).collect();
        log.header.all_headers = extra_headers.iter().map(|s| s.to_string()).collect();
        for (iteration, time) in [(0u32, 1_000_000u64), (1, 1_001_000)] {
            let mut data = HashMap::new();
            for name in fields {
                let value = match *name {
                    "accSmooth[2]" => 2048,
                    "time" => time as i32,
                    _ => 0,
                };
                data.insert(name.to_string(), value);
            }
            log.frames.push(DecodedFrame {
                frame_type: if iteration == 0 { 'I' } else { 'P' },
                timestamp_us: time,
                loop_iteration: iteration,
                data,
            });
        }
        let temp_dir = TempDir::new()?;
        let export_opts = ExportOptions {
            csv: true,
            gpx: false,
            event: false,
            output_dir: Some(temp_dir.path().to_str().unwrap().to_string()),
            force_export: true,
        };
        let simulation = SimulationOptions {
            imu: Some(options),
            ..SimulationOptions::default()
        };
        let report = export_to_csv_with_simulation(
            &log,
            &temp_dir.path().join("imu.bbl"),
            &export_opts,
            None,
            &simulation,
        )?;
        let text = std::fs::read_to_string(report.csv_path.unwrap())?;
        Ok(text.lines().map(str::to_string).collect())
    }

    #[cfg(feature = "csv")]
    const IMU_FIELDS: [&str; 8] = [
        "loopIteration",
        "time",
        "gyroADC[0]",
        "gyroADC[1]",
        "gyroADC[2]",
        "accSmooth[0]",
        "accSmooth[1]",
        "accSmooth[2]",
    ];

    #[test]
    #[cfg(feature = "csv")]
    fn test_simulated_imu_columns_for_level_still_sensor() -> Result<()> {
        let lines = imu_csv_result(&IMU_FIELDS, &["H acc_1G:2048"], ImuOptions::default())?;
        assert!(lines[0].ends_with("accSmooth[2], roll, pitch, heading"));
        // Level and still: all three angles are zero (pitch prints as -0.00, as in the reference)
        let cells: Vec<&str> = lines[1].split(", ").collect();
        let angles: Vec<f64> = cells[cells.len() - 3..]
            .iter()
            .map(|v| v.trim().parse().unwrap())
            .collect();
        assert!(angles.iter().all(|a| a.abs() < 0.005), "{}", lines[1]);
        let labelled = imu_csv_result(
            &IMU_FIELDS,
            &["H acc_1G:2048"],
            ImuOptions {
                include_degrees_label: true,
                ..ImuOptions::default()
            },
        )?;
        assert!(labelled[0].ends_with("roll (deg), pitch (deg), heading (deg)"));
        Ok(())
    }

    #[test]
    #[cfg(feature = "csv")]
    fn test_simulated_imu_skipped_without_gyro_fields() -> Result<()> {
        let fields = [
            "loopIteration",
            "time",
            "accSmooth[0]",
            "accSmooth[1]",
            "accSmooth[2]",
        ];
        let lines = imu_csv_result(&fields, &[], ImuOptions::default())?;
        assert_eq!(lines[0].split(", ").count(), fields.len());
        Ok(())
    }

    #[test]
    #[cfg(feature = "csv")]
    fn test_simulated_imu_rejects_zero_acc_1g() {
        let result = imu_csv_result(&IMU_FIELDS, &["H acc_1G:0"], ImuOptions::default());
        assert!(result.is_err());
    }
}
