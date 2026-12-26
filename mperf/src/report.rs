use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use comfy_table::{
    Attribute, Cell, CellAlignment, ContentArrangement, Table, presets::UTF8_FULL_CONDENSED,
};
use mperf_data::{RecordInfo, Scenario};
use num_format::{Locale, ToFormattedString};
use serde::Serialize;
use store::Session;

use crate::query::QueryFormat;

pub const DEFAULT_TOP: usize = 15;

pub struct ReportOptions {
    pub format: QueryFormat,
    pub top: usize,
    pub subtree: Option<String>,
    pub callers: Option<String>,
    pub compare: Option<String>,
}

pub fn do_report(result_directory: &str, options: ReportOptions) -> Result<()> {
    if options.subtree.is_some() && options.callers.is_some() {
        bail!("--subtree and --callers cannot be combined");
    }
    if options.compare.is_some() && (options.subtree.is_some() || options.callers.is_some()) {
        bail!("--compare cannot be combined with --subtree or --callers");
    }

    if let Some(before_dir) = options.compare.as_deref() {
        let before = load_report(Path::new(before_dir), usize::MAX, None, None)?;
        let after = load_report(Path::new(result_directory), usize::MAX, None, None)?;
        let diff = build_comparison(&before, &after, options.top);
        match options.format {
            QueryFormat::Text => print!("{}", render_comparison_text(&diff)),
            QueryFormat::Json => println!("{}", serde_json::to_string_pretty(&diff)?),
        }
        return Ok(());
    }

    let report = load_report(
        Path::new(result_directory),
        options.top,
        options.subtree.as_deref(),
        options.callers.as_deref(),
    )?;
    match options.format {
        QueryFormat::Text => print!("{}", render_report_text(&report)),
        QueryFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct Report {
    directory: String,
    scenario: String,
    cpu_model: String,
    command: Option<Vec<String>>,
    sampling_frequency_hz: Option<u64>,
    capture_fidelity: Vec<FidelityRow>,
    validity: Option<ValiditySummary>,
    totals: TotalsSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<SnapshotSection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tma: Option<TmaSection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory: Option<MemorySection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    roofline: Option<RooflineSection>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    inclusive_functions: Vec<FunctionRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subtree: Option<SubtreeSection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    callers: Option<CallersSection>,
}

#[derive(Debug, Serialize)]
struct FidelityRow {
    scenario: String,
    rung: String,
    status: String,
    reason: String,
}

#[derive(Debug, Serialize)]
struct ValiditySummary {
    total_samples: i64,
    retained_samples: i64,
    lost_samples: i64,
    dropped_unmapped_pid_samples: i64,
    precise_attribution: Option<bool>,
    unknown_frame_pct: f64,
    truncated_stack_pct: f64,
    dwarf_stack_pct: f64,
    lbr_stack_pct: f64,
    fp_stack_pct: f64,
    ip_only_stack_pct: f64,
    l1_sum: Option<f64>,
    l1_residual: Option<f64>,
    l1_validity: Option<String>,
    min_group_samples: Option<i64>,
    warnings: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
struct TotalsSummary {
    samples: u64,
    cycles: i64,
    instructions: i64,
    ipc: Option<f64>,
}

#[derive(Debug, Serialize)]
struct SnapshotSection {
    findings: Vec<SnapshotFindingRow>,
    unavailable_collectors: Vec<CollectorRow>,
}

#[derive(Debug, Serialize)]
struct SnapshotFindingRow {
    rank: i64,
    severity: String,
    resource: String,
    finding: String,
    evidence: String,
    recommendation: String,
}

#[derive(Debug, Serialize)]
struct CollectorRow {
    name: String,
    status: String,
    message: String,
}

#[derive(Debug, Serialize)]
struct TmaSection {
    precise_attribution: bool,
    hierarchy: Vec<TmaSummaryRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    mem_samples_summary: Vec<MemSamplesSummaryRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    alloc_sites: Vec<AllocSiteRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cacheline_contention: Vec<ContentionRow>,
}

#[derive(Debug, Clone, Serialize)]
struct TmaSummaryRow {
    metric: String,
    level: i64,
    parent: Option<String>,
    value: Option<f64>,
    samples: i64,
    verdict: Option<String>,
}

#[derive(Debug, Serialize)]
struct MemSamplesSummaryRow {
    op: String,
    level: String,
    hit_miss: String,
    sample_count: i64,
    p50_latency_cycles: Option<i64>,
    p95_latency_cycles: Option<i64>,
    avg_latency_cycles: Option<f64>,
}

#[derive(Debug, Serialize)]
struct AllocSiteRow {
    alloc_site: String,
    allocated_bytes: i64,
    sample_count: i64,
    l3_count: i64,
    ram_count: i64,
    hitm_count: i64,
    p50_latency_cycles: Option<i64>,
    p95_latency_cycles: Option<i64>,
}

#[derive(Debug, Serialize)]
struct ContentionRow {
    cache_line: String,
    sample_count: i64,
    distinct_threads: i64,
    hitm_count: i64,
    p95_latency_cycles: Option<i64>,
}

#[derive(Debug, Serialize)]
struct MemorySection {
    accessed_footprint_bytes: i64,
    peak_rss_bytes: Option<i64>,
    peak_allocated_bytes: Option<i64>,
    cold_fraction: Option<f64>,
    achieved_gbytes_per_second: Option<f64>,
    peak_gbytes_per_second: Option<f64>,
    bandwidth_utilization: Option<f64>,
    quality: String,
    miss_ratio_tiers: Vec<MissRatioTier>,
    spatial_mean_utilization_pct: Option<f64>,
    spatial_under_half_pct: Option<f64>,
    stride_sequential_pct: Option<f64>,
    stride_medium_pct: Option<f64>,
    stride_far_pct: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    alloc_sites: Vec<AllocSiteRow>,
}

#[derive(Debug, Clone, Serialize)]
struct MissRatioTier {
    cache_bytes: i64,
    label: String,
    miss_ratio: f64,
}

#[derive(Debug, Serialize)]
struct RooflineSection {
    fp64_gflops_ceiling: Option<f64>,
    memory_gbps_ceiling: Option<f64>,
    single_thread_fp64_gflops_ceiling: Option<f64>,
    single_thread_memory_gbps_ceiling: Option<f64>,
    loops: Vec<RooflineLoopRow>,
}

#[derive(Debug, Clone, Serialize)]
struct RooflineLoopRow {
    function_name: String,
    location: Option<String>,
    trip_count: i64,
    scalar_ops: i64,
    vector_ops: i64,
    vector_pct: Option<f64>,
    traffic_bytes: i64,
    arithmetic_intensity: Option<f64>,
    duration_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct FunctionRow {
    func_name: String,
    inclusive_pct: f64,
    self_pct: f64,
    inclusive_cycles: i64,
    self_cycles: i64,
    ipc: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_inlined_leaf: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tma_l1: Option<PerFuncTmaL1>,
}

#[derive(Debug, Clone, Serialize)]
struct PerFuncTmaL1 {
    retiring: Option<f64>,
    fe_bound: Option<f64>,
    be_bound: Option<f64>,
    bad_speculation: Option<f64>,
}

#[derive(Debug, Serialize)]
struct SubtreeSection {
    pattern: String,
    matched_samples: u64,
    subtree_cycles: i64,
    subtree_pct_of_run: f64,
    truncated_stack_pct: f64,
    functions: Vec<SubtreeFunctionRow>,
}

#[derive(Debug, Serialize)]
struct SubtreeFunctionRow {
    func_name: String,
    inclusive_pct_of_subtree: f64,
    self_pct_of_subtree: f64,
    self_cycles: i64,
    inclusive_cycles: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<String>,
}

#[derive(Debug, Serialize)]
struct CallersSection {
    pattern: String,
    matched_samples: u64,
    target_cycles: i64,
    target_pct_of_run: f64,
    callers: Vec<CallerRow>,
}

#[derive(Debug, Serialize)]
struct CallerRow {
    caller: String,
    pct_of_target: f64,
    pct_of_run: f64,
    cycles: i64,
}

#[derive(Debug, Serialize)]
struct ComparisonReport {
    before_directory: String,
    after_directory: String,
    scenario: String,
    before_warnings: Vec<String>,
    after_warnings: Vec<String>,
    totals: TotalsDiff,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tma: Vec<TmaDiffRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    subsystems: Vec<SubsystemDiffRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory: Option<MemoryDiff>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    roofline: Vec<RooflineDiffRow>,
}

#[derive(Debug, Serialize)]
struct TotalsDiff {
    before_cycles: i64,
    after_cycles: i64,
    delta_cycles: i64,
    delta_cycles_pct: Option<f64>,
    before_instructions: i64,
    after_instructions: i64,
    delta_instructions_pct: Option<f64>,
    before_ipc: Option<f64>,
    after_ipc: Option<f64>,
}

#[derive(Debug, Serialize)]
struct TmaDiffRow {
    metric: String,
    level: i64,
    before: Option<f64>,
    after: Option<f64>,
    delta: Option<f64>,
}

#[derive(Debug, Serialize)]
struct SubsystemDiffRow {
    func_name: String,
    before_cycles: i64,
    after_cycles: i64,
    delta_cycles: i64,
    before_inclusive_pct: f64,
    after_inclusive_pct: f64,
}

#[derive(Debug, Serialize)]
struct MemoryDiff {
    before_footprint_bytes: i64,
    after_footprint_bytes: i64,
    before_spatial_mean_pct: Option<f64>,
    after_spatial_mean_pct: Option<f64>,
    before_stride_sequential_pct: Option<f64>,
    after_stride_sequential_pct: Option<f64>,
    miss_ratio_tiers: Vec<MissRatioDiffRow>,
}

#[derive(Debug, Serialize)]
struct MissRatioDiffRow {
    label: String,
    before: f64,
    after: f64,
    delta: f64,
}

#[derive(Debug, Serialize)]
struct RooflineDiffRow {
    function_name: String,
    before_vector_pct: Option<f64>,
    after_vector_pct: Option<f64>,
    before_total_ops: i64,
    after_total_ops: i64,
}

#[derive(Clone)]
struct ProcEntry {
    outer_func: String,
    leaf_func: String,
    location: Option<String>,
}

struct StackAnalysis {
    totals: TotalsSummary,
    all_functions: Vec<FunctionRow>,
    subtree: Option<SubtreeSection>,
    callers: Option<CallersSection>,
}

fn load_report(
    dir: &Path,
    top: usize,
    subtree_pattern: Option<&str>,
    callers_pattern: Option<&str>,
) -> Result<Report> {
    let (info, session) =
        store::open_recording(dir).with_context(|| format!("failed to open {}", dir.display()))?;
    let capture_fidelity = read_capture_fidelity(&session)?;
    let validity = read_validity(&session)?;

    let precise_attribution = validity
        .as_ref()
        .and_then(|v| v.precise_attribution)
        .unwrap_or(false);

    let per_func_tma = if info.scenario == Scenario::TMA && precise_attribution {
        read_per_func_tma_l1(&session)?
    } else {
        HashMap::new()
    };

    let stack_analysis = analyze_stacks(
        &session,
        top,
        subtree_pattern,
        callers_pattern,
        &per_func_tma,
    )?;

    let snapshot = if info.scenario == Scenario::Snapshot {
        Some(read_snapshot_section(&session)?)
    } else {
        None
    };

    let tma = if info.scenario == Scenario::TMA {
        Some(read_tma_section(&session, precise_attribution, top)?)
    } else {
        None
    };

    let memory = if info.scenario == Scenario::Mem {
        read_memory_section(&session, top)?
    } else {
        None
    };

    let roofline = if info.scenario == Scenario::Roofline {
        Some(read_roofline_section(&session, &info, top)?)
    } else {
        None
    };

    let inclusive_functions = if subtree_pattern.is_none() && callers_pattern.is_none() {
        stack_analysis.all_functions.into_iter().take(top).collect()
    } else {
        Vec::new()
    };

    Ok(Report {
        directory: dir.display().to_string(),
        scenario: format!("{:?}", info.scenario).to_lowercase(),
        cpu_model: info.cpu_model,
        command: info.command,
        sampling_frequency_hz: info.sampling_frequency_hz,
        capture_fidelity,
        validity,
        totals: stack_analysis.totals,
        snapshot,
        tma,
        memory,
        roofline,
        inclusive_functions,
        subtree: stack_analysis.subtree,
        callers: stack_analysis.callers,
    })
}

fn read_capture_fidelity(session: &Session) -> Result<Vec<FidelityRow>> {
    if !session.has_table("capture_fidelity") {
        return Ok(Vec::new());
    }
    let mut stmt = session
        .connection()
        .prepare("SELECT scenario, rung, status, reason FROM capture_fidelity")?;
    let rows = stmt
        .query_map([], |row| {
            Ok(FidelityRow {
                scenario: row.get(0)?,
                rung: row.get(1)?,
                status: row.get(2)?,
                reason: row.get(3)?,
            })
        })?
        .collect::<store::duckdb::Result<Vec<_>>>()?;
    Ok(rows)
}

fn read_validity(session: &Session) -> Result<Option<ValiditySummary>> {
    if !session.has_table("recording_validity") {
        return Ok(None);
    }
    let mut stmt = session.connection().prepare(
        "SELECT total_samples, retained_samples, lost_samples, dropped_unmapped_pid_samples,
                precise_attribution, unknown_frame_pct, truncated_stack_pct,
                dwarf_stack_pct, lbr_stack_pct, fp_stack_pct, ip_only_stack_pct,
                l1_sum, l1_residual, l1_validity, min_group_samples, warnings
         FROM recording_validity
         LIMIT 1",
    )?;
    let mut rows = stmt.query([])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let raw_warnings: String = row.get(15)?;
    let warnings = raw_warnings
        .split("; ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    Ok(Some(ValiditySummary {
        total_samples: row.get(0)?,
        retained_samples: row.get(1)?,
        lost_samples: row.get(2)?,
        dropped_unmapped_pid_samples: row.get(3)?,
        precise_attribution: row.get(4)?,
        unknown_frame_pct: row.get(5)?,
        truncated_stack_pct: row.get(6)?,
        dwarf_stack_pct: row.get(7)?,
        lbr_stack_pct: row.get(8)?,
        fp_stack_pct: row.get(9)?,
        ip_only_stack_pct: row.get(10)?,
        l1_sum: row.get(11)?,
        l1_residual: row.get(12)?,
        l1_validity: row.get(13)?,
        min_group_samples: row.get(14)?,
        warnings,
    }))
}

fn read_per_func_tma_l1(session: &Session) -> Result<HashMap<String, PerFuncTmaL1>> {
    if !session.has_table("tma") {
        return Ok(HashMap::new());
    }
    let cols = session.columns("tma");
    let has = |name: &str| cols.iter().any(|c| c == name);
    if !(has("retiring") && has("fe_bound") && has("be_bound") && has("bad_speculation")) {
        return Ok(HashMap::new());
    }
    let name_col = if has("outer_func_name") {
        "outer_func_name"
    } else {
        "func_name"
    };
    let mut stmt = session.connection().prepare(&format!(
        "SELECT {name_col}, retiring, fe_bound, be_bound, bad_speculation FROM tma"
    ))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                PerFuncTmaL1 {
                    retiring: row.get(1)?,
                    fe_bound: row.get(2)?,
                    be_bound: row.get(3)?,
                    bad_speculation: row.get(4)?,
                },
            ))
        })?
        .collect::<store::duckdb::Result<Vec<_>>>()?;
    Ok(rows.into_iter().collect())
}

fn read_snapshot_section(session: &Session) -> Result<SnapshotSection> {
    let mut findings = Vec::new();
    if session.has_table("snapshot_findings") {
        let mut stmt = session.connection().prepare(
            "SELECT rank, severity, resource, finding, evidence, recommendation
             FROM snapshot_findings
             ORDER BY rank",
        )?;
        findings = stmt
            .query_map([], |row| {
                Ok(SnapshotFindingRow {
                    rank: row.get(0)?,
                    severity: row.get(1)?,
                    resource: row.get(2)?,
                    finding: row.get(3)?,
                    evidence: row.get(4)?,
                    recommendation: row.get(5)?,
                })
            })?
            .collect::<store::duckdb::Result<Vec<_>>>()?;
    }

    let mut unavailable_collectors = Vec::new();
    if session.has_table("snapshot_collectors") {
        let mut stmt = session.connection().prepare(
            "SELECT name, status, message
             FROM snapshot_collectors
             WHERE status <> 'available'
             ORDER BY name",
        )?;
        unavailable_collectors = stmt
            .query_map([], |row| {
                Ok(CollectorRow {
                    name: row.get(0)?,
                    status: row.get(1)?,
                    message: row.get(2)?,
                })
            })?
            .collect::<store::duckdb::Result<Vec<_>>>()?;
    }

    Ok(SnapshotSection {
        findings,
        unavailable_collectors,
    })
}

fn read_tma_section(
    session: &Session,
    precise_attribution: bool,
    top: usize,
) -> Result<TmaSection> {
    let mut hierarchy = Vec::new();
    if session.has_table("tma_summary") {
        let cols = session.columns("tma_summary");
        let has_level = cols.iter().any(|c| c == "level");
        if has_level {
            let mut stmt = session.connection().prepare(
                "SELECT metric, level, parent, value, samples, verdict FROM tma_summary",
            )?;
            hierarchy = stmt
                .query_map([], |row| {
                    Ok(TmaSummaryRow {
                        metric: row.get(0)?,
                        level: row.get(1)?,
                        parent: row.get(2)?,
                        value: row.get(3)?,
                        samples: row.get(4)?,
                        verdict: row.get(5)?,
                    })
                })?
                .collect::<store::duckdb::Result<Vec<_>>>()?;
        } else {
            let mut stmt = session
                .connection()
                .prepare("SELECT metric, value, verdict FROM tma_summary")?;
            hierarchy = stmt
                .query_map([], |row| {
                    let metric: String = row.get(0)?;
                    let level = metric.matches('.').count() as i64 + 1;
                    let parent = metric.rsplit_once('.').map(|(p, _)| p.to_owned());
                    Ok(TmaSummaryRow {
                        metric,
                        level,
                        parent,
                        value: row.get(1)?,
                        samples: 0,
                        verdict: row.get(2)?,
                    })
                })?
                .collect::<store::duckdb::Result<Vec<_>>>()?;
        }
    }

    let mut mem_samples_summary = Vec::new();
    if session.has_table("mem_samples_summary") {
        let mut stmt = session.connection().prepare(
            "SELECT op, level, hit_miss, sample_count,
                    p50_latency_cycles, p95_latency_cycles, avg_latency_cycles
             FROM mem_samples_summary
             ORDER BY sample_count DESC
             LIMIT 12",
        )?;
        mem_samples_summary = stmt
            .query_map([], |row| {
                Ok(MemSamplesSummaryRow {
                    op: row.get(0)?,
                    level: row.get(1)?,
                    hit_miss: row.get(2)?,
                    sample_count: row.get(3)?,
                    p50_latency_cycles: row.get(4)?,
                    p95_latency_cycles: row.get(5)?,
                    avg_latency_cycles: row.get(6)?,
                })
            })?
            .collect::<store::duckdb::Result<Vec<_>>>()?;
    }

    let alloc_sites = read_alloc_sites(session, top)?;

    let mut cacheline_contention = Vec::new();
    if session.has_table("cacheline_contention") {
        let mut stmt = session.connection().prepare(&format!(
            "SELECT printf('0x%x', cache_line), sample_count, distinct_threads,
                    hitm_count, p95_latency_cycles
             FROM cacheline_contention
             WHERE distinct_threads > 1 OR hitm_count > 0
             ORDER BY hitm_count DESC, sample_count DESC
             LIMIT {}",
            top.min(10)
        ))?;
        cacheline_contention = stmt
            .query_map([], |row| {
                Ok(ContentionRow {
                    cache_line: row.get(0)?,
                    sample_count: row.get(1)?,
                    distinct_threads: row.get(2)?,
                    hitm_count: row.get(3)?,
                    p95_latency_cycles: row.get(4)?,
                })
            })?
            .collect::<store::duckdb::Result<Vec<_>>>()?;
    }

    Ok(TmaSection {
        precise_attribution,
        hierarchy,
        mem_samples_summary,
        alloc_sites,
        cacheline_contention,
    })
}

fn read_alloc_sites(session: &Session, top: usize) -> Result<Vec<AllocSiteRow>> {
    if !session.has_table("alloc_site_memory") {
        return Ok(Vec::new());
    }
    let cols = session.columns("alloc_site_memory");
    let has_percentiles = cols.iter().any(|c| c == "p50_latency_cycles");
    let p50 = if has_percentiles {
        "p50_latency_cycles"
    } else {
        "CAST(NULL AS BIGINT)"
    };
    let p95 = if has_percentiles {
        "p95_latency_cycles"
    } else {
        "CAST(NULL AS BIGINT)"
    };
    let mut stmt = session.connection().prepare(&format!(
        "SELECT alloc_site, allocated_bytes, sample_count, l3_count, ram_count, hitm_count,
                {p50}, {p95}
         FROM alloc_site_memory
         WHERE sample_count > 0 OR allocated_bytes > 0
         ORDER BY ram_count DESC, l3_count DESC, sample_count DESC, allocated_bytes DESC
         LIMIT {}",
        top.min(100)
    ))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(AllocSiteRow {
                alloc_site: row.get(0)?,
                allocated_bytes: row.get(1)?,
                sample_count: row.get(2)?,
                l3_count: row.get(3)?,
                ram_count: row.get(4)?,
                hitm_count: row.get(5)?,
                p50_latency_cycles: row.get(6)?,
                p95_latency_cycles: row.get(7)?,
            })
        })?
        .collect::<store::duckdb::Result<Vec<_>>>()?;
    Ok(rows)
}

fn read_memory_section(session: &Session, top: usize) -> Result<Option<MemorySection>> {
    if !session.has_table("memory_summary") {
        return Ok(None);
    }
    let mut stmt = session.connection().prepare(
        "SELECT accessed_footprint_bytes, peak_rss_bytes, peak_allocated_bytes, cold_fraction,
                achieved_gbytes_per_second, peak_gbytes_per_second, bandwidth_utilization, quality
         FROM memory_summary
         LIMIT 1",
    )?;
    let mut rows = stmt.query([])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };

    let accessed_footprint_bytes: i64 = row.get(0)?;
    let peak_rss_bytes: Option<i64> = row.get(1)?;
    let peak_allocated_bytes: Option<i64> = row.get(2)?;
    let cold_fraction: Option<f64> = row.get(3)?;
    let achieved_gbytes_per_second: Option<f64> = row.get(4)?;
    let peak_gbytes_per_second: Option<f64> = row.get(5)?;
    let bandwidth_utilization: Option<f64> = row.get(6)?;
    let quality: String = row.get(7)?;

    let mut miss_ratio_tiers = Vec::new();
    if session.has_table("memory_miss_ratio") {
        let mut stmt = session.connection().prepare(
            "SELECT cache_bytes, miss_ratio
             FROM memory_miss_ratio
             WHERE cache_bytes IN (32768, 262144, 1048576, 4194304, 16777216, 33554432, 134217728)
             ORDER BY cache_bytes",
        )?;
        miss_ratio_tiers = stmt
            .query_map([], |row| {
                let bytes: i64 = row.get(0)?;
                Ok(MissRatioTier {
                    cache_bytes: bytes,
                    label: format_bytes_iec(bytes),
                    miss_ratio: row.get(1)?,
                })
            })?
            .collect::<store::duckdb::Result<Vec<_>>>()?;
    }

    let (spatial_mean_utilization_pct, spatial_under_half_pct) =
        if session.has_table("memory_spatial_utilization") {
            let mut stmt = session
                .connection()
                .prepare("SELECT utilization_percent, lines FROM memory_spatial_utilization")?;
            let mut total_lines = 0_u64;
            let mut weighted_sum = 0.0_f64;
            let mut under_half = 0_u64;
            let mut iter = stmt.query([])?;
            while let Some(r) = iter.next()? {
                let util: i64 = r.get(0)?;
                let lines = r.get::<_, i64>(1)?.max(0) as u64;
                total_lines += lines;
                weighted_sum += util as f64 * lines as f64;
                if util <= 50 {
                    under_half += lines;
                }
            }
            if total_lines > 0 {
                (
                    Some(weighted_sum / total_lines as f64),
                    Some(under_half as f64 / total_lines as f64 * 100.0),
                )
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

    let (stride_sequential_pct, stride_medium_pct, stride_far_pct) =
        if session.has_table("memory_strides") {
            let mut stmt = session
                .connection()
                .prepare("SELECT stride_log2_lines, reference_count FROM memory_strides")?;
            let mut total = 0_u64;
            let mut sequential = 0_u64;
            let mut medium = 0_u64;
            let mut far = 0_u64;
            let mut iter = stmt.query([])?;
            while let Some(r) = iter.next()? {
                let bucket = r.get::<_, i64>(0)?.abs();
                let count = r.get::<_, i64>(1)?.max(0) as u64;
                total += count;
                if bucket <= 1 {
                    sequential += count;
                } else if bucket <= 5 {
                    medium += count;
                } else {
                    far += count;
                }
            }
            if total > 0 {
                (
                    Some(sequential as f64 / total as f64 * 100.0),
                    Some(medium as f64 / total as f64 * 100.0),
                    Some(far as f64 / total as f64 * 100.0),
                )
            } else {
                (None, None, None)
            }
        } else {
            (None, None, None)
        };

    let alloc_sites = read_alloc_sites(session, top)?;

    Ok(Some(MemorySection {
        accessed_footprint_bytes,
        peak_rss_bytes,
        peak_allocated_bytes,
        cold_fraction,
        achieved_gbytes_per_second,
        peak_gbytes_per_second,
        bandwidth_utilization,
        quality,
        miss_ratio_tiers,
        spatial_mean_utilization_pct,
        spatial_under_half_pct,
        stride_sequential_pct,
        stride_medium_pct,
        stride_far_pct,
        alloc_sites,
    }))
}

fn read_roofline_section(
    session: &Session,
    info: &RecordInfo,
    top: usize,
) -> Result<RooflineSection> {
    let cal = info.cpu_info.roofline_calibration.as_deref();
    let mut loops = Vec::new();
    if session.has_table("roofline_loops") {
        let mut stmt = session.connection().prepare(&format!(
            "SELECT function_name, file_name, line, trip_count,
                    scalar_int_ops + scalar_float_ops + scalar_double_ops AS scalar_ops,
                    vector_int_ops + vector_float_ops + vector_double_ops AS vector_ops,
                    COALESCE(measured_dram_bytes, arch_bytes_load + arch_bytes_store) AS traffic_bytes,
                    duration_ns
             FROM roofline_loops
             ORDER BY COALESCE(cpu_time_ns, duration_ns, 0) DESC,
                      (scalar_int_ops + scalar_float_ops + scalar_double_ops
                       + vector_int_ops + vector_float_ops + vector_double_ops) DESC
             LIMIT {}",
            top.min(100)
        ))?;
        loops = stmt
            .query_map([], |row| {
                let func: String = row.get(0)?;
                let file: Option<String> = row.get(1)?;
                let line: Option<i64> = row.get(2)?;
                let trip_count: i64 = row.get(3)?;
                let scalar_ops: i64 = row.get(4)?;
                let vector_ops: i64 = row.get(5)?;
                let traffic_bytes: i64 = row.get(6)?;
                let duration_ns: Option<i64> = row.get(7)?;
                let total_ops = scalar_ops.saturating_add(vector_ops);
                let vector_pct =
                    (total_ops > 0).then_some(vector_ops as f64 / total_ops as f64 * 100.0);
                let arithmetic_intensity =
                    (traffic_bytes > 0).then_some(total_ops as f64 / traffic_bytes as f64);
                let duration_ms = duration_ns.map(|ns| ns as f64 / 1_000_000.0);
                Ok(RooflineLoopRow {
                    function_name: func,
                    location: format_location(file.as_deref(), line),
                    trip_count,
                    scalar_ops,
                    vector_ops,
                    vector_pct,
                    traffic_bytes,
                    arithmetic_intensity,
                    duration_ms,
                })
            })?
            .collect::<store::duckdb::Result<Vec<_>>>()?;
    }

    Ok(RooflineSection {
        fp64_gflops_ceiling: cal.map(|c| c.fp64_gflops),
        memory_gbps_ceiling: cal.map(|c| c.memory_gbytes_per_second),
        single_thread_fp64_gflops_ceiling: cal
            .and_then(|c| c.single_thread.as_ref().map(|s| s.fp64_gflops)),
        single_thread_memory_gbps_ceiling: cal
            .and_then(|c| c.single_thread.as_ref().map(|s| s.memory_gbytes_per_second)),
        loops,
    })
}

fn analyze_stacks(
    session: &Session,
    top: usize,
    subtree_pattern: Option<&str>,
    callers_pattern: Option<&str>,
    per_func_tma: &HashMap<String, PerFuncTmaL1>,
) -> Result<StackAnalysis> {
    if !session.has_table("pmu_counters") || !session.has_table("proc_map") {
        return Ok(StackAnalysis {
            totals: TotalsSummary::default(),
            all_functions: Vec::new(),
            subtree: None,
            callers: None,
        });
    }

    let pm_cols = session.columns("proc_map");
    let has_pid = pm_cols.iter().any(|c| c == "pid");
    let has_outer = pm_cols.iter().any(|c| c == "outer_func_name");
    let has_leaf = pm_cols.iter().any(|c| c == "leaf_func_name");

    let outer_expr = if has_outer {
        "COALESCE(outer_func_name, func_name, '[unknown]')"
    } else {
        "COALESCE(func_name, '[unknown]')"
    };
    let leaf_expr = if has_leaf {
        "COALESCE(leaf_func_name, func_name, '[unknown]')"
    } else {
        "COALESCE(func_name, '[unknown]')"
    };
    let pid_expr = if has_pid { "pid" } else { "CAST(0 AS BIGINT)" };

    let mut proc_by_pid_ip = HashMap::<(i64, u64), ProcEntry>::new();
    let mut proc_by_ip = HashMap::<u64, ProcEntry>::new();
    {
        let mut stmt = session.connection().prepare(&format!(
            "SELECT {pid_expr}, ip, {outer_expr}, {leaf_expr}, file_name, line FROM proc_map"
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let pid: i64 = row.get(0)?;
            let ip: u64 = row.get(1)?;
            let outer_func: String = row.get(2)?;
            let leaf_func: String = row.get(3)?;
            let file_name: Option<String> = row.get(4)?;
            let line: Option<i64> = row.get(5)?;
            let entry = ProcEntry {
                outer_func,
                leaf_func,
                location: format_location(file_name.as_deref(), line),
            };
            proc_by_pid_ip.insert((pid, ip), entry.clone());
            proc_by_ip.entry(ip).or_insert(entry);
        }
    }

    let pmu_cols = session.columns("pmu_counters");
    let has_cycles = pmu_cols.iter().any(|c| c == "pmu_cycles");
    let has_instructions = pmu_cols.iter().any(|c| c == "pmu_instructions");
    let has_truncated = pmu_cols.iter().any(|c| c == "stack_truncated");
    if !has_cycles {
        return Ok(StackAnalysis {
            totals: TotalsSummary::default(),
            all_functions: Vec::new(),
            subtree: None,
            callers: None,
        });
    }
    let instr_expr = if has_instructions {
        "COALESCE(pmu_instructions, 0)"
    } else {
        "CAST(0 AS BIGINT)"
    };
    let trunc_expr = if has_truncated {
        "COALESCE(stack_truncated, FALSE)"
    } else {
        "FALSE"
    };

    #[derive(Default)]
    struct FuncAccum {
        self_cycles: i64,
        self_instructions: i64,
        inclusive_cycles: i64,
        location: Option<String>,
        leaf_cycles: HashMap<String, i64>,
    }

    let mut totals = TotalsSummary::default();
    let mut funcs = HashMap::<String, FuncAccum>::new();

    let subtree_needle = subtree_pattern.map(str::to_ascii_lowercase);
    let callers_needle = callers_pattern.map(str::to_ascii_lowercase);

    let mut subtree_samples = 0_u64;
    let mut subtree_truncated = 0_u64;
    let mut subtree_cycles = 0_i64;
    let mut subtree_funcs = HashMap::<String, FuncAccum>::new();

    let mut caller_samples = 0_u64;
    let mut caller_target_cycles = 0_i64;
    let mut caller_cycles = HashMap::<String, i64>::new();

    let lookup = |pid: i64, ip: u64| -> Option<&ProcEntry> {
        proc_by_pid_ip
            .get(&(pid, ip))
            .or_else(|| proc_by_ip.get(&ip))
    };

    {
        let mut stmt = session.connection().prepare(&format!(
            "SELECT process_id, ip, call_stack, COALESCE(pmu_cycles, 0), {instr_expr}, {trunc_expr}
             FROM pmu_counters"
        ))?;
        let mut rows = stmt.query([])?;
        let mut frames_buf = Vec::<u64>::new();
        let mut resolved_buf = Vec::<String>::new();
        let mut seen = HashSet::<String>::new();

        while let Some(row) = rows.next()? {
            let pid: i64 = row.get(0)?;
            let ip: u64 = row.get(1)?;
            let stack_str: Option<String> = row.get(2)?;
            let cycles: i64 = row.get(3)?;
            let instructions: i64 = row.get(4)?;
            let truncated: bool = row.get(5)?;

            totals.samples += 1;
            totals.cycles = totals.cycles.saturating_add(cycles);
            totals.instructions = totals.instructions.saturating_add(instructions);

            parse_call_stack_into(stack_str.as_deref(), ip, &mut frames_buf);
            resolved_buf.clear();
            for &frame_ip in &frames_buf {
                let name = lookup(pid, frame_ip)
                    .map(|e| e.outer_func.clone())
                    .unwrap_or_else(|| "[unknown]".to_owned());
                resolved_buf.push(name);
            }
            if resolved_buf.is_empty() {
                resolved_buf.push("[unknown]".to_owned());
            }

            let leaf_entry = lookup(pid, frames_buf.first().copied().unwrap_or(ip));
            let self_name = resolved_buf[0].clone();
            let self_acc = funcs.entry(self_name.clone()).or_default();
            self_acc.self_cycles = self_acc.self_cycles.saturating_add(cycles);
            self_acc.self_instructions = self_acc.self_instructions.saturating_add(instructions);
            if self_acc.location.is_none() {
                self_acc.location = leaf_entry.and_then(|e| e.location.clone());
            }
            if let Some(entry) = leaf_entry
                && entry.leaf_func != entry.outer_func
            {
                *self_acc
                    .leaf_cycles
                    .entry(entry.leaf_func.clone())
                    .or_default() += cycles;
            }

            seen.clear();
            for (idx, name) in resolved_buf.iter().enumerate() {
                if seen.insert(name.clone()) {
                    let acc = funcs.entry(name.clone()).or_default();
                    acc.inclusive_cycles = acc.inclusive_cycles.saturating_add(cycles);
                    if acc.location.is_none() {
                        acc.location =
                            lookup(pid, frames_buf[idx]).and_then(|e| e.location.clone());
                    }
                }
            }

            if let Some(needle) = subtree_needle.as_deref() {
                let matched_idx = resolved_buf
                    .iter()
                    .rposition(|name| name.to_ascii_lowercase().contains(needle));
                if let Some(root_idx) = matched_idx {
                    subtree_samples += 1;
                    if truncated {
                        subtree_truncated += 1;
                    }
                    subtree_cycles = subtree_cycles.saturating_add(cycles);
                    let leaf_sub = subtree_funcs.entry(self_name.clone()).or_default();
                    leaf_sub.self_cycles = leaf_sub.self_cycles.saturating_add(cycles);
                    if leaf_sub.location.is_none() {
                        leaf_sub.location = leaf_entry.and_then(|e| e.location.clone());
                    }
                    seen.clear();
                    for (idx, name) in resolved_buf[..=root_idx].iter().enumerate() {
                        if seen.insert(name.clone()) {
                            let acc = subtree_funcs.entry(name.clone()).or_default();
                            acc.inclusive_cycles = acc.inclusive_cycles.saturating_add(cycles);
                            if acc.location.is_none() {
                                acc.location =
                                    lookup(pid, frames_buf[idx]).and_then(|e| e.location.clone());
                            }
                        }
                    }
                }
            }

            if let Some(needle) = callers_needle.as_deref() {
                // Find the outermost matching frame in the stack so recursive
                // self-calls do not hide the external caller.
                if let Some(match_idx) = resolved_buf
                    .iter()
                    .rposition(|name| name.to_ascii_lowercase().contains(needle))
                {
                    caller_samples += 1;
                    caller_target_cycles = caller_target_cycles.saturating_add(cycles);
                    let caller_name = resolved_buf
                        .get(match_idx + 1)
                        .cloned()
                        .unwrap_or_else(|| "[root / truncated]".to_owned());
                    *caller_cycles.entry(caller_name).or_default() += cycles;
                }
            }
        }
    }

    totals.ipc = (totals.cycles > 0).then_some(totals.instructions as f64 / totals.cycles as f64);

    let total_cycles_f = totals.cycles.max(1) as f64;
    let mut all_functions: Vec<FunctionRow> = funcs
        .into_iter()
        .map(|(func_name, acc)| {
            let top_inlined_leaf = acc
                .leaf_cycles
                .into_iter()
                .max_by_key(|(_, c)| *c)
                .map(|(name, _)| name);
            let ipc = (acc.self_cycles > 0 && acc.self_instructions > 0)
                .then_some(acc.self_instructions as f64 / acc.self_cycles as f64);
            let tma_l1 = per_func_tma.get(&func_name).cloned();
            FunctionRow {
                func_name,
                inclusive_pct: acc.inclusive_cycles as f64 / total_cycles_f * 100.0,
                self_pct: acc.self_cycles as f64 / total_cycles_f * 100.0,
                inclusive_cycles: acc.inclusive_cycles,
                self_cycles: acc.self_cycles,
                ipc,
                top_inlined_leaf,
                location: acc.location,
                tma_l1,
            }
        })
        .collect();
    all_functions.sort_by(|a, b| {
        b.inclusive_cycles
            .cmp(&a.inclusive_cycles)
            .then_with(|| b.self_cycles.cmp(&a.self_cycles))
            .then_with(|| a.func_name.cmp(&b.func_name))
    });

    let subtree = subtree_pattern.map(|pattern| {
        let sub_f = subtree_cycles.max(1) as f64;
        let mut rows: Vec<SubtreeFunctionRow> = subtree_funcs
            .into_iter()
            .map(|(func_name, acc)| SubtreeFunctionRow {
                func_name,
                inclusive_pct_of_subtree: acc.inclusive_cycles as f64 / sub_f * 100.0,
                self_pct_of_subtree: acc.self_cycles as f64 / sub_f * 100.0,
                self_cycles: acc.self_cycles,
                inclusive_cycles: acc.inclusive_cycles,
                location: acc.location,
            })
            .collect();
        rows.sort_by(|a, b| {
            b.inclusive_cycles
                .cmp(&a.inclusive_cycles)
                .then_with(|| b.self_cycles.cmp(&a.self_cycles))
                .then_with(|| a.func_name.cmp(&b.func_name))
        });
        rows.truncate(top);
        SubtreeSection {
            pattern: pattern.to_owned(),
            matched_samples: subtree_samples,
            subtree_cycles,
            subtree_pct_of_run: subtree_cycles as f64 / total_cycles_f * 100.0,
            truncated_stack_pct: if subtree_samples > 0 {
                subtree_truncated as f64 / subtree_samples as f64 * 100.0
            } else {
                0.0
            },
            functions: rows,
        }
    });

    let callers = callers_pattern.map(|pattern| {
        let target_f = caller_target_cycles.max(1) as f64;
        let mut rows: Vec<CallerRow> = caller_cycles
            .into_iter()
            .map(|(caller, cycles)| CallerRow {
                caller,
                pct_of_target: cycles as f64 / target_f * 100.0,
                pct_of_run: cycles as f64 / total_cycles_f * 100.0,
                cycles,
            })
            .collect();
        rows.sort_by(|a, b| {
            b.cycles
                .cmp(&a.cycles)
                .then_with(|| a.caller.cmp(&b.caller))
        });
        rows.truncate(top);
        CallersSection {
            pattern: pattern.to_owned(),
            matched_samples: caller_samples,
            target_cycles: caller_target_cycles,
            target_pct_of_run: caller_target_cycles as f64 / total_cycles_f * 100.0,
            callers: rows,
        }
    });

    Ok(StackAnalysis {
        totals,
        all_functions,
        subtree,
        callers,
    })
}

fn build_comparison(before: &Report, after: &Report, top: usize) -> ComparisonReport {
    let delta_cycles = after.totals.cycles.saturating_sub(before.totals.cycles);
    let delta_cycles_pct = (before.totals.cycles > 0)
        .then_some(delta_cycles as f64 / before.totals.cycles as f64 * 100.0);
    let delta_instructions_pct = (before.totals.instructions > 0).then(|| {
        (after.totals.instructions - before.totals.instructions) as f64
            / before.totals.instructions as f64
            * 100.0
    });

    let mut tma = Vec::new();
    if let (Some(b_tma), Some(a_tma)) = (&before.tma, &after.tma) {
        let before_map: HashMap<&str, Option<f64>> = b_tma
            .hierarchy
            .iter()
            .map(|r| (r.metric.as_str(), r.value))
            .collect();
        for row in &a_tma.hierarchy {
            let b_val = before_map.get(row.metric.as_str()).copied().flatten();
            let a_val = row.value;
            let delta = b_val.zip(a_val).map(|(b, a)| a - b);
            tma.push(TmaDiffRow {
                metric: row.metric.clone(),
                level: row.level,
                before: b_val,
                after: a_val,
                delta,
            });
        }
    }

    let mut before_funcs = HashMap::<&str, &FunctionRow>::new();
    for f in &before.inclusive_functions {
        before_funcs.insert(f.func_name.as_str(), f);
    }
    let mut after_funcs = HashMap::<&str, &FunctionRow>::new();
    for f in &after.inclusive_functions {
        after_funcs.insert(f.func_name.as_str(), f);
    }
    let mut all_names: HashSet<&str> = before_funcs.keys().copied().collect();
    all_names.extend(after_funcs.keys().copied());
    let mut subsystems: Vec<SubsystemDiffRow> = all_names
        .into_iter()
        .map(|name| {
            let b = before_funcs.get(name);
            let a = after_funcs.get(name);
            let bc = b.map_or(0, |r| r.inclusive_cycles);
            let ac = a.map_or(0, |r| r.inclusive_cycles);
            SubsystemDiffRow {
                func_name: name.to_owned(),
                before_cycles: bc,
                after_cycles: ac,
                delta_cycles: ac.saturating_sub(bc),
                before_inclusive_pct: b.map_or(0.0, |r| r.inclusive_pct),
                after_inclusive_pct: a.map_or(0.0, |r| r.inclusive_pct),
            }
        })
        .collect();
    subsystems.sort_by(|a, b| {
        b.delta_cycles
            .abs()
            .cmp(&a.delta_cycles.abs())
            .then_with(|| a.func_name.cmp(&b.func_name))
    });
    subsystems.truncate(top);

    let memory = match (&before.memory, &after.memory) {
        (Some(b), Some(a)) => {
            let b_tiers: HashMap<i64, f64> = b
                .miss_ratio_tiers
                .iter()
                .map(|t| (t.cache_bytes, t.miss_ratio))
                .collect();
            let miss_ratio_tiers = a
                .miss_ratio_tiers
                .iter()
                .filter_map(|t| {
                    let bv = b_tiers.get(&t.cache_bytes).copied()?;
                    Some(MissRatioDiffRow {
                        label: t.label.clone(),
                        before: bv,
                        after: t.miss_ratio,
                        delta: t.miss_ratio - bv,
                    })
                })
                .collect();
            Some(MemoryDiff {
                before_footprint_bytes: b.accessed_footprint_bytes,
                after_footprint_bytes: a.accessed_footprint_bytes,
                before_spatial_mean_pct: b.spatial_mean_utilization_pct,
                after_spatial_mean_pct: a.spatial_mean_utilization_pct,
                before_stride_sequential_pct: b.stride_sequential_pct,
                after_stride_sequential_pct: a.stride_sequential_pct,
                miss_ratio_tiers,
            })
        }
        _ => None,
    };

    let mut roofline = Vec::new();
    if let (Some(b), Some(a)) = (&before.roofline, &after.roofline) {
        let b_map: HashMap<&str, &RooflineLoopRow> = b
            .loops
            .iter()
            .map(|l| (l.function_name.as_str(), l))
            .collect();
        for l in &a.loops {
            let prev = b_map.get(l.function_name.as_str());
            roofline.push(RooflineDiffRow {
                function_name: l.function_name.clone(),
                before_vector_pct: prev.and_then(|p| p.vector_pct),
                after_vector_pct: l.vector_pct,
                before_total_ops: prev.map_or(0, |p| p.scalar_ops + p.vector_ops),
                after_total_ops: l.scalar_ops + l.vector_ops,
            });
        }
    }

    ComparisonReport {
        before_directory: before.directory.clone(),
        after_directory: after.directory.clone(),
        scenario: after.scenario.clone(),
        before_warnings: before
            .validity
            .as_ref()
            .map_or_else(Vec::new, |v| v.warnings.clone()),
        after_warnings: after
            .validity
            .as_ref()
            .map_or_else(Vec::new, |v| v.warnings.clone()),
        totals: TotalsDiff {
            before_cycles: before.totals.cycles,
            after_cycles: after.totals.cycles,
            delta_cycles,
            delta_cycles_pct,
            before_instructions: before.totals.instructions,
            after_instructions: after.totals.instructions,
            delta_instructions_pct,
            before_ipc: before.totals.ipc,
            after_ipc: after.totals.ipc,
        },
        tma,
        subsystems,
        memory,
        roofline,
    }
}

fn parse_call_stack_into(stack_str: Option<&str>, fallback_ip: u64, out: &mut Vec<u64>) {
    out.clear();
    if let Some(raw) = stack_str {
        let trimmed = raw.trim().trim_start_matches('[').trim_end_matches(']');
        for token in trimmed.split(',') {
            let t = token.trim();
            if let Ok(addr) = t.parse::<u64>() {
                out.push(addr);
            }
        }
    }
    if out.is_empty() && fallback_ip != 0 {
        out.push(fallback_ip);
    }
}

fn format_location(file: Option<&str>, line: Option<i64>) -> Option<String> {
    let file = file?.trim();
    if file.is_empty() || file == "unknown" || file == "[unknown]" {
        return None;
    }
    let short = Path::new(file)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(file);
    match line {
        Some(l) if l > 0 => Some(format!("{short}:{l}")),
        _ => Some(short.to_owned()),
    }
}

fn format_bytes_iec(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GiB", b / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.1} MiB", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.0} KiB", b / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn make_table(headers: &[&str]) -> Table {
    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL_CONDENSED)
        .set_content_arrangement(ContentArrangement::Dynamic);
    table.set_header(headers.iter().map(|h| {
        Cell::new(*h)
            .add_attribute(Attribute::Bold)
            .set_alignment(CellAlignment::Center)
    }));
    table
}

fn fmt_pct(v: Option<f64>) -> String {
    v.map_or_else(|| "N/A".to_owned(), |x| format!("{:.2}%", x * 100.0))
}

fn fmt_pct_direct(v: Option<f64>) -> String {
    v.map_or_else(|| "N/A".to_owned(), |x| format!("{x:.1}%"))
}

fn render_report_text(r: &Report) -> String {
    use std::fmt::Write;
    let mut out = String::new();

    let _ = writeln!(
        out,
        "=== mperf report: {} ({}) ===",
        r.directory, r.scenario
    );
    let _ = writeln!(out, "CPU: {}", r.cpu_model);
    if let Some(cmd) = &r.command {
        let _ = writeln!(out, "Command: {}", cmd.join(" "));
    }
    if let Some(chosen) = r.capture_fidelity.iter().find(|f| f.status == "chosen") {
        let _ = writeln!(out, "Fidelity: {} ({})", chosen.rung, chosen.scenario);
    }
    if let Some(v) = &r.validity {
        let _ = writeln!(
            out,
            "Samples: {} retained / {} total (lost: {}, dropped unmapped PID: {})",
            v.retained_samples.to_formatted_string(&Locale::en),
            v.total_samples.to_formatted_string(&Locale::en),
            v.lost_samples,
            v.dropped_unmapped_pid_samples
        );
        let _ = writeln!(
            out,
            "Stacks:  dwarf {:.1}%, lbr {:.1}%, fp {:.1}%, ip_only {:.1}% | truncated {:.1}%, unknown leaf {:.1}%",
            v.dwarf_stack_pct,
            v.lbr_stack_pct,
            v.fp_stack_pct,
            v.ip_only_stack_pct,
            v.truncated_stack_pct,
            v.unknown_frame_pct
        );
        if let Some(l1_sum) = v.l1_sum {
            let _ = writeln!(
                out,
                "TMA L1:  sum {:.2}% (residual {:+.2}%, status: {}, attribution: {})",
                l1_sum * 100.0,
                v.l1_residual.unwrap_or(0.0) * 100.0,
                v.l1_validity.as_deref().unwrap_or("unknown"),
                if v.precise_attribution == Some(true) {
                    "precise"
                } else {
                    "window_smeared"
                }
            );
        }
        for w in &v.warnings {
            let _ = writeln!(out, "WARNING: {w}");
        }
    }
    if r.totals.cycles > 0 {
        let ipc = r
            .totals
            .ipc
            .map_or_else(|| "N/A".to_owned(), |v| format!("{v:.2}"));
        let _ = writeln!(
            out,
            "Totals:  {} cycles, {} instructions, IPC {}",
            r.totals.cycles.to_formatted_string(&Locale::en),
            r.totals.instructions.to_formatted_string(&Locale::en),
            ipc
        );
    }

    if let Some(snap) = &r.snapshot {
        let _ = writeln!(out, "\n--- System Findings (USE) ---");
        let mut t = make_table(&["rank", "severity", "resource", "finding", "evidence"]);
        for f in snap.findings.iter().filter(|f| f.resource != "coverage") {
            t.add_row(vec![
                Cell::new(f.rank).set_alignment(CellAlignment::Right),
                Cell::new(&f.severity),
                Cell::new(&f.resource),
                Cell::new(&f.finding),
                Cell::new(&f.evidence),
            ]);
        }
        let _ = writeln!(out, "{t}");
        for f in snap
            .findings
            .iter()
            .filter(|f| f.resource != "coverage" && f.severity != "info")
            .take(3)
        {
            let _ = writeln!(out, "Next ({}): {}", f.resource, f.recommendation);
        }
        if !snap.unavailable_collectors.is_empty() {
            let _ = writeln!(out, "\nUnavailable collectors:");
            for c in &snap.unavailable_collectors {
                let _ = writeln!(out, "  - {} ({}): {}", c.name, c.status, c.message);
            }
        }
    }

    if let Some(tma) = &r.tma {
        let _ = writeln!(out, "\n--- TMA Hierarchy ---");
        let mut t = make_table(&["metric", "value", "samples", "verdict"]);
        for row in &tma.hierarchy {
            let indent = "  ".repeat((row.level.saturating_sub(1)) as usize);
            t.add_row(vec![
                Cell::new(format!("{indent}{}", row.metric)),
                Cell::new(fmt_pct(row.value)).set_alignment(CellAlignment::Right),
                Cell::new(row.samples.to_formatted_string(&Locale::en))
                    .set_alignment(CellAlignment::Right),
                Cell::new(row.verdict.as_deref().unwrap_or("")),
            ]);
        }
        let _ = writeln!(out, "{t}");
        if !tma.precise_attribution {
            let _ = writeln!(
                out,
                "Note: per-function TMA ratios omitted (attribution is window-smeared on this CPU; use whole-run TMA + inclusive subsystems)."
            );
        }

        if !tma.mem_samples_summary.is_empty() {
            let _ = writeln!(out, "\n--- Precise Memory Samples ---");
            let mut mt = make_table(&["op", "level", "hit_miss", "samples", "p50_cyc", "p95_cyc"]);
            for row in &tma.mem_samples_summary {
                mt.add_row(vec![
                    Cell::new(&row.op),
                    Cell::new(&row.level),
                    Cell::new(&row.hit_miss),
                    Cell::new(row.sample_count.to_formatted_string(&Locale::en))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(
                        row.p50_latency_cycles
                            .map_or_else(|| "NULL".to_owned(), |v| v.to_string()),
                    )
                    .set_alignment(CellAlignment::Right),
                    Cell::new(
                        row.p95_latency_cycles
                            .map_or_else(|| "NULL".to_owned(), |v| v.to_string()),
                    )
                    .set_alignment(CellAlignment::Right),
                ]);
            }
            let _ = writeln!(out, "{mt}");
        }

        if !tma.alloc_sites.is_empty() {
            let _ = writeln!(out, "\n--- Allocation-Site Memory Attribution ---");
            render_alloc_sites_table(&mut out, &tma.alloc_sites);
        }

        if !tma.cacheline_contention.is_empty() {
            let _ = writeln!(out, "\n--- Cache-Line Contention ---");
            let mut ct = make_table(&["cache_line", "samples", "threads", "hitm", "p95_cyc"]);
            for row in &tma.cacheline_contention {
                ct.add_row(vec![
                    Cell::new(&row.cache_line),
                    Cell::new(row.sample_count).set_alignment(CellAlignment::Right),
                    Cell::new(row.distinct_threads).set_alignment(CellAlignment::Right),
                    Cell::new(row.hitm_count).set_alignment(CellAlignment::Right),
                    Cell::new(
                        row.p95_latency_cycles
                            .map_or_else(|| "NULL".to_owned(), |v| v.to_string()),
                    )
                    .set_alignment(CellAlignment::Right),
                ]);
            }
            let _ = writeln!(out, "{ct}");
        }
    }

    if let Some(mem) = &r.memory {
        let _ = writeln!(out, "\n--- Memory Access & Locality ---");
        let _ = writeln!(
            out,
            "Footprint: {} accessed | peak RSS: {} | peak alloc: {} | cold: {} | quality: {}",
            format_bytes_iec(mem.accessed_footprint_bytes),
            mem.peak_rss_bytes
                .map_or_else(|| "N/A".to_owned(), format_bytes_iec),
            mem.peak_allocated_bytes
                .map_or_else(|| "N/A".to_owned(), format_bytes_iec),
            fmt_pct(mem.cold_fraction),
            mem.quality
        );
        if let Some(bw) = mem.achieved_gbytes_per_second {
            let _ = writeln!(
                out,
                "Bandwidth: {:.2} GB/s achieved / {} peak ({})",
                bw,
                mem.peak_gbytes_per_second
                    .map_or_else(|| "N/A".to_owned(), |p| format!("{p:.2} GB/s")),
                fmt_pct(mem.bandwidth_utilization)
            );
        }
        if let Some(mean) = mem.spatial_mean_utilization_pct {
            let _ = writeln!(
                out,
                "Spatial cache-line utilization: {:.1}% mean bytes used per 64B line ({:.1}% of lines <= 50% used)",
                mean,
                mem.spatial_under_half_pct.unwrap_or(0.0)
            );
        }
        if let Some(seq) = mem.stride_sequential_pct {
            let _ = writeln!(
                out,
                "Access strides: {:.1}% sequential (<=1 line), {:.1}% medium (2-32 lines), {:.1}% far/irregular (>=64 lines)",
                seq,
                mem.stride_medium_pct.unwrap_or(0.0),
                mem.stride_far_pct.unwrap_or(0.0)
            );
        }
        if !mem.miss_ratio_tiers.is_empty() {
            let mut mt = make_table(&["cache_size", "miss_ratio"]);
            for tier in &mem.miss_ratio_tiers {
                mt.add_row(vec![
                    Cell::new(&tier.label),
                    Cell::new(format!("{:.2}%", tier.miss_ratio * 100.0))
                        .set_alignment(CellAlignment::Right),
                ]);
            }
            let _ = writeln!(out, "{mt}");
        }
        if !mem.alloc_sites.is_empty() {
            let _ = writeln!(out, "\n--- Allocation-Site Memory Attribution ---");
            render_alloc_sites_table(&mut out, &mem.alloc_sites);
        }
    }

    if let Some(rf) = &r.roofline {
        let _ = writeln!(out, "\n--- Roofline Loops (Vectorization & Intensity) ---");
        if let (Some(fp), Some(bw)) = (rf.fp64_gflops_ceiling, rf.memory_gbps_ceiling) {
            let _ = writeln!(
                out,
                "Host ceilings: {fp:.2} GFLOP/s FP64, {bw:.2} GB/s DRAM"
            );
        }
        if let (Some(fp), Some(bw)) = (
            rf.single_thread_fp64_gflops_ceiling,
            rf.single_thread_memory_gbps_ceiling,
        ) {
            let _ = writeln!(
                out,
                "Single-thread ceilings: {fp:.2} GFLOP/s FP64, {bw:.2} GB/s DRAM"
            );
        }
        let mut lt = make_table(&[
            "function",
            "location",
            "vector_%",
            "scalar_ops",
            "vector_ops",
            "AI (ops/B)",
            "dur_ms",
        ]);
        for l in &rf.loops {
            lt.add_row(vec![
                Cell::new(&l.function_name),
                Cell::new(l.location.as_deref().unwrap_or("")),
                Cell::new(fmt_pct_direct(l.vector_pct)).set_alignment(CellAlignment::Right),
                Cell::new(l.scalar_ops.to_formatted_string(&Locale::en))
                    .set_alignment(CellAlignment::Right),
                Cell::new(l.vector_ops.to_formatted_string(&Locale::en))
                    .set_alignment(CellAlignment::Right),
                Cell::new(
                    l.arithmetic_intensity
                        .map_or_else(|| "N/A".to_owned(), |v| format!("{v:.2}")),
                )
                .set_alignment(CellAlignment::Right),
                Cell::new(
                    l.duration_ms
                        .map_or_else(|| "N/A".to_owned(), |v| format!("{v:.1}")),
                )
                .set_alignment(CellAlignment::Right),
            ]);
        }
        let _ = writeln!(out, "{lt}");
    }

    if let Some(sub) = &r.subtree {
        let _ = writeln!(
            out,
            "\n--- Subtree '{}' ({:.1}% of run, {} samples, {:.1}% truncated stacks) ---",
            sub.pattern, sub.subtree_pct_of_run, sub.matched_samples, sub.truncated_stack_pct
        );
        let mut st = make_table(&[
            "function",
            "incl_sub_%",
            "self_sub_%",
            "self_cycles",
            "location",
        ]);
        for f in &sub.functions {
            st.add_row(vec![
                Cell::new(&f.func_name),
                Cell::new(format!("{:.1}%", f.inclusive_pct_of_subtree))
                    .set_alignment(CellAlignment::Right),
                Cell::new(format!("{:.1}%", f.self_pct_of_subtree))
                    .set_alignment(CellAlignment::Right),
                Cell::new(f.self_cycles.to_formatted_string(&Locale::en))
                    .set_alignment(CellAlignment::Right),
                Cell::new(f.location.as_deref().unwrap_or("")),
            ]);
        }
        let _ = writeln!(out, "{st}");
    }

    if let Some(callers) = &r.callers {
        let _ = writeln!(
            out,
            "\n--- Callers of '{}' ({:.1}% of run, {} samples) ---",
            callers.pattern, callers.target_pct_of_run, callers.matched_samples
        );
        let mut ct = make_table(&["caller", "pct_of_target", "pct_of_run", "cycles"]);
        for c in &callers.callers {
            ct.add_row(vec![
                Cell::new(&c.caller),
                Cell::new(format!("{:.1}%", c.pct_of_target)).set_alignment(CellAlignment::Right),
                Cell::new(format!("{:.1}%", c.pct_of_run)).set_alignment(CellAlignment::Right),
                Cell::new(c.cycles.to_formatted_string(&Locale::en))
                    .set_alignment(CellAlignment::Right),
            ]);
        }
        let _ = writeln!(out, "{ct}");
    }

    if !r.inclusive_functions.is_empty() {
        let show_tma = r.tma.as_ref().is_some_and(|t| t.precise_attribution);
        let _ = writeln!(out, "\n--- Top Inclusive Subsystems (outer symbols) ---");
        let mut ft = if show_tma {
            make_table(&[
                "function", "incl_%", "self_%", "ipc", "ret", "fe", "be", "bs", "location",
            ])
        } else {
            make_table(&[
                "function",
                "incl_%",
                "self_%",
                "self_cycles",
                "ipc",
                "location",
            ])
        };
        for f in &r.inclusive_functions {
            let ipc = f
                .ipc
                .map_or_else(|| "N/A".to_owned(), |v| format!("{v:.2}"));
            if show_tma {
                let l1 = f.tma_l1.as_ref();
                ft.add_row(vec![
                    Cell::new(&f.func_name),
                    Cell::new(format!("{:.1}%", f.inclusive_pct))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format!("{:.1}%", f.self_pct)).set_alignment(CellAlignment::Right),
                    Cell::new(ipc).set_alignment(CellAlignment::Right),
                    Cell::new(fmt_pct(l1.and_then(|x| x.retiring)))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(fmt_pct(l1.and_then(|x| x.fe_bound)))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(fmt_pct(l1.and_then(|x| x.be_bound)))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(fmt_pct(l1.and_then(|x| x.bad_speculation)))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(f.location.as_deref().unwrap_or("")),
                ]);
            } else {
                ft.add_row(vec![
                    Cell::new(&f.func_name),
                    Cell::new(format!("{:.1}%", f.inclusive_pct))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format!("{:.1}%", f.self_pct)).set_alignment(CellAlignment::Right),
                    Cell::new(f.self_cycles.to_formatted_string(&Locale::en))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(ipc).set_alignment(CellAlignment::Right),
                    Cell::new(f.location.as_deref().unwrap_or("")),
                ]);
            }
        }
        let _ = writeln!(out, "{ft}");
    }

    out
}

fn render_alloc_sites_table(out: &mut String, sites: &[AllocSiteRow]) {
    use std::fmt::Write;
    let mut at = make_table(&[
        "alloc_site",
        "alloc_bytes",
        "samples",
        "l3",
        "ram",
        "p95_cyc",
    ]);
    for s in sites {
        at.add_row(vec![
            Cell::new(&s.alloc_site),
            Cell::new(format_bytes_iec(s.allocated_bytes)).set_alignment(CellAlignment::Right),
            Cell::new(s.sample_count).set_alignment(CellAlignment::Right),
            Cell::new(s.l3_count).set_alignment(CellAlignment::Right),
            Cell::new(s.ram_count).set_alignment(CellAlignment::Right),
            Cell::new(
                s.p95_latency_cycles
                    .map_or_else(|| "NULL".to_owned(), |v| v.to_string()),
            )
            .set_alignment(CellAlignment::Right),
        ]);
    }
    let _ = writeln!(out, "{at}");
    if !sites.is_empty()
        && sites
            .iter()
            .all(|s| s.alloc_site.starts_with("[unattributed"))
    {
        let _ = writeln!(
            out,
            "Note: recorded without allocation call stacks; pass --allocations sampled to attribute allocations to call sites."
        );
    }
}

fn render_comparison_text(d: &ComparisonReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== mperf compare ({}): {} -> {} ===",
        d.scenario, d.before_directory, d.after_directory
    );
    for w in &d.before_warnings {
        let _ = writeln!(out, "WARNING (before): {w}");
    }
    for w in &d.after_warnings {
        let _ = writeln!(out, "WARNING (after):  {w}");
    }
    let _ = writeln!(
        out,
        "Cycles: {} -> {} ({}{})",
        d.totals.before_cycles.to_formatted_string(&Locale::en),
        d.totals.after_cycles.to_formatted_string(&Locale::en),
        if d.totals.delta_cycles >= 0 { "+" } else { "" },
        d.totals
            .delta_cycles_pct
            .map_or_else(|| "N/A".to_owned(), |p| format!("{p:.1}%"))
    );
    let _ = writeln!(
        out,
        "IPC:    {} -> {}",
        d.totals
            .before_ipc
            .map_or_else(|| "N/A".to_owned(), |v| format!("{v:.2}")),
        d.totals
            .after_ipc
            .map_or_else(|| "N/A".to_owned(), |v| format!("{v:.2}"))
    );

    if !d.tma.is_empty() {
        let _ = writeln!(out, "\n--- TMA Delta ---");
        let mut t = make_table(&["metric", "before", "after", "delta_pp"]);
        for row in &d.tma {
            let indent = "  ".repeat((row.level.saturating_sub(1)) as usize);
            t.add_row(vec![
                Cell::new(format!("{indent}{}", row.metric)),
                Cell::new(fmt_pct(row.before)).set_alignment(CellAlignment::Right),
                Cell::new(fmt_pct(row.after)).set_alignment(CellAlignment::Right),
                Cell::new(
                    row.delta
                        .map_or_else(|| "N/A".to_owned(), |v| format!("{:+.2} pp", v * 100.0)),
                )
                .set_alignment(CellAlignment::Right),
            ]);
        }
        let _ = writeln!(out, "{t}");
    }

    if let Some(mem) = &d.memory {
        let _ = writeln!(out, "\n--- Memory Locality Delta ---");
        let _ = writeln!(
            out,
            "Footprint: {} -> {}",
            format_bytes_iec(mem.before_footprint_bytes),
            format_bytes_iec(mem.after_footprint_bytes)
        );
        let _ = writeln!(
            out,
            "Spatial utilization mean: {} -> {}",
            fmt_pct_direct(mem.before_spatial_mean_pct),
            fmt_pct_direct(mem.after_spatial_mean_pct)
        );
        let _ = writeln!(
            out,
            "Sequential strides: {} -> {}",
            fmt_pct_direct(mem.before_stride_sequential_pct),
            fmt_pct_direct(mem.after_stride_sequential_pct)
        );
        if !mem.miss_ratio_tiers.is_empty() {
            let mut mt = make_table(&["cache_size", "before", "after", "delta_pp"]);
            for tier in &mem.miss_ratio_tiers {
                mt.add_row(vec![
                    Cell::new(&tier.label),
                    Cell::new(format!("{:.2}%", tier.before * 100.0))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format!("{:.2}%", tier.after * 100.0))
                        .set_alignment(CellAlignment::Right),
                    Cell::new(format!("{:+.2} pp", tier.delta * 100.0))
                        .set_alignment(CellAlignment::Right),
                ]);
            }
            let _ = writeln!(out, "{mt}");
        }
    }

    if !d.roofline.is_empty() {
        let _ = writeln!(out, "\n--- Roofline Vectorization Delta ---");
        let mut rt = make_table(&[
            "function",
            "vec_%_before",
            "vec_%_after",
            "ops_before",
            "ops_after",
        ]);
        for l in &d.roofline {
            rt.add_row(vec![
                Cell::new(&l.function_name),
                Cell::new(fmt_pct_direct(l.before_vector_pct)).set_alignment(CellAlignment::Right),
                Cell::new(fmt_pct_direct(l.after_vector_pct)).set_alignment(CellAlignment::Right),
                Cell::new(l.before_total_ops.to_formatted_string(&Locale::en))
                    .set_alignment(CellAlignment::Right),
                Cell::new(l.after_total_ops.to_formatted_string(&Locale::en))
                    .set_alignment(CellAlignment::Right),
            ]);
        }
        let _ = writeln!(out, "{rt}");
    }

    if !d.subsystems.is_empty() {
        let _ = writeln!(out, "\n--- Largest Inclusive Subsystem Deltas ---");
        let mut st = make_table(&[
            "function",
            "before_cyc",
            "after_cyc",
            "delta_cyc",
            "before_%",
            "after_%",
        ]);
        for s in &d.subsystems {
            st.add_row(vec![
                Cell::new(&s.func_name),
                Cell::new(s.before_cycles.to_formatted_string(&Locale::en))
                    .set_alignment(CellAlignment::Right),
                Cell::new(s.after_cycles.to_formatted_string(&Locale::en))
                    .set_alignment(CellAlignment::Right),
                Cell::new(format!(
                    "{}{}",
                    if s.delta_cycles >= 0 { "+" } else { "" },
                    s.delta_cycles.to_formatted_string(&Locale::en)
                ))
                .set_alignment(CellAlignment::Right),
                Cell::new(format!("{:.1}%", s.before_inclusive_pct))
                    .set_alignment(CellAlignment::Right),
                Cell::new(format!("{:.1}%", s.after_inclusive_pct))
                    .set_alignment(CellAlignment::Right),
            ]);
        }
        let _ = writeln!(out, "{st}");
    }

    out
}
