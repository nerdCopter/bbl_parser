use anyhow::Result;
use clap::{Arg, Command};
use glob::{glob_with, MatchOptions};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

// Import export functions from crate library
use bbl_parser::export::{
    corrected_session_base_name, export_flight_data_to_writer_with_units, export_to_csv_with_units,
    export_to_event, export_to_gpx_with_alt_offset, firmware_prefix_for_revision,
    vendor_name_for_prefix,
};

// Import log selection and field-limit helpers from crate library
use bbl_parser::limits::{compute_field_limits, format_field_limits};
use bbl_parser::selection::{find_log_offsets, format_log_table, log_entries, select_log};
use bbl_parser::units::{
    parse_alt_offset, AccelerationUnit, AmperageUnit, FlagsUnit, FrameTimeUnit, GpsSpeedUnit,
    HeightUnit, RotationUnit, UnitOptions, VbatUnit,
};

// Import parser functions from crate library - using crate's unified implementations
use bbl_parser::parser::parse_single_log_with_raw;

// Import filtering functions from crate library for export heuristics
use bbl_parser::filters::should_skip_export;

// Import types from crate library
use bbl_parser::types::BBLLog;

// Test-only imports
#[cfg(test)]
use bbl_parser::conversion::{
    convert_amperage_to_amps, convert_vbat_to_volts, format_failsafe_phase,
    format_flight_mode_flags, format_state_flags,
};
#[cfg(test)]
use bbl_parser::types::{BBLHeader, DecodedFrame, FrameDefinition, FrameStats};

// Import ExportOptions from crate library
use bbl_parser::ExportOptions;

// Build version string with semver + git info
// Format: "0.9.0 14be1ee (2025-12-04)"
const VERSION_STR: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " ",
    env!("VERGEN_GIT_SHA", "unknown"),
    " (",
    env!("VERGEN_GIT_COMMIT_DATE", "unknown"),
    ")"
);

/// When set, human-readable status output goes to stderr so stdout carries only CSV data.
static STATUS_TO_STDERR: AtomicBool = AtomicBool::new(false);

/// `println!` for status output: stdout normally, stderr in `--stdout` mode.
macro_rules! status {
    ($($arg:tt)*) => {
        if STATUS_TO_STDERR.load(Ordering::Relaxed) {
            eprintln!($($arg)*)
        } else {
            println!($($arg)*)
        }
    };
}

/// CLI-only run options that are not part of the library `ExportOptions`.
#[derive(Debug, Clone, Default)]
struct CliOptions {
    debug: bool,
    /// 1-based log to process (`--index`); `None` processes every log.
    log_index: Option<usize>,
    /// Write the CSV to stdout instead of files (`--stdout`).
    to_stdout: bool,
    /// Print per-field min/max after each log's statistics (`--limits`).
    limits: bool,
    /// Output units for the CSV (`--unit-*`).
    units: UnitOptions,
    /// Meters added to GPX elevations (`--alt-offset`).
    alt_offset: f64,
}

/// Maximum recursion depth to prevent stack overflow
const MAX_RECURSION_DEPTH: usize = 100;

/// Expand input paths to a list of BBL files.
/// If a path is a file, add it directly (will be filtered later for BBL/BFL/TXT extension).
/// If a path is a directory, recursively find all BBL files within it.
/// If a path contains glob patterns, expand them first.
fn expand_input_paths(
    input_paths: &[String],
    visited: &mut HashSet<PathBuf>,
) -> Result<Vec<String>> {
    expand_input_paths_with_depth(input_paths, visited, 0)
}

/// Internal function with depth tracking for recursion protection
fn expand_input_paths_with_depth(
    input_paths: &[String],
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) -> Result<Vec<String>> {
    if depth > MAX_RECURSION_DEPTH {
        return Err(anyhow::anyhow!(
            "Maximum recursion depth exceeded ({})",
            MAX_RECURSION_DEPTH
        ));
    }
    let mut bbl_files = Vec::new();
    let glob_match_options = MatchOptions {
        case_sensitive: false,
        require_literal_separator: false,
        require_literal_leading_dot: false,
    };

    for input_path_str in input_paths {
        // Check if this is a glob pattern
        if input_path_str.contains('*') || input_path_str.contains('?') {
            match glob_with(input_path_str, glob_match_options) {
                Ok(glob_iter) => {
                    let collected = glob_iter.collect::<Result<Vec<_>, _>>();
                    match collected {
                        Ok(mut paths) => {
                            paths.sort(); // deterministic ordering
                            for path in paths {
                                if let Some(path_str) = path.to_str() {
                                    let sub_result = expand_input_paths_with_depth(
                                        &[path_str.to_string()],
                                        visited,
                                        depth + 1,
                                    )?;
                                    bbl_files.extend(sub_result);
                                }
                            }
                        }
                        Err(e) => {
                            return Err(anyhow::Error::new(e).context(format!(
                                "Error expanding glob pattern '{}'",
                                input_path_str
                            )));
                        }
                    }
                }
                Err(e) => {
                    return Err(anyhow::Error::new(e)
                        .context(format!("Invalid glob pattern '{}'", input_path_str)));
                }
            }
            continue;
        }

        let input_path = Path::new(input_path_str);

        match input_path.canonicalize() {
            Ok(canonical_path) => {
                if canonical_path.is_file() {
                    // It's a file; dedupe using visited
                    if visited.insert(canonical_path.clone()) {
                        if let Some(path_str) = canonical_path.to_str() {
                            bbl_files.push(path_str.to_string());
                        }
                    }
                } else if canonical_path.is_dir() {
                    // It's a directory, find all BBL files recursively
                    // Don't add to visited here since find_bbl_files_in_dir_with_depth will handle it
                    let mut dir_bbl_files =
                        find_bbl_files_in_dir_with_depth(&canonical_path, visited, depth + 1)?;
                    bbl_files.append(&mut dir_bbl_files);
                } else {
                    // Path doesn't exist or isn't accessible
                    eprintln!(
                        "Warning: Path not found or not accessible: {}",
                        input_path_str
                    );
                }
            }
            Err(e) => {
                eprintln!(
                    "Warning: Failed to canonicalize path '{}': {}",
                    input_path_str, e
                );
                // Skip this path
                continue;
            }
        }
    }

    Ok(bbl_files)
}

/// Recursively find all BBL files in a directory, protecting against symlink cycles and depth overflow
fn find_bbl_files_in_dir_with_depth(
    dir_path: &Path,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) -> Result<Vec<String>> {
    if depth > MAX_RECURSION_DEPTH {
        return Err(anyhow::anyhow!(
            "Maximum recursion depth exceeded in directory traversal ({})",
            MAX_RECURSION_DEPTH
        ));
    }

    let mut bbl_files = Vec::new();

    match dir_path.canonicalize() {
        Ok(canonical_dir) => {
            if visited.contains(&canonical_dir) {
                // Already visited, skip to avoid cycles
                return Ok(bbl_files);
            }
            visited.insert(canonical_dir.clone());

            if !canonical_dir.is_dir() {
                return Ok(bbl_files);
            }

            let entries = match fs::read_dir(&canonical_dir) {
                Ok(entries) => entries,
                Err(e) => {
                    eprintln!(
                        "Warning: Cannot read directory '{}': {}",
                        canonical_dir.display(),
                        e
                    );
                    return Ok(bbl_files);
                }
            };

            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        eprintln!(
                            "Warning: Cannot read entry in directory '{}': {}",
                            canonical_dir.display(),
                            e
                        );
                        continue;
                    }
                };
                let path = entry.path();

                match path.canonicalize() {
                    Ok(canonical_path) => {
                        if visited.contains(&canonical_path) {
                            continue;
                        }
                        visited.insert(canonical_path.clone());

                        if canonical_path.is_dir() {
                            // Recursively search subdirectories
                            let mut sub_bbl_files = find_bbl_files_in_dir_with_depth(
                                &canonical_path,
                                visited,
                                depth + 1,
                            )?;
                            bbl_files.append(&mut sub_bbl_files);
                        } else if canonical_path.is_file() {
                            // Check if it's a BBL file (only BBL for directories, not TXT)
                            if let Some(extension) = canonical_path.extension() {
                                let ext_lower = extension.to_string_lossy().to_ascii_lowercase();
                                if ext_lower == "bbl" || ext_lower == "bfl" {
                                    if let Some(path_str) = canonical_path.to_str() {
                                        bbl_files.push(path_str.to_string());
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!(
                            "Warning: Failed to canonicalize path in dir '{}': {}",
                            path.display(),
                            e
                        );
                        continue;
                    }
                }
            }
        }
        Err(e) => {
            eprintln!(
                "Warning: Failed to canonicalize directory '{}': {}",
                dir_path.display(),
                e
            );
            return Ok(bbl_files);
        }
    }

    // Sort the files for consistent ordering
    bbl_files.sort();
    Ok(bbl_files)
}

#[allow(dead_code)]
fn should_have_frame(frame_index: u32, sysconfig: &HashMap<String, i32>) -> bool {
    let frame_interval_i = sysconfig.get("frameIntervalI").copied().unwrap_or(32);
    let frame_interval_p_num = sysconfig.get("frameIntervalPNum").copied().unwrap_or(1);
    let frame_interval_p_denom = sysconfig.get("frameIntervalPDenom").copied().unwrap_or(1);

    let left_side = ((frame_index % frame_interval_i as u32) + frame_interval_p_num as u32 - 1)
        % frame_interval_p_denom as u32;
    left_side < frame_interval_p_num as u32
}

/// A `--unit-*` option whose value is parsed by the unit type's `FromStr`.
fn unit_arg<T>(name: &'static str, help: &'static str) -> Arg
where
    T: std::str::FromStr<Err = String> + Clone + Send + Sync + 'static,
{
    Arg::new(name)
        .long(name)
        .value_name("UNIT")
        .help(help)
        .allow_hyphen_values(false)
        .value_parser(|text: &str| text.parse::<T>())
}

/// Collect the `--unit-*` choices; an absent option keeps the default.
fn unit_options_from_matches(matches: &clap::ArgMatches) -> UnitOptions {
    let defaults = UnitOptions::default();
    // --raw: every column as logged, whatever --unit-* says (blackbox_decode).
    let mut options = if matches.get_flag("raw") {
        UnitOptions {
            gps_speed: matches
                .get_one("unit-gps-speed")
                .copied()
                .unwrap_or(defaults.gps_speed),
            flags: matches
                .get_one("unit-flags")
                .copied()
                .unwrap_or(defaults.flags),
            ..UnitOptions::raw()
        }
    } else {
        unit_options_from_matches_inner(matches, defaults)
    };
    options.merge_gps = matches.get_flag("merge-gps");
    options
}

fn unit_options_from_matches_inner(
    matches: &clap::ArgMatches,
    defaults: UnitOptions,
) -> UnitOptions {
    UnitOptions {
        vbat: matches
            .get_one("unit-vbat")
            .copied()
            .unwrap_or(defaults.vbat),
        amperage: matches
            .get_one("unit-amperage")
            .copied()
            .unwrap_or(defaults.amperage),
        flags: matches
            .get_one("unit-flags")
            .copied()
            .unwrap_or(defaults.flags),
        frame_time: matches
            .get_one("unit-frame-time")
            .copied()
            .unwrap_or(defaults.frame_time),
        height: matches.get_one("unit-height").copied().or(defaults.height),
        rotation: matches
            .get_one("unit-rotation")
            .copied()
            .unwrap_or(defaults.rotation),
        acceleration: matches
            .get_one("unit-acceleration")
            .copied()
            .unwrap_or(defaults.acceleration),
        gps_speed: matches
            .get_one("unit-gps-speed")
            .copied()
            .unwrap_or(defaults.gps_speed),
        merge_gps: false,
        raw: false,
    }
}

fn build_command() -> Command {
    let about_text =
        "Read and parse BBL blackbox log files. Exports to CSV by default (optionally\nGPX/JSON).";

    Command::new(env!("CARGO_PKG_NAME"))
        .about(about_text)
        .arg(
            Arg::new("version")
                .short('V')
                .long("version")
                .help("Print version")
                .action(clap::ArgAction::SetTrue)
                .exclusive(true),
        )
        .arg(
            Arg::new("files")
                .help("BBL files or directories to parse. Direct file paths: .BBL, .BFL, .TXT\nextensions supported. Directories: recursively finds .BBL/.BFL files\nonly (TXT files must be specified directly). Case-insensitive,\nsupports globbing.")
                .required(false)
                .num_args(1..)
                .index(1),
        )
        .arg(
            Arg::new("debug")
                .long("debug")
                .help("Enable debug output and detailed parsing information")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("output-dir")
                .short('O')
                .long("output-dir")
                .help("Directory for output files (default: same as input file)")
                .value_name("DIR"),
        )
        .arg(
            Arg::new("gpx")
                .long("gpx")
                .help("Export GPS data (G and H frames) to GPX XML files")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("gps")
                .long("gps")
                .help("Alias for --gpx: Export GPS data to GPX XML files")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("event")
                .long("event")
                .help("Export event data (E frames) to JSONL files")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("index")
                .long("index")
                .value_name("NUM")
                .help("Process only log NUM (1-based) of a multi-log file")
                .value_parser(clap::value_parser!(u64).range(1..)),
        )
        .arg(
            Arg::new("stdout")
                .long("stdout")
                .help("Write the CSV to stdout instead of a file (one log of one file)")
                .long_help(
                    "Write the CSV to stdout instead of a file. Requires exactly one input\n\
                    file; a multi-log file also needs --index. Status output goes to stderr.\n\
                    No headers, GPX or event files are written. Cannot be combined with\n\
                    --debug, --gpx, --gps, --event or --output-dir.",
                )
                .action(clap::ArgAction::SetTrue)
                .requires("files")
                .conflicts_with_all(["debug", "gpx", "gps", "event", "output-dir", "alt-offset"]),
        )
        .arg(
            Arg::new("limits")
                .long("limits")
                .help("Print the min, max and range of each field after the log statistics")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(unit_arg::<VbatUnit>(
            "unit-vbat",
            "Battery voltage unit (raw|mV|V), default V",
        ))
        .arg(unit_arg::<AmperageUnit>(
            "unit-amperage",
            "Current meter unit (raw|mA|A), default A",
        ))
        .arg(unit_arg::<FlagsUnit>(
            "unit-flags",
            "State flags form (raw|flags), default flags",
        ))
        .arg(unit_arg::<FrameTimeUnit>(
            "unit-frame-time",
            "Frame timestamp unit (raw|us|ms|s), default us",
        ))
        .arg(unit_arg::<HeightUnit>(
            "unit-height",
            "Barometer height unit (raw|cm|m|ft); default leaves BaroAlt unchanged",
        ))
        .arg(unit_arg::<RotationUnit>(
            "unit-rotation",
            "Gyro rotation rate unit (raw|deg/s|rad/s), default raw",
        ))
        .arg(unit_arg::<AccelerationUnit>(
            "unit-acceleration",
            "Acceleration unit (raw|g|m/s2), default raw",
        ))
        .arg(unit_arg::<GpsSpeedUnit>(
            "unit-gps-speed",
            "GPS speed unit (raw|mps|kph|mph) for --merge-gps, default mps",
        ))
        .arg(
            Arg::new("merge-gps")
                .long("merge-gps")
                .help("Append the GPS fields to the flight-data CSV")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("raw")
                .long("raw")
                .help("Do not apply predictions to fields and write every value as logged")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            Arg::new("alt-offset")
                .long("alt-offset")
                .value_name("METERS")
                .help("Meters added to every GPX track point elevation (use with --gpx)")
                .allow_negative_numbers(true)
                .value_parser(parse_alt_offset),
        )
        .arg(
            Arg::new("force-export")
                .short('F')
                .long("force-export")
                .alias("force")
                .help("Force export of all logs, bypassing smart filtering")
                .long_help(
                    "Force export of all logs, bypassing smart filtering.\n\n\
                    Normal filtering behavior:\n\
                      - Logs <5s: Always skipped\n\
                      - Logs 5-15s: Also skipped if data density <=1500fps\n\
                      - Remaining logs (>=5s, density check passed): Skipped if minimal gyro activity (ground test detection)"
                )
                .action(clap::ArgAction::SetTrue),
        )
}

fn main() -> Result<()> {
    // Print version at start of every execution context. In --stdout mode it
    // goes to stderr so stdout carries only CSV data.
    let matches = match build_command().try_get_matches() {
        Ok(m) => m,
        Err(e) => {
            if e.use_stderr() {
                eprintln!("{} {}\n", env!("CARGO_PKG_NAME"), VERSION_STR);
            } else {
                println!("{} {}\n", env!("CARGO_PKG_NAME"), VERSION_STR);
            }
            e.exit()
        }
    };
    let to_stdout = matches.get_flag("stdout");
    STATUS_TO_STDERR.store(to_stdout, Ordering::Relaxed);
    status!("{} {}", env!("CARGO_PKG_NAME"), VERSION_STR);
    status!();

    // Exit if only --version/-V requested
    if matches.get_flag("version") {
        return Ok(());
    }

    let debug = matches.get_flag("debug");
    let export_gpx = matches.get_flag("gpx") || matches.get_flag("gps");
    let export_event = matches.get_flag("event");
    let force_export = matches.get_flag("force-export");
    let output_dir = matches.get_one::<String>("output-dir").cloned();
    let cli_options = CliOptions {
        debug,
        log_index: matches
            .get_one::<u64>("index")
            .map(|&n| usize::try_from(n).unwrap_or(usize::MAX)),
        to_stdout,
        limits: matches.get_flag("limits"),
        units: unit_options_from_matches(&matches),
        alt_offset: matches.get_one::<f64>("alt-offset").copied().unwrap_or(0.0),
    };

    // Check if no files were provided and show help
    let file_patterns: Vec<&String> = match matches.get_many::<String>("files") {
        Some(files) => files.collect(),
        None => {
            // No files provided, show help and exit
            build_command().print_help()?;
            println!();
            return Ok(());
        }
    };

    let export_options = ExportOptions {
        csv: true, // CSV export is always enabled for the CLI binary
        gpx: export_gpx,
        event: export_event,
        output_dir: output_dir.clone(),
        force_export,
    };

    let mut processed_files = 0;

    if debug {
        println!("Input patterns: {file_patterns:?}");
    }

    // Expand input paths (files and directories) to a list of BBL files
    let mut visited = HashSet::new();
    let mut input_files = match expand_input_paths(
        &file_patterns
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        &mut visited,
    ) {
        Ok(files) => files,
        Err(e) => {
            eprintln!("Error expanding input paths: {e}");
            std::process::exit(1);
        }
    };

    // Dedupe while preserving original order
    {
        let mut seen = std::collections::HashSet::new();
        input_files.retain(|p| seen.insert(p.clone()));
    }

    if input_files.is_empty() {
        eprintln!("Error: No valid BBL/BFL/TXT files found in the specified input paths.");
        std::process::exit(1);
    }

    // Collect all valid file paths
    let mut valid_paths = Vec::new();
    for file_path_str in &input_files {
        let path = PathBuf::from(file_path_str);

        if debug {
            println!("Checking file: {path:?}");
        }

        if !path.exists() {
            eprintln!("Warning: File does not exist: {path:?}");
            continue;
        }

        // Check file extension
        let valid_extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| {
                let ext_lower = ext.to_ascii_lowercase();
                ext_lower == "bbl" || ext_lower == "bfl" || ext_lower == "txt"
            })
            .unwrap_or(false);

        if !valid_extension {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("none");
            eprintln!("Warning: Skipping file with unsupported extension '{ext}': {path:?}");
            continue;
        }

        if debug {
            println!("Added valid file: {path:?}");
        }
        valid_paths.push(path);
    }

    if debug {
        println!("Found {} valid files to process", valid_paths.len());
    }

    if valid_paths.is_empty() {
        eprintln!("Error: No valid files found to process.");
        eprintln!("Supported extensions: .BBL, .BFL, .TXT (case-insensitive)");
        eprintln!("Input patterns were: {file_patterns:?}");
        std::process::exit(1);
    }

    if cli_options.to_stdout && valid_paths.len() > 1 {
        eprintln!("You can only decode one log at a time if you're printing to stdout");
        std::process::exit(1);
    }

    // Process files
    for (index, path) in valid_paths.iter().enumerate() {
        if index > 0 {
            status!();
        }

        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        status!("Processing: {filename}");

        match parse_bbl_file_streaming(path, &cli_options, &export_options) {
            Ok(processed_logs) => {
                if debug {
                    println!(
                        "Successfully processed {processed_logs} log(s) with streaming export"
                    );
                }
                processed_files += 1;
            }
            Err(e) => {
                eprintln!("Error processing {filename}: {e}");
                eprintln!("Continuing with next file...");
            }
        }
    }

    if processed_files == 0 {
        eprintln!(
            "Error: No files were successfully processed out of {} files found.",
            valid_paths.len()
        );
        eprintln!("This could be due to:");
        eprintln!("  - Files not being valid BBL/BFL format");
        eprintln!("  - Corrupted or empty files");
        eprintln!("  - Missing blackbox log headers");
        eprintln!("Use --debug flag for more detailed error information.");
        std::process::exit(1);
    }

    Ok(())
}

#[allow(dead_code)]
fn display_frame_data(logs: &[BBLLog]) {
    for log in logs {
        if let Some(ref debug_frames) = log.debug_frames {
            println!("\n=== FRAME DATA ===");

            for (frame_type, frames) in debug_frames.iter() {
                if frames.is_empty() {
                    continue;
                }

                println!("\n{}-frame data ({} frames):", frame_type, frames.len());

                // Get field names from first frame
                if let Some(first_frame) = frames.first() {
                    let mut field_names: Vec<&String> = first_frame.data.keys().collect();
                    field_names.sort();

                    // Limit field display width to prevent extremely wide output
                    let max_fields_to_show = 10;
                    let selected_fields = if field_names.len() > max_fields_to_show {
                        // Show time, loop, and first 8 field names
                        let mut selected = Vec::new();
                        for name in &field_names {
                            if name.as_str() == "time" || name.as_str() == "loopIteration" {
                                continue; // These will be shown separately
                            }
                            if selected.len() < 8 {
                                selected.push(*name);
                            }
                        }
                        selected
                    } else {
                        field_names
                            .iter()
                            .filter(|name| {
                                name.as_str() != "time" && name.as_str() != "loopIteration"
                            })
                            .copied()
                            .collect()
                    };

                    // Print header
                    print!("  {:>8} {:>12} {:>8}", "Index", "Time(μs)", "Loop");
                    for field_name in &selected_fields {
                        print!(
                            " {:>10}",
                            if field_name.len() > 10 {
                                &field_name[..10]
                            } else {
                                field_name
                            }
                        );
                    }
                    if field_names.len() > max_fields_to_show {
                        print!(
                            " ... ({} more fields)",
                            field_names.len() - selected_fields.len() - 2
                        );
                    }
                    println!();

                    // Determine which frames to show
                    let frames_to_show = if frames.len() <= 30 {
                        // Show all frames
                        (0..frames.len()).collect::<Vec<_>>()
                    } else {
                        // Show first 5, middle 5, last 5
                        let mut indices = Vec::new();
                        // First 5
                        indices.extend(0..5);
                        // Middle 5
                        let mid = frames.len() / 2;
                        indices.extend((mid - 2)..(mid + 3));
                        // Last 5
                        indices.extend((frames.len() - 5)..frames.len());
                        indices
                    };

                    let mut last_shown_index = None;
                    for &index in &frames_to_show {
                        // Show ellipsis if there's a gap
                        if let Some(last_idx) = last_shown_index {
                            if index > last_idx + 1 {
                                println!(
                                    "  {:>8} {:>12} {:>8} ... ({} frames skipped)",
                                    "...",
                                    "...",
                                    "...",
                                    index - last_idx - 1
                                );
                            }
                        }

                        let frame = &frames[index];
                        print!(
                            "  {:>8} {:>12} {:>8}",
                            index, frame.timestamp_us, frame.loop_iteration
                        );

                        for field_name in &selected_fields {
                            let value = frame.data.get(*field_name).copied().unwrap_or(0);
                            print!(" {value:>10}");
                        }

                        if field_names.len() > max_fields_to_show {
                            print!(" ...");
                        }
                        println!();

                        last_shown_index = Some(index);
                    }
                }
            }
        }
    }
}

#[allow(dead_code)]
fn display_debug_info(logs: &[BBLLog]) {
    if let Some(log) = logs.first() {
        println!("\n=== BBL FILE HEADERS ===");
        println!("Total headers: {}", log.header.all_headers.len());

        // Show key configuration
        println!("\nKey Configuration:");
        for header in &log.header.all_headers {
            if header.contains("Firmware revision:")
                || header.contains("Board information:")
                || header.contains("Craft name:")
                || header.contains("looptime:")
            {
                println!("{header}");
            }
        }

        println!("I-frame fields: {}", log.header.i_frame_def.count);
        println!("P-frame fields: {}", log.header.p_frame_def.count);
        println!("S-frame fields: {}", log.header.s_frame_def.count);
        if log.header.g_frame_def.count > 0 {
            println!("G-frame fields: {}", log.header.g_frame_def.count);
        }
        if log.header.h_frame_def.count > 0 {
            println!("H-frame fields: {}", log.header.h_frame_def.count);
        }
        if !log.header.sysconfig.is_empty() {
            println!("Sysconfig items: {}", log.header.sysconfig.len());
        }
    }

    // Display frame data for each log
    display_frame_data(logs);
}

fn display_log_info(log: &BBLLog) {
    let stats = &log.stats;
    let header = &log.header;

    status!(
        "\nLog {} of {}, frames: {}",
        log.log_number,
        log.total_logs,
        stats.total_frames
    );

    // Display firmware info
    if !header.firmware_revision.is_empty() {
        status!("Firmware: {}", header.firmware_revision);
    }
    if !header.board_info.is_empty() {
        status!("Board: {}", header.board_info);
    }
    if !header.craft_name.is_empty() {
        status!("Craft: {}", header.craft_name);
    }

    // Display statistics
    status!("\nStatistics");
    status!("Looptime        {:4} avg", header.looptime);
    status!("I frames   {:6}", stats.i_frames);
    status!("P frames   {:6}", stats.p_frames);
    if stats.h_frames > 0 {
        status!("H frames   {:6}", stats.h_frames);
    }
    if stats.g_frames > 0 {
        status!("G frames   {:6}", stats.g_frames);
    }
    if stats.e_frames > 0 {
        status!("E frames   {:6}", stats.e_frames);
    }
    // Always show S frames for blackbox_decode.c compatibility
    status!("S frames   {:6}", stats.s_frames);
    status!("Frames     {:6}", stats.total_frames);

    // Display timing if available
    if stats.start_time_us > 0 && stats.end_time_us > stats.start_time_us {
        let duration_us = stats.end_time_us.saturating_sub(stats.start_time_us);
        let duration_ms = duration_us / 1000;

        // Format as mm:ss.mmm for better readability
        let total_seconds = duration_us as f64 / 1_000_000.0;
        let minutes = (total_seconds / 60.0) as u32;
        let seconds = total_seconds % 60.0;

        if minutes > 0 {
            status!(
                "Duration   {:5}ms ({:02}m{:04.1}s)",
                duration_ms,
                minutes,
                seconds
            );
        } else {
            status!("Duration   {:5}ms ({:04.1}s)", duration_ms, seconds);
        }
    }

    // Display data version and missing iterations
    if header.data_version > 0 {
        status!("Data ver   {:6}", header.data_version);
    }
    if stats.missing_iterations > 0 {
        status!("Missing    {:6} iterations", stats.missing_iterations);
    }
}

fn parse_bbl_file_streaming(
    file_path: &Path,
    cli: &CliOptions,
    export_options: &ExportOptions,
) -> Result<usize> {
    let debug = cli.debug;
    if debug {
        status!("=== STREAMING BBL FILE PROCESSING ===");
        let metadata = std::fs::metadata(file_path)?;
        status!(
            "File size: {} bytes ({:.2} MB)",
            metadata.len(),
            metadata.len() as f64 / 1024.0 / 1024.0
        );
    }

    let file_data = std::fs::read(file_path)?;

    // Look for multiple logs by searching for log start markers
    let log_positions = find_log_offsets(&file_data);

    if log_positions.is_empty() {
        return Err(anyhow::anyhow!("No blackbox log headers found in file"));
    }

    // Resolve --index / --stdout into the single log to process, if any
    let selected_log: Option<usize> = match cli.log_index {
        Some(requested) => Some(select_log(requested, log_positions.len())?),
        None if cli.to_stdout && log_positions.len() > 1 => {
            return Err(anyhow::anyhow!(
                "This file contains multiple flight logs, please choose one with the --index argument:\n\n{}",
                format_log_table(&log_entries(&log_positions, file_data.len()))
            ));
        }
        None if cli.to_stdout => Some(0),
        None => None,
    };

    if debug {
        status!("Found {} log(s) in file", log_positions.len());
    }

    let mut processed_logs = 0;
    let mut session_firmware: Vec<(usize, String)> = Vec::new();

    for (log_index, &start_pos) in log_positions.iter().enumerate() {
        if selected_log.is_some_and(|s| s != log_index) {
            continue;
        }
        if debug {
            status!(
                "Processing log {} starting at position {}",
                log_index + 1,
                start_pos
            );
        }

        // Determine end position (start of next log or end of file)
        let end_pos = log_positions
            .get(log_index + 1)
            .copied()
            .unwrap_or(file_data.len());
        let log_data = &file_data[start_pos..end_pos];

        // Parse this individual log
        let log = parse_single_log_with_raw(
            log_data,
            log_index + 1,
            log_positions.len(),
            debug,
            export_options,
            cli.units.raw,
        )?;

        // Record firmware for transition detection (before any early-continue)
        session_firmware.push((log.log_number, log.header.firmware_revision.clone()));

        // Display log info immediately
        display_log_info(&log);

        if cli.limits {
            status!("{}", format_field_limits(&compute_field_limits(&log)));
        }

        // Check if we should skip exports for this log
        let (should_skip, reason) =
            should_skip_export(&log, export_options.force_export || cli.units.raw);
        if should_skip {
            status!("Skipping exports for this log: {}", reason);
            processed_logs += 1;

            // Add separator between logs for clarity
            if selected_log.is_none() && log_index + 1 < log_positions.len() {
                status!();
            }
            continue;
        }

        // Correct the output prefix when this session's firmware vendor differs from the BBL filename
        let base_name_override =
            corrected_session_base_name(file_path, &log.header.firmware_revision);

        // --stdout: stream the flight-data CSV to stdout; no other files are written
        if cli.to_stdout {
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            export_flight_data_to_writer_with_units(&log, &mut out, &cli.units)?;
            std::io::Write::flush(&mut out)?;
            processed_logs += 1;
            continue;
        }

        // Export CSV immediately while data is hot in cache
        if export_options.csv {
            match export_to_csv_with_units(
                &log,
                file_path,
                export_options,
                base_name_override.as_deref(),
                &cli.units,
            ) {
                Ok(report) => {
                    if let Some(headers_path) = report.headers_path {
                        status!("Exported headers to: {}", headers_path.display());
                    }
                    if let Some(csv_path) = report.csv_path {
                        status!("Exported flight data to: {}", csv_path.display());
                    }
                }
                Err(e) => {
                    let filename = file_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown");
                    eprintln!(
                        "Warning: Failed to export CSV for {filename} log {}: {e}",
                        log_index + 1
                    );
                }
            }
        }

        // Export GPS data to GPX if requested
        if export_options.gpx && !log.gps_coordinates.is_empty() {
            match export_to_gpx_with_alt_offset(
                file_path,
                log_index,
                log_positions.len(),
                &log.gps_coordinates,
                &log.home_coordinates,
                export_options,
                log.header.log_start_datetime.as_deref(),
                base_name_override.as_deref(),
                cli.alt_offset,
            ) {
                Ok(report) => {
                    if let Some(gpx_path) = report.gpx_path {
                        status!("Exported GPS data to: {}", gpx_path.display());
                    }
                }
                Err(e) => {
                    let filename = file_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown");
                    eprintln!(
                        "Warning: Failed to export GPX for {filename} log {}: {e}",
                        log_index + 1
                    );
                }
            }
        }

        // Export event data to JSON if requested
        if export_options.event && !log.event_frames.is_empty() {
            match export_to_event(
                file_path,
                log_index,
                log_positions.len(),
                &log.event_frames,
                export_options,
                base_name_override.as_deref(),
            ) {
                Ok(report) => {
                    if let Some(event_path) = report.event_path {
                        status!("Exported event data to: {}", event_path.display());
                    }
                }
                Err(e) => {
                    let filename = file_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown");
                    eprintln!(
                        "Warning: Failed to export events for {filename} log {}: {e}",
                        log_index + 1
                    );
                }
            }
        }

        processed_logs += 1;

        // Add separator between logs for clarity
        if selected_log.is_none() && log_index + 1 < log_positions.len() {
            status!();
        }

        // Log goes out of scope here, memory is freed immediately
    }

    // Warn when sessions within a single BBL file span multiple firmware vendors
    if selected_log.is_none() && log_positions.len() > 1 {
        print_firmware_transition_warning(file_path, &session_firmware);
    }

    Ok(processed_logs)
}

fn print_firmware_transition_warning(file_path: &Path, session_firmware: &[(usize, String)]) {
    if session_firmware.len() <= 1 {
        return;
    }

    // Group consecutive sessions by firmware vendor prefix
    let mut groups: Vec<(usize, usize, String, String)> = Vec::new(); // (first, last, prefix, revision)
    for (log_num, revision) in session_firmware {
        let prefix = firmware_prefix_for_revision(revision)
            .unwrap_or("UNKN_")
            .to_string();
        if let Some(last_group) = groups.last_mut() {
            if last_group.2 == prefix {
                last_group.1 = *log_num;
                continue;
            }
        }
        groups.push((*log_num, *log_num, prefix, revision.clone()));
    }

    // Only warn when multiple distinct firmware vendors are present
    let unique_vendors: std::collections::HashSet<&str> =
        groups.iter().map(|(_, _, p, _)| p.as_str()).collect();
    if unique_vendors.len() <= 1 {
        return;
    }

    let filename = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");

    status!("\nWARNING: Firmware transition detected in {filename}");
    for (first, last, prefix, revision) in &groups {
        let vendor_name = vendor_name_for_prefix(prefix.as_str());
        if first == last {
            status!("  Session {:03}: {} ({})", first, vendor_name, revision);
        } else {
            status!(
                "  Sessions {:03}-{:03}: {} ({})",
                first,
                last,
                vendor_name,
                revision
            );
        }
    }
    status!("  The flash was not erased before reflashing. Consider excluding earlier sessions.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_frame_definition_creation() {
        let mut frame_def = FrameDefinition::new();
        assert_eq!(frame_def.count, 0);
        assert!(frame_def.field_names.is_empty());

        let field_names = vec!["time".to_string(), "loopIteration".to_string()];
        frame_def = FrameDefinition::from_field_names(field_names.clone());
        assert_eq!(frame_def.count, 2);
        assert_eq!(frame_def.field_names, field_names);
    }

    #[test]
    fn test_frame_definition_predictor_update() {
        let mut frame_def =
            FrameDefinition::from_field_names(vec!["field1".to_string(), "field2".to_string()]);
        let predictors = vec![1, 2];
        frame_def.update_predictors(&predictors);

        assert_eq!(frame_def.fields[0].predictor, 1);
        assert_eq!(frame_def.fields[1].predictor, 2);
    }

    #[test]
    fn test_unit_conversions() {
        // Test voltage conversion with firmware-aware scaling

        // Test Betaflight >= 4.3.0 (hundredths)
        let volts_bf_new = convert_vbat_to_volts(1365, "Betaflight 4.5.1 (77d01ba3b) AT32F435M");
        assert!((volts_bf_new - 13.65).abs() < 0.01); // Should be 13.65V (hundredths)

        // Test Betaflight < 4.3.0 (tenths)
        let volts_bf_old = convert_vbat_to_volts(136, "Betaflight 4.2.0 (abc123) STM32F7X2");
        assert!((volts_bf_old - 13.6).abs() < 0.01); // Should be 13.6V (tenths)

        // Test EmuFlight (always tenths)
        let volts_emuf = convert_vbat_to_volts(136, "EmuFlight 0.3.5 (abc123) STM32F7X2");
        assert!((volts_emuf - 13.6).abs() < 0.01); // Should be 13.6V (tenths)

        // Test iNav (always hundredths)
        let volts_inav = convert_vbat_to_volts(1365, "iNav 7.1.0 (abc123) STM32F7X2");
        assert!((volts_inav - 13.65).abs() < 0.01); // Should be 13.65V (hundredths)

        // Test amperage conversion (0.01A units)
        let amps = convert_amperage_to_amps(100); // 100 * 0.01 = 1.0A
        assert!((amps - 1.0).abs() < 0.01);
    }

    #[test]
    fn test_frame_stats_default() {
        let stats = FrameStats::default();
        assert_eq!(stats.total_frames, 0);
        assert_eq!(stats.i_frames, 0);
        assert_eq!(stats.p_frames, 0);
        assert_eq!(stats.failed_frames, 0);
    }

    #[test]
    fn test_export_options() {
        let options = ExportOptions {
            csv: true,
            gpx: false,
            event: false,
            output_dir: Some("/tmp".to_string()),
            force_export: false,
        };
        assert_eq!(options.output_dir.as_ref().unwrap(), "/tmp");
        assert!(options.csv);
        assert!(!options.gpx);
        assert!(!options.event);
        assert!(!options.force_export);

        // Test default configuration (all false except output_dir which is None)
        let options = ExportOptions::default();
        assert!(options.output_dir.is_none());
        assert!(!options.csv);
        assert!(!options.gpx);
        assert!(!options.event);
        assert!(!options.force_export);
    }

    #[test]
    fn test_file_extension_validation() {
        let valid_extensions = ["bbl", "bfl", "txt"];
        let invalid_extensions = ["csv", "json", "xml"];

        for ext in valid_extensions {
            let path = PathBuf::from(format!("test.{ext}"));
            let is_valid = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| {
                    let ext_lower = e.to_ascii_lowercase();
                    ext_lower == "bbl" || ext_lower == "bfl" || ext_lower == "txt"
                })
                .unwrap_or(false);
            assert!(is_valid, "Extension {ext} should be valid");
        }

        for ext in invalid_extensions {
            let path = PathBuf::from(format!("test.{ext}"));
            let is_valid = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| {
                    let ext_lower = e.to_ascii_lowercase();
                    ext_lower == "bbl" || ext_lower == "bfl" || ext_lower == "txt"
                })
                .unwrap_or(false);
            assert!(!is_valid, "Extension {ext} should be invalid");
        }
    }

    #[test]
    fn test_glob_pattern_case_insensitive() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("HELIOSPRING_V2_LOG.BBL");
        fs::write(&file_path, b"test").unwrap();

        let pattern = temp_dir
            .path()
            .join("*helio*v2*.bbl")
            .to_str()
            .unwrap()
            .to_string();

        let mut visited = HashSet::new();
        let expanded = expand_input_paths(&[pattern], &mut visited).unwrap();

        assert_eq!(
            expanded.len(),
            1,
            "Lowercase pattern should match uppercase filename"
        );
        assert!(expanded[0].ends_with("HELIOSPRING_V2_LOG.BBL"));
    }

    #[test]
    fn test_glob_pattern_no_false_positive() {
        let temp_dir = tempfile::tempdir().unwrap();
        fs::write(temp_dir.path().join("ABC.TXT"), b"test").unwrap();

        let pattern = temp_dir.path().join("*xyz*").to_str().unwrap().to_string();

        let mut visited = HashSet::new();
        let expanded = expand_input_paths(&[pattern], &mut visited).unwrap();

        assert_eq!(
            expanded.len(),
            0,
            "Non-matching pattern should find no files"
        );
    }

    #[test]
    fn test_bbl_header_creation() {
        let header = BBLHeader {
            firmware_revision: "4.5.0".to_string(),
            board_info: "MAMBAF722".to_string(),
            craft_name: "TestCraft".to_string(),
            data_version: 2,
            looptime: 500,
            log_start_datetime: None,
            i_frame_def: FrameDefinition::new(),
            p_frame_def: FrameDefinition::new(),
            s_frame_def: FrameDefinition::new(),
            g_frame_def: FrameDefinition::new(),
            h_frame_def: FrameDefinition::new(),
            sysconfig: HashMap::new(),
            all_headers: Vec::new(),
        };

        assert_eq!(header.firmware_revision, "4.5.0");
        assert_eq!(header.board_info, "MAMBAF722");
        assert_eq!(header.craft_name, "TestCraft");
        assert_eq!(header.data_version, 2);
        assert_eq!(header.looptime, 500);
    }

    #[test]
    fn test_decoded_frame_creation() {
        let mut data = HashMap::new();
        data.insert("time".to_string(), 1000);
        data.insert("loopIteration".to_string(), 1);

        let frame = DecodedFrame {
            frame_type: 'I',
            timestamp_us: 1000,
            loop_iteration: 1,
            data,
        };

        assert_eq!(frame.frame_type, 'I');
        assert_eq!(frame.timestamp_us, 1000);
        assert_eq!(frame.loop_iteration, 1);
        assert_eq!(frame.data.get("time"), Some(&1000));
    }

    #[test]
    fn test_format_flight_mode_flags() {
        // Test no flags
        assert_eq!(format_flight_mode_flags(0), "0");

        // Test single flags - matches Betaflight flightModeFlags_e enum
        assert_eq!(format_flight_mode_flags(1), "ANGLE_MODE"); // bit 0 = ANGLE_MODE
        assert_eq!(format_flight_mode_flags(2), "HORIZON_MODE"); // bit 1 = HORIZON_MODE
        assert_eq!(format_flight_mode_flags(4), "MAG"); // bit 2 = MAG_MODE
        assert_eq!(format_flight_mode_flags(8), "BARO"); // bit 3 = ALT_HOLD_MODE (old name BARO)
        assert_eq!(format_flight_mode_flags(32), "GPS_HOLD"); // bit 5 = POS_HOLD_MODE (old name GPS_HOLD)
        assert_eq!(format_flight_mode_flags(64), "HEADFREE"); // bit 6 = HEADFREE_MODE
        assert_eq!(format_flight_mode_flags(256), "PASSTHRU"); // bit 8 = PASSTHRU_MODE
        assert_eq!(format_flight_mode_flags(1024), "FAILSAFE_MODE"); // bit 10 = FAILSAFE_MODE
        assert_eq!(format_flight_mode_flags(2048), "GPS_RESCUE_MODE"); // bit 11 = GPS_RESCUE_MODE

        // Test multiple flags (pipe-separated to avoid breaking CSV format)
        assert_eq!(format_flight_mode_flags(3), "ANGLE_MODE|HORIZON_MODE"); // bits 0+1
        assert_eq!(format_flight_mode_flags(6), "HORIZON_MODE|MAG"); // bits 1+2
        assert_eq!(format_flight_mode_flags(7), "ANGLE_MODE|HORIZON_MODE|MAG"); // bits 0+1+2
    }

    #[test]
    fn test_format_state_flags() {
        // Test no flags
        assert_eq!(format_state_flags(0), "0");

        // Test single flags - matches Betaflight stateFlags_t enum
        assert_eq!(format_state_flags(1), "GPS_FIX_HOME"); // bit 0 = GPS_FIX_HOME
        assert_eq!(format_state_flags(2), "GPS_FIX"); // bit 1 = GPS_FIX
        assert_eq!(format_state_flags(4), "CALIBRATE_MAG"); // bit 2 = GPS_FIX_EVER (old name)
        assert_eq!(format_state_flags(8), "SMALL_ANGLE"); // bit 3 = compatibility
        assert_eq!(format_state_flags(16), "FIXED_WING"); // bit 4 = compatibility

        // Test multiple flags (pipe-separated to avoid breaking CSV format)
        assert_eq!(format_state_flags(3), "GPS_FIX_HOME|GPS_FIX"); // bits 0+1
        assert_eq!(format_state_flags(7), "GPS_FIX_HOME|GPS_FIX|CALIBRATE_MAG");
        // bits 0+1+2
    }

    #[test]
    fn test_format_failsafe_phase() {
        // Expected strings are FLIGHT_LOG_FAILSAFE_PHASE_NAME in blackbox-tools
        // src/blackbox_fielddefs.c at 49e18cac31e657f9bdb1ecccc32bd401803f66f6
        let expected = [
            "IDLE",
            "RX_LOSS_DETECTED",
            "LANDING",
            "LANDED",
            "FAILSAFE_RX_LOSS_MONITORING",
            "FAILSAFE_RX_LOSS_RECOVERED",
            "GPS_RESCUE",
            "AUTOPILOT",
        ];
        for (phase, name) in expected.iter().enumerate() {
            assert_eq!(format_failsafe_phase(phase as i32), *name, "phase {phase}");
        }

        // Values past FLIGHT_LOG_FAILSAFE_PHASE_COUNT (8) print as raw integers
        assert_eq!(format_failsafe_phase(8), "8");
        assert_eq!(format_failsafe_phase(99), "99");
        assert_eq!(format_failsafe_phase(-1), "-1");
        assert_eq!(format_failsafe_phase(i32::MAX), "2147483647");
    }

    fn parse_args(args: &[&str]) -> Result<clap::ArgMatches, clap::Error> {
        let mut argv = vec!["bbl_parser", "log.bbl"];
        argv.extend_from_slice(args);
        build_command().try_get_matches_from(argv)
    }

    #[test]
    fn test_unit_flags_default_to_historic_output() {
        let matches = parse_args(&[]).unwrap();
        assert_eq!(unit_options_from_matches(&matches), UnitOptions::default());
        assert!(matches.get_one::<f64>("alt-offset").is_none());
    }

    #[test]
    fn test_unit_flags_parse_valid_values() {
        let matches = parse_args(&[
            "--unit-vbat",
            "MV",
            "--unit-amperage",
            "mA",
            "--unit-flags",
            "raw",
            "--unit-frame-time",
            "ms",
            "--unit-height",
            "ft",
            "--unit-rotation",
            "rad/s",
            "--unit-acceleration",
            "m/s2",
            "--alt-offset",
            "-2.5",
        ])
        .unwrap();
        let units = unit_options_from_matches(&matches);
        assert_eq!(units.vbat, VbatUnit::MilliVolts);
        assert_eq!(units.amperage, AmperageUnit::MilliAmps);
        assert_eq!(units.flags, FlagsUnit::Raw);
        assert_eq!(units.frame_time, FrameTimeUnit::Milliseconds);
        assert_eq!(units.height, Some(HeightUnit::Feet));
        assert_eq!(units.rotation, RotationUnit::RadiansPerSecond);
        assert_eq!(units.acceleration, AccelerationUnit::MetersPerSecondSquared);
        assert_eq!(matches.get_one::<f64>("alt-offset"), Some(&-2.5));
    }

    #[test]
    fn test_unit_flags_reject_invalid_values() {
        for args in [
            ["--unit-vbat", "ft"],
            ["--unit-vbat", ""],
            ["--unit-amperage", "V"],
            ["--unit-flags", "mV"],
            ["--unit-frame-time", "min"],
            ["--unit-height", "kph"],
            ["--unit-rotation", "g"],
            ["--unit-acceleration", "deg/s"],
            ["--unit-vbat", "mV;"],
            ["--alt-offset", "abc"],
            ["--alt-offset", "nan"],
            ["--alt-offset", "inf"],
        ] {
            assert!(parse_args(&args).is_err(), "{args:?} must be rejected");
        }
        assert!(parse_args(&["--unit-vbat"]).is_err());
        assert!(parse_args(&["--unit-vbat", "V", "--unit-vbat", "mV"]).is_err());
        assert!(parse_args(&["--stdout", "--alt-offset", "1"]).is_err());
        assert!(parse_args(&["--unit-gps-speed", "knots"]).is_err());
        assert!(parse_args(&["--unit-gps-speed"]).is_err());
        assert!(parse_args(&["--alt-offset"]).is_err());
        assert!(parse_args(&["--alt-offset", "--raw"]).is_err());
        assert!(parse_args(&["--merge-gps=yes"]).is_err());
        assert!(parse_args(&["--raw", "--raw"]).is_err());
    }

    #[test]
    fn test_raw_and_merge_gps_flags() {
        let matches =
            parse_args(&["--raw", "--unit-vbat", "mV", "--unit-gps-speed", "KPH"]).unwrap();
        let units = unit_options_from_matches(&matches);
        // --raw wins over the other conversions, except the GPS speed format
        assert!(units.raw);
        assert_eq!(units.vbat, VbatUnit::Raw);
        assert_eq!(units.gps_speed, GpsSpeedUnit::KilometersPerHour);
        assert_eq!(units.flags, FlagsUnit::Flags);
        assert!(!units.merge_gps);
        let matches = parse_args(&["--raw", "--unit-flags", "raw"]).unwrap();
        assert_eq!(unit_options_from_matches(&matches).flags, FlagsUnit::Raw);
        let matches = parse_args(&["--merge-gps", "--unit-gps-speed", "mph"]).unwrap();
        let units = unit_options_from_matches(&matches);
        assert!(units.merge_gps && !units.raw);
        assert_eq!(units.gps_speed, GpsSpeedUnit::MilesPerHour);
    }
}
