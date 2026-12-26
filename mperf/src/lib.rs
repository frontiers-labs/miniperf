mod code_runtime;
mod counter_selection;
mod disassembly;
mod doctor;
mod event_dispatcher;
mod events_export;
mod postprocess;
mod query;
mod record;
mod report;
mod roofline;
mod source;
mod stat;
mod tui;
mod utils;

use std::{
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::Result;
use clap::{Parser, Subcommand};

use doctor::do_doctor;
use events_export::do_events_export;
use mperf_data::Scenario;
use query::{QueryFormat, do_query};
use record::do_record;
use report::{ReportOptions, do_report};
use stat::do_stat;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    List,
    /// Diagnose this host's profiling readiness.
    Doctor {
        /// Restrict readiness checks to one scenario.
        #[arg(short, long)]
        scenario: Option<Scenario>,
    },
    Stat {
        #[arg(short, long)]
        pid: Option<u32>,
        /// Comma-separated event names (use `mperf list` to discover them).
        #[arg(short = 'e', long = "event", value_delimiter = ',')]
        events: Vec<String>,
        /// Render the host Top-down methodology instead of the flat stat table.
        #[arg(long)]
        topdown: bool,
        /// Maximum Top-down tree level to display (default: 1).
        #[arg(short = 'l', long, default_value_t = 1)]
        level: u8,
        /// Stop collecting stats after this duration (for example `1s` or `500ms`).
        #[arg(long, value_parser = parse_duration)]
        duration: Option<std::time::Duration>,
        /// Delay before enabling counters in milliseconds (`-1` starts disabled until `--control` enables).
        #[arg(short = 'D', long, allow_hyphen_values = true, value_parser = parse_delay_ms)]
        delay: Option<i64>,
        /// External control channel (`fifo:<ctl>[,<ack>]`) accepting `enable`, `disable`, `stop`, `ping`.
        #[arg(long, value_name = "SPEC", value_parser = libprof::ControlSpec::parse)]
        control: Option<libprof::ControlSpec>,
        #[arg(last = true)]
        command: Vec<String>,
    },
    Record {
        #[arg(short, long)]
        scenario: Scenario,
        /// Roofline accounting implementation. The default probes the workload and host.
        #[arg(long, value_enum, default_value_t = roofline::BackendKind::Auto)]
        roofline_backend: roofline::BackendKind,
        /// QEMU user-mode binary; auto-detected from the guest ELF when omitted.
        #[arg(long)]
        qemu: Option<PathBuf>,
        /// QEMU plugin shared library; defaults to the artifact next to mperf.
        #[arg(long)]
        qemu_plugin: Option<PathBuf>,
        /// Extra argument passed to QEMU before the guest executable.
        #[arg(long, allow_hyphen_values = true)]
        qemu_arg: Vec<String>,
        /// DynamoRIO drrun launcher or build/bundle directory; defaults to the bundle next to mperf or PATH.
        #[arg(long)]
        dynamorio: Option<PathBuf>,
        /// miniperf DynamoRIO client shared library; normally discovered automatically.
        #[arg(long)]
        dynamorio_client: Option<PathBuf>,
        #[arg(short, long)]
        output_directory: String,
        #[arg(short, long)]
        pid: Option<u32>,
        /// Stop a recording after this duration (for example `10s` or `2m`).
        #[arg(long, value_parser = parse_duration)]
        duration: Option<std::time::Duration>,
        /// Target sampling frequency in Hz (capped safely by `perf_event_max_sample_rate`).
        #[arg(short = 'F', long = "freq", conflicts_with = "count", value_parser = parse_positive_u64)]
        freq: Option<u64>,
        /// Fixed event period between overflow samples (alternative to `-F`).
        #[arg(short = 'c', long = "count", conflicts_with = "freq", value_parser = parse_positive_u64)]
        count: Option<u64>,
        /// Delay before enabling sampling in milliseconds (`-1` starts disabled until `--control` enables).
        #[arg(short = 'D', long, allow_hyphen_values = true, value_parser = parse_delay_ms)]
        delay: Option<i64>,
        /// External control channel (`fifo:<ctl>[,<ack>]`) accepting `enable`, `disable`, `stop`, `ping`.
        #[arg(long, value_name = "SPEC", value_parser = libprof::ControlSpec::parse)]
        control: Option<libprof::ControlSpec>,
        /// User stack dump size per sample for DWARF unwinding (for example `32k` or `16384`).
        #[arg(long, value_parser = parse_stack_size)]
        stack_size: Option<u32>,
        /// Capture libc allocation lifetimes; sample only stack attribution.
        #[arg(long, value_enum)]
        allocations: Option<source::AllocationMode>,
        /// Extract function disassembly with objdump during postprocessing (opt-in; slow on large binaries).
        #[arg(long)]
        disassemble: bool,
        /// Snapshot UTF-8 text files under this source directory (repeatable; may include secrets).
        #[arg(long, value_name = "DIR")]
        source: Vec<PathBuf>,
        /// Omit a file or subtree, absolute or relative to each source directory (repeatable).
        #[arg(long, value_name = "PATH", requires = "source")]
        exclude_source: Vec<PathBuf>,
        /// Omit executable code under this path from the code snapshot (repeatable).
        #[arg(long, value_name = "PATH")]
        exclude_module: Vec<PathBuf>,
        #[arg(last = true)]
        command: Vec<String>,
    },
    Show {
        result_directory: String,
    },
    EventsExport {
        result_directory: String,
    },
    /// Validate a session directory after a crash, quarantining segments
    /// that were left without a footer.
    Recover {
        result_directory: String,
    },
    /// Summarize a recording (validity, bottleneck, inclusive subsystems) or compare two recordings.
    Report {
        result_directory: String,
        /// Output format.
        #[arg(short, long, value_enum, default_value_t = QueryFormat::Text)]
        format: QueryFormat,
        /// Number of top functions, loops, or allocation sites to display.
        #[arg(long, default_value_t = report::DEFAULT_TOP, value_parser = parse_positive_usize)]
        top: usize,
        /// Scope breakdown to samples whose call stack contains this function substring.
        #[arg(long, value_name = "PATTERN")]
        subtree: Option<String>,
        /// Show immediate callers of functions matching this substring.
        #[arg(long, value_name = "PATTERN")]
        callers: Option<String>,
        /// Compare this recording against a baseline recording directory.
        #[arg(long, value_name = "BEFORE_DIR")]
        compare: Option<String>,
    },
    /// Run one read-only SQL query against recorded performance data.
    Query {
        /// Result directory followed by one quoted SQL statement. Use
        /// `mperf query help` for the complete guide.
        #[arg(value_names = ["RESULT_DIRECTORY", "SQL"], num_args = 0..=3)]
        arguments: Vec<String>,
        #[command(flatten)]
        code: query::CodeOptions,
        /// Output format.
        #[arg(short, long, value_enum, default_value_t = QueryFormat::Text)]
        format: QueryFormat,
        /// Read SQL from a file instead of the command line. Use `-` for stdin.
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
        /// Maximum rows emitted, independent of any SQL LIMIT.
        #[arg(long, default_value_t = 50, value_parser = query::parse_max_rows)]
        max_rows: usize,
    },
}

fn parse_duration(value: &str) -> std::result::Result<std::time::Duration, String> {
    let (number, multiplier) = if let Some(value) = value.strip_suffix("ms") {
        (value, 0.001)
    } else if let Some(value) = value.strip_suffix('s') {
        (value, 1.0)
    } else if let Some(value) = value.strip_suffix('m') {
        (value, 60.0)
    } else if let Some(value) = value.strip_suffix('h') {
        (value, 3600.0)
    } else {
        (value, 1.0)
    };
    let number = number
        .parse::<f64>()
        .map_err(|_| format!("invalid duration '{value}'"))?;
    if !number.is_finite() || number <= 0.0 {
        return Err("duration must be a positive finite value".to_string());
    }
    Ok(std::time::Duration::from_secs_f64(number * multiplier))
}

fn parse_stack_size(value: &str) -> std::result::Result<u32, String> {
    let trimmed = value.trim();
    let (number, multiplier) = if let Some(v) = trimmed
        .strip_suffix("KiB")
        .or_else(|| trimmed.strip_suffix("kib"))
        .or_else(|| trimmed.strip_suffix("KB"))
        .or_else(|| trimmed.strip_suffix("kb"))
        .or_else(|| trimmed.strip_suffix('K'))
        .or_else(|| trimmed.strip_suffix('k'))
    {
        (v, 1024_u64)
    } else if let Some(v) = trimmed
        .strip_suffix('B')
        .or_else(|| trimmed.strip_suffix('b'))
    {
        (v, 1_u64)
    } else {
        (trimmed, 1_u64)
    };
    let parsed = number
        .parse::<u64>()
        .map_err(|_| format!("invalid stack size '{value}'"))?;
    let bytes = parsed
        .checked_mul(multiplier)
        .ok_or_else(|| format!("stack size '{value}' is too large"))?;
    if bytes == 0 || bytes > 65_528 || !bytes.is_multiple_of(8) {
        return Err(
            "stack size must be a positive multiple of 8 bytes and at most 65528 bytes (e.g. 16k, 32k)"
                .to_string(),
        );
    }
    Ok(bytes as u32)
}

fn parse_positive_u64(value: &str) -> std::result::Result<u64, String> {
    let parsed = value
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("invalid positive integer '{value}'"))?;
    if parsed == 0 {
        return Err("value must be greater than zero".to_string());
    }
    Ok(parsed)
}

fn parse_positive_usize(value: &str) -> std::result::Result<usize, String> {
    let parsed = value
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("invalid positive integer '{value}'"))?;
    if parsed == 0 {
        return Err("value must be greater than zero".to_string());
    }
    Ok(parsed)
}

fn parse_delay_ms(value: &str) -> std::result::Result<i64, String> {
    let parsed = value
        .trim()
        .parse::<i64>()
        .map_err(|_| format!("invalid delay '{value}'"))?;
    if parsed < -1 {
        return Err("delay must be -1 (start disabled) or a non-negative millisecond value".into());
    }
    Ok(parsed)
}

/// Parse the command line and run the miniperf application.
pub async fn run() -> Result<()> {
    let args = Cli::parse();

    match args.command {
        Commands::Stat {
            pid,
            events,
            topdown,
            level,
            duration,
            delay,
            control,
            command,
        } => {
            if delay == Some(-1) && control.is_none() {
                anyhow::bail!("--delay -1 requires --control fifo:<ctl>[,<ack>]");
            }
            do_stat(
                pid,
                command,
                events,
                topdown.then_some(level),
                duration,
                delay,
                control,
            )
        }
        Commands::Doctor { scenario } => do_doctor(scenario),
        Commands::List => {
            let events = libprof::list_supported_counters(libprof::DriverKind::Default);
            for event in events {
                println!("{} - {}", event.name(), event.description());
            }
            Ok(())
        }
        Commands::Record {
            scenario,
            roofline_backend,
            qemu,
            qemu_plugin,
            qemu_arg,
            dynamorio,
            dynamorio_client,
            output_directory,
            pid,
            duration,
            freq,
            count,
            delay,
            control,
            stack_size,
            allocations,
            disassemble,
            source,
            exclude_source,
            exclude_module,
            command,
        } => {
            if delay == Some(-1) && control.is_none() {
                anyhow::bail!("--delay -1 requires --control fifo:<ctl>[,<ack>]");
            }
            let cadence = match (freq, count) {
                (Some(hz), None) => Some(libprof::SampleCadence::Frequency(hz)),
                (None, Some(period)) => Some(libprof::SampleCadence::Period(period)),
                (None, None) => None,
                (Some(_), Some(_)) => unreachable!("clap enforces --freq/--count conflict"),
            };
            let allocations = allocations.unwrap_or(if scenario == Scenario::Mem {
                source::AllocationMode::Metadata
            } else {
                source::AllocationMode::Off
            });
            let roofline = roofline::Options {
                allocations,
                backend: roofline_backend,
                qemu,
                qemu_plugin,
                qemu_args: qemu_arg,
                dynamorio,
                dynamorio_client,
            };
            roofline.validate_for(scenario)?;

            if std::fs::exists(&output_directory)? {
                return Err(Into::<anyhow::Error>::into(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("'{output_directory}' already exists"),
                ))
                .context("profiling results must be put in different directories"));
            }
            std::fs::create_dir_all(&output_directory)?;
            let output_directory = PathBuf::from_str(&output_directory)?;
            let recorded = do_record(
                scenario,
                &output_directory,
                pid,
                command,
                record::RecordOptions {
                    roofline,
                    duration,
                    cadence,
                    delay_ms: delay,
                    control,
                    stack_size,
                    allocations,
                    disassemble,
                    code: mperf_code::capture::Options {
                        source,
                        exclude_source,
                        exclude_module,
                    },
                },
            )
            .await;
            // Without info.json there is no recording here, only whatever
            // segments the dispatcher had opened when the run failed. Keeping
            // that directory hands the viewer files it cannot open and makes
            // the obvious retry, the same `-o` path, refuse to run.
            if recorded.is_err() && !output_directory.join("info.json").exists() {
                let _ = std::fs::remove_dir_all(&output_directory);
            }
            recorded
        }
        Commands::Show { result_directory } => tui::tui_main(Path::new(&result_directory)).await,
        Commands::Recover { result_directory } => {
            let report = store::recover_session(Path::new(&result_directory))?;
            println!("{} healthy segment(s)", report.healthy);
            for file in &report.quarantined {
                println!("quarantined {}", file.display());
            }
            if report.quarantined.is_empty() {
                println!("no crash-damaged segments found");
            }
            Ok(())
        }
        Commands::EventsExport { result_directory } => {
            do_events_export(Path::new(&result_directory));
            Ok(())
        }
        Commands::Report {
            result_directory,
            format,
            top,
            subtree,
            callers,
            compare,
        } => do_report(
            &result_directory,
            ReportOptions {
                format,
                top,
                subtree,
                callers,
                compare,
            },
        ),
        Commands::Query {
            arguments,
            code,
            format,
            file,
            max_rows,
        } => do_query(arguments, file, format, max_rows, code),
    }
}
