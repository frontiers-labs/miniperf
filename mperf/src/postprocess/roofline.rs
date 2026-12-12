use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use anyhow::{Context, Result};
use mperf_data::{ProcMapEntry, RecordInfo, ScenarioInfo};
use object::{Object, ObjectSegment};
use serde::Deserialize;

use crate::utils;
use store::{Columns, Session as Tables};

type ThreadInterval = (u32, u64, u64);

/// Cumulative system-wide DRAM bytes recorded during the timed run, as a
/// step-free curve that can be integrated over an arbitrary time window.
struct BandwidthTimeline {
    samples: Vec<(u64, u64)>,
}

impl BandwidthTimeline {
    fn load(res_dir: &Path) -> Result<Option<Self>> {
        let samples =
            super::memory::parse_bandwidth_samples(&res_dir.join("memory-bandwidth.txt"))?
                .into_iter()
                .map(|sample| {
                    (
                        sample.timestamp,
                        sample.read_bytes.saturating_add(sample.write_bytes),
                    )
                })
                .collect::<Vec<_>>();
        Ok((samples.len() >= 2).then_some(Self { samples }))
    }

    fn cumulative_at(&self, timestamp: u64) -> f64 {
        match self
            .samples
            .binary_search_by_key(&timestamp, |(time, _)| *time)
        {
            Ok(index) => self.samples[index].1 as f64,
            Err(0) => self.samples[0].1 as f64,
            Err(index) if index == self.samples.len() => {
                self.samples[self.samples.len() - 1].1 as f64
            }
            Err(index) => {
                let (before_time, before_bytes) = self.samples[index - 1];
                let (after_time, after_bytes) = self.samples[index];
                let span = after_time.saturating_sub(before_time) as f64;
                let fraction = if span == 0.0 {
                    0.0
                } else {
                    (timestamp - before_time) as f64 / span
                };
                before_bytes as f64 + (after_bytes - before_bytes) as f64 * fraction
            }
        }
    }

    /// Bytes observed inside `intervals`, or `None` when nothing was observed
    /// and a measured denominator would be meaningless.
    fn bytes_in(&self, intervals: &[(u64, u64)]) -> Option<i64> {
        let bytes: f64 = intervals
            .iter()
            .map(|(start, end)| self.cumulative_at(*end) - self.cumulative_at(*start))
            .sum();
        (bytes >= 1.0).then_some(bytes as i64)
    }
}

/// Derived Roofline tables: `roofline_loops` and `roofline_loop_threads`
/// populated from the binary-instrumentation (QEMU / DynamoRIO) accounting
/// artifacts and native PMU sample timing.
pub(crate) fn process(tables: &Tables, record_info: &RecordInfo, res_dir: &Path) -> Result<()> {
    let ScenarioInfo::Roofline(info) = &record_info.scenario_info else {
        return Ok(());
    };
    let mut rows = Vec::new();
    if let Some(artifact) = binary_loop_artifact(info, res_dir)? {
        collect_binary_loops(tables, info, artifact, res_dir, &mut rows)?;
    } else if info
        .method
        .as_deref()
        .is_some_and(|method| method.accounting == "qemu" && method.performance == "qemu")
    {
        collect_emulated_whole_process(res_dir, &mut rows)?;
    }
    tables.write("roofline_loop_threads", loop_thread_columns(&rows)?)?;
    tables.write("roofline_loops", loop_columns(rows)?)
}

/// `roofline_loop_threads`: each accounting-run thread's share of a loop.
fn loop_thread_columns(rows: &[LoopRow]) -> Result<store::arrow::record_batch::RecordBatch> {
    let entries = rows
        .iter()
        .flat_map(|row| row.threads.iter().map(move |thread| (row, thread)))
        .collect::<Vec<_>>();
    let mut columns = Columns::default();
    columns.text_opt(
        "module_offset",
        entries
            .iter()
            .map(|(row, _)| row.module_offset.clone())
            .collect(),
    );
    columns.text(
        "function_name",
        entries
            .iter()
            .map(|(row, _)| row.function_name.clone())
            .collect(),
    );
    columns.i64("line", entries.iter().map(|(row, _)| row.line).collect());
    type Pick = fn(&BinaryLoopThread) -> u64;
    let picks: [(&str, Pick); 10] = [
        ("thread", |t| t.thread as u64),
        ("executions", |t| t.executions),
        ("arch_bytes_load", |t| t.arch_bytes_load),
        ("arch_bytes_store", |t| t.arch_bytes_store),
        ("scalar_int_ops", |t| t.scalar_int_ops),
        ("scalar_float_ops", |t| t.scalar_float_ops),
        ("scalar_double_ops", |t| t.scalar_double_ops),
        ("vector_int_ops", |t| t.vector_int_ops),
        ("vector_float_ops", |t| t.vector_float_ops),
        ("vector_double_ops", |t| t.vector_double_ops),
    ];
    for (name, pick) in picks {
        columns.i64(
            name,
            entries
                .iter()
                .map(|(_, thread)| pick(thread) as i64)
                .collect(),
        );
    }
    columns.finish()
}

#[derive(Deserialize)]
struct NativeTimingArtifact {
    start_ns: u64,
    end_ns: u64,
}

/// Whole-process fallback row for cross-architecture QEMU emulation-analysis
/// runs where native PMU sampling is unavailable.
fn collect_emulated_whole_process(res_dir: &Path, rows: &mut Vec<LoopRow>) -> Result<()> {
    let timing_path = res_dir.join("memory-native.json");
    let counts_path = res_dir.join("qemu-roofline.counts");
    if !timing_path.is_file() || !counts_path.is_file() {
        return Ok(());
    }
    let timing: NativeTimingArtifact = serde_json::from_reader(
        std::fs::File::open(&timing_path)
            .with_context(|| format!("open '{}'", timing_path.display()))?,
    )
    .with_context(|| format!("parse '{}'", timing_path.display()))?;
    let counts_text = std::fs::read_to_string(&counts_path)
        .with_context(|| format!("read '{}'", counts_path.display()))?;
    let mut values = HashMap::new();
    for line in counts_text.lines().filter(|line| !line.trim().is_empty()) {
        if let Some((name, raw)) = line.split_once('=')
            && let Ok(parsed) = raw.parse::<u64>()
        {
            values.insert(name, parsed);
        }
    }
    let get = |name: &str| values.get(name).copied().unwrap_or(0);
    let executable = std::fs::File::open(res_dir.join("qemu-roofline.loops.json"))
        .ok()
        .and_then(|file| serde_json::from_reader::<_, BinaryLoopFile>(file).ok())
        .map(|artifact| artifact.executable)
        .unwrap_or_default();
    let duration_ns = timing.end_ns.saturating_sub(timing.start_ns);
    let bandwidth = BandwidthTimeline::load(res_dir)?;
    rows.push(LoopRow {
        module_offset: None,
        function_name: "[QEMU whole process]".to_owned(),
        file_name: executable,
        line: 0,
        trip_count: None,
        duration_ns: Some(duration_ns),
        cpu_time_ns: Some(duration_ns),
        thread_count: 1,
        accounting_threads: None,
        timing_samples: 1,
        timing_relative_error: None,
        timing_quality: "emulation-analysis",
        measured_dram_bytes: bandwidth
            .as_ref()
            .and_then(|timeline| timeline.bytes_in(&[(timing.start_ns, timing.end_ns)])),
        counts: LoopCounts {
            scalar_int_ops: get("scalar_int_ops"),
            scalar_float_ops: get("scalar_float_ops"),
            scalar_double_ops: get("scalar_double_ops"),
            vector_int_ops: get("vector_int_ops"),
            vector_float_ops: get("vector_float_ops"),
            vector_double_ops: get("vector_double_ops"),
            bytes_load: get("dram_bytes_load"),
            bytes_store: get("dram_bytes_store"),
            arch_bytes_load: get("bytes_load"),
            arch_bytes_store: get("bytes_store"),
            unclassified_instructions: get("unclassified_instructions"),
        },
        threads: Vec::new(),
    });
    Ok(())
}

#[derive(Deserialize)]
struct BinaryLoopFile {
    format_version: u32,
    executable: String,
    loops: Vec<BinaryLoop>,
}

#[derive(Deserialize)]
struct BinaryLoop {
    module_offset: String,
    function: Option<String>,
    file: Option<String>,
    line: Option<u32>,
    trip_count: u64,
    block_ranges: Vec<BinaryBlockRange>,
    inclusive: LoopCounts,
    #[serde(default)]
    threads: Vec<BinaryLoopThread>,
}

/// One accounting-run thread's share of a loop's work.
#[derive(Deserialize)]
struct BinaryLoopThread {
    thread: u32,
    executions: u64,
    scalar_int_ops: u64,
    scalar_float_ops: u64,
    scalar_double_ops: u64,
    vector_int_ops: u64,
    vector_float_ops: u64,
    vector_double_ops: u64,
    arch_bytes_load: u64,
    arch_bytes_store: u64,
}

#[derive(Deserialize)]
struct BinaryBlockRange {
    module_start: String,
    module_end: String,
}

#[derive(Default, Deserialize)]
struct LoopCounts {
    scalar_int_ops: u64,
    scalar_float_ops: u64,
    scalar_double_ops: u64,
    vector_int_ops: u64,
    vector_float_ops: u64,
    vector_double_ops: u64,
    bytes_load: u64,
    bytes_store: u64,
    arch_bytes_load: u64,
    arch_bytes_store: u64,
    unclassified_instructions: u64,
}

struct ModuleMapping {
    runtime_start: u64,
    runtime_end: u64,
    svma_start: u64,
}

struct BinaryTimingSample {
    timestamp: u64,
    thread: u32,
    /// CPU time the thread accumulated since its previous sample, scaled up
    /// by the share of that time the counter group was actually scheduled.
    cpu_ns: u64,
    module_address: u64,
}

fn binary_loop_artifact(
    roofline_info: &mperf_data::RooflineInfo,
    res_dir: &Path,
) -> Result<Option<BinaryLoopFile>> {
    let Some(method) = roofline_info.method.as_deref() else {
        return Ok(None);
    };
    if !matches!(method.accounting.as_str(), "qemu" | "dynamorio") || method.performance != "native"
    {
        return Ok(None);
    }
    let artifact_path = res_dir.join("qemu-roofline.loops.json");
    if !artifact_path.is_file() {
        anyhow::bail!(
            "native QEMU Roofline recording is missing '{}'",
            artifact_path.display()
        );
    }
    let artifact: BinaryLoopFile = serde_json::from_reader(
        std::fs::File::open(&artifact_path)
            .with_context(|| format!("open binary loop artifact '{}'", artifact_path.display()))?,
    )
    .with_context(|| format!("parse binary loop artifact '{}'", artifact_path.display()))?;
    if !matches!(artifact.format_version, 3 | 4) {
        anyhow::bail!(
            "unsupported binary loop artifact version {}",
            artifact.format_version
        );
    }
    Ok(Some(artifact))
}

/// One row of `roofline_loops`.
struct LoopRow {
    module_offset: Option<String>,
    function_name: String,
    file_name: String,
    line: i64,
    trip_count: Option<u64>,
    duration_ns: Option<u64>,
    cpu_time_ns: Option<u64>,
    thread_count: u32,
    /// Threads that executed the loop in the accounting run, when the engine
    /// kept a thread identity per block.
    accounting_threads: Option<u32>,
    timing_samples: u64,
    timing_relative_error: Option<f64>,
    timing_quality: &'static str,
    measured_dram_bytes: Option<i64>,
    counts: LoopCounts,
    threads: Vec<BinaryLoopThread>,
}

fn loop_columns(rows: Vec<LoopRow>) -> Result<store::arrow::record_batch::RecordBatch> {
    let mut columns = Columns::default();
    let column = |pick: fn(&LoopRow) -> i64| rows.iter().map(pick).collect::<Vec<_>>();
    columns.text_opt(
        "module_offset",
        rows.iter().map(|row| row.module_offset.clone()).collect(),
    );
    columns.text(
        "function_name",
        rows.iter().map(|row| row.function_name.clone()).collect(),
    );
    columns.text(
        "file_name",
        rows.iter().map(|row| row.file_name.clone()).collect(),
    );
    columns.i64("line", column(|row| row.line));
    columns.i64_opt(
        "trip_count",
        rows.iter()
            .map(|row| row.trip_count.map(|v| v as i64))
            .collect(),
    );
    columns.i64_opt(
        "duration_ns",
        rows.iter()
            .map(|row| row.duration_ns.map(|v| v as i64))
            .collect(),
    );
    columns.i64_opt(
        "cpu_time_ns",
        rows.iter()
            .map(|row| row.cpu_time_ns.map(|v| v as i64))
            .collect(),
    );
    columns.i64("thread_count", column(|row| row.thread_count as i64));
    columns.i64_opt(
        "accounting_threads",
        rows.iter()
            .map(|row| row.accounting_threads.map(|v| v as i64))
            .collect(),
    );
    columns.i64("timing_samples", column(|row| row.timing_samples as i64));
    columns.f64_opt(
        "timing_relative_error",
        rows.iter().map(|row| row.timing_relative_error).collect(),
    );
    columns.text(
        "timing_quality",
        rows.iter()
            .map(|row| row.timing_quality.to_owned())
            .collect(),
    );
    columns.i64_opt(
        "measured_dram_bytes",
        rows.iter().map(|row| row.measured_dram_bytes).collect(),
    );
    type Pick = fn(&LoopCounts) -> u64;
    let counters: [(&str, Pick); 10] = [
        ("bytes_load", |c| c.bytes_load),
        ("bytes_store", |c| c.bytes_store),
        ("arch_bytes_load", |c| c.arch_bytes_load),
        ("arch_bytes_store", |c| c.arch_bytes_store),
        ("scalar_int_ops", |c| c.scalar_int_ops),
        ("scalar_float_ops", |c| c.scalar_float_ops),
        ("scalar_double_ops", |c| c.scalar_double_ops),
        ("vector_int_ops", |c| c.vector_int_ops),
        ("vector_float_ops", |c| c.vector_float_ops),
        ("vector_double_ops", |c| c.vector_double_ops),
    ];
    for (name, pick) in counters {
        columns.i64(
            name,
            rows.iter().map(|row| pick(&row.counts) as i64).collect(),
        );
    }
    columns.finish()
}

/// Attribute native sample time to the loops discovered by the binary backends.
fn collect_binary_loops(
    tables: &Tables,
    roofline_info: &mperf_data::RooflineInfo,
    artifact: BinaryLoopFile,
    res_dir: &Path,
    rows: &mut Vec<LoopRow>,
) -> Result<()> {
    let executable = Path::new(&artifact.executable);
    let object_data = std::fs::read(executable)
        .with_context(|| format!("read Roofline executable '{}'", executable.display()))?;
    let object = object::File::parse(object_data.as_slice())
        .with_context(|| format!("parse Roofline executable '{}'", executable.display()))?;
    let modules = utils::load_modules(tables.connection())?;
    let mappings =
        executable_mappings(&modules, roofline_info.perf_pid as u32, executable, &object);
    if mappings.is_empty() {
        anyhow::bail!(
            "native Roofline samples have no executable mapping for '{}'",
            executable.display()
        );
    }

    let mut samples = Vec::new();
    if tables
        .columns("pmu_counters")
        .iter()
        .any(|column| column == "os_cpu_clock")
    {
        let mut statement = tables.connection().prepare(
            "SELECT timestamp, thread_id, ip, os_cpu_clock, confidence FROM pmu_counters
             WHERE process_id = ? AND os_cpu_clock > 0 AND ip != 0
             ORDER BY timestamp",
        )?;
        let timings = statement
            .query_map([roofline_info.perf_pid as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                ))
            })?
            .collect::<store::duckdb::Result<Vec<_>>>()?;
        for (timestamp, thread, ip, cpu_ns, confidence) in timings {
            if let Some(module_address) = normalize_sample_ip(ip, &mappings) {
                // A multiplexed group only counts while it is scheduled;
                // the thread ran the whole time.
                let scheduled = confidence
                    .filter(|share| share.is_finite() && *share > 0.0 && *share <= 1.0)
                    .unwrap_or(1.0);
                samples.push(BinaryTimingSample {
                    timestamp: timestamp.max(0) as u64,
                    thread: thread.max(0) as u32,
                    cpu_ns: (cpu_ns.max(0) as f64 / scheduled) as u64,
                    module_address,
                });
            }
        }
    }

    let bandwidth = BandwidthTimeline::load(res_dir)?;

    for loop_info in artifact.loops {
        let ranges = loop_info
            .block_ranges
            .iter()
            .map(|range| {
                Ok((
                    parse_hex_address(&range.module_start)?,
                    parse_hex_address(&range.module_end)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let observations = samples
            .iter()
            .filter(|sample| {
                ranges.iter().any(|(start, end)| {
                    sample.module_address >= *start && sample.module_address < *end
                })
            })
            .map(|sample| {
                (
                    sample.thread,
                    sample.timestamp.saturating_sub(sample.cpu_ns),
                    sample.timestamp,
                )
            })
            .collect::<Vec<_>>();
        let sample_count = observations.len() as u64;
        let timing = LoopTiming::from_intervals(observations);
        let relative_error = timing.relative_error(sample_count);
        let quality = match (
            loop_info.inclusive.unclassified_instructions == 0,
            relative_error,
        ) {
            (false, _) => "unclassified-instructions",
            (true, Some(error)) if error <= 0.10 => "high-confidence",
            (true, Some(error)) if error <= 0.20 => "low-confidence",
            _ => "insufficient-samples",
        };
        rows.push(LoopRow {
            module_offset: Some(loop_info.module_offset),
            function_name: loop_info
                .function
                .unwrap_or_else(|| "[unknown loop]".to_owned()),
            file_name: loop_info.file.unwrap_or_default(),
            line: loop_info.line.unwrap_or_default() as i64,
            trip_count: Some(loop_info.trip_count),
            duration_ns: (sample_count > 0).then(|| timing.wall_ns()),
            cpu_time_ns: (sample_count > 0).then_some(timing.cpu_ns),
            thread_count: timing.threads,
            accounting_threads: (!loop_info.threads.is_empty())
                .then_some(loop_info.threads.len() as u32),
            timing_samples: sample_count,
            timing_relative_error: relative_error,
            timing_quality: quality,
            measured_dram_bytes: bandwidth
                .as_ref()
                .and_then(|timeline| timeline.bytes_in(&timing.wall)),
            counts: loop_info.inclusive,
            threads: loop_info.threads,
        });
    }

    Ok(())
}

fn executable_mappings<'data>(
    modules: &[ProcMapEntry],
    pid: u32,
    executable: &Path,
    object: &object::File<'data>,
) -> Vec<ModuleMapping> {
    modules
        .iter()
        .filter(|mapping| mapping.pid == pid)
        .filter(|mapping| paths_refer_to_same_file(Path::new(&mapping.filename), executable))
        .filter_map(|mapping| {
            let mapping_offset = mapping.offset as u64;
            let segment = object
                .segments()
                .filter(|segment| {
                    let (file_offset, file_size) = segment.file_range();
                    mapping_offset >= (file_offset & !0xfff)
                        && mapping_offset < file_offset.saturating_add(file_size)
                })
                .min_by_key(|segment| segment.file_range().0.abs_diff(mapping_offset))?;
            let (file_offset, _) = segment.file_range();
            Some(ModuleMapping {
                runtime_start: mapping.address as u64,
                runtime_end: mapping.address.saturating_add(mapping.size) as u64,
                svma_start: segment
                    .address()
                    .saturating_add(mapping_offset)
                    .saturating_sub(file_offset),
            })
        })
        .collect()
}

fn paths_refer_to_same_file(left: &Path, right: &Path) -> bool {
    let left_text = left.to_string_lossy();
    let left = Path::new(
        left_text
            .strip_suffix(" (deleted)")
            .unwrap_or(left_text.as_ref()),
    );
    left == right
        || std::fs::canonicalize(left)
            .ok()
            .zip(std::fs::canonicalize(right).ok())
            .is_some_and(|(left, right)| left == right)
}

fn normalize_sample_ip(ip: u64, mappings: &[ModuleMapping]) -> Option<u64> {
    mappings
        .iter()
        .find(|mapping| ip >= mapping.runtime_start && ip < mapping.runtime_end)
        .map(|mapping| {
            mapping
                .svma_start
                .saturating_add(ip.saturating_sub(mapping.runtime_start))
        })
}

/// Occupancy of one loop across the threads that ran it.
struct LoopTiming {
    /// Union of every thread's active windows, sorted and disjoint.
    wall: Vec<(u64, u64)>,
    /// Sum of each thread's own active time.
    cpu_ns: u64,
    threads: u32,
}

impl LoopTiming {
    fn from_intervals(intervals: impl IntoIterator<Item = ThreadInterval>) -> Self {
        let mut by_thread: BTreeMap<u32, Vec<(u64, u64)>> = BTreeMap::new();
        for (thread, start, end) in intervals {
            by_thread.entry(thread).or_default().push((start, end));
        }
        let mut cpu_ns = 0_u64;
        let mut all = Vec::new();
        for windows in by_thread.values_mut() {
            let merged = merge_intervals(std::mem::take(windows));
            cpu_ns = cpu_ns.saturating_add(total_duration(&merged));
            all.extend(merged);
        }
        Self {
            wall: merge_intervals(all),
            cpu_ns,
            threads: by_thread.len() as u32,
        }
    }

    fn wall_ns(&self) -> u64 {
        total_duration(&self.wall)
    }

    /// The 95% relative sampling error of the wall-clock occupancy,
    /// approximately 1.96/sqrt(N) over N independent observations. One
    /// observation is one mean sample window of wall-clock time: concurrent
    /// threads' samples overlap and do not add evidence.
    fn relative_error(&self, samples: u64) -> Option<f64> {
        if samples == 0 || self.cpu_ns == 0 {
            return None;
        }
        let observations = (self.wall_ns() as f64 * samples as f64 / self.cpu_ns as f64).max(1.0);
        Some(1.96 / observations.sqrt())
    }
}

fn merge_intervals(mut windows: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    windows.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in windows {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

fn total_duration(intervals: &[(u64, u64)]) -> u64 {
    intervals.iter().fold(0_u64, |total, (start, end)| {
        total.saturating_add(end.saturating_sub(*start))
    })
}

fn parse_hex_address(value: &str) -> Result<u64> {
    let value = value
        .strip_prefix("0x")
        .with_context(|| format!("binary loop address is not hexadecimal: '{value}'"))?;
    u64::from_str_radix(value, 16)
        .with_context(|| format!("invalid binary loop address '0x{value}'"))
}

/// The Roofline chart table: one row per loop in `roofline_loops`, with
/// aggregate operation rates over wall-clock occupancy and arithmetic
/// intensity against the best available traffic denominator.
pub(crate) fn write_chart(tables: &Tables) -> Result<()> {
    let kinds = [
        "scalar_int",
        "scalar_float",
        "scalar_double",
        "vector_int",
        "vector_float",
        "vector_double",
    ];
    let rates = kinds
        .iter()
        .map(|kind| {
            format!(
                "CAST({kind}_ops AS DOUBLE) * 1000000000.0 / NULLIF(duration_ns, 0) AS {kind}_ops,
                 CAST({kind}_ops AS DOUBLE) / NULLIF(COALESCE(measured_dram_bytes, arch_bytes_load + arch_bytes_store), 0) AS {kind}_ai"
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    tables.write_query(
        "roofline",
        &format!(
            "SELECT
               file_name,
               function_name,
               line,
               {rates},
               timing_samples,
               timing_relative_error,
               timing_quality,
               module_offset,
               trip_count,
               arch_bytes_load + arch_bytes_store AS arch_bytes,
               NULLIF(bytes_load + bytes_store, 0) AS dram_bytes,
               measured_dram_bytes,
               CASE WHEN measured_dram_bytes IS NULL THEN 'architectural'
                    ELSE 'uncore_measured' END AS traffic_source,
               duration_ns,
               cpu_time_ns,
               thread_count,
               accounting_threads
             FROM roofline_loops"
        ),
    )
}
