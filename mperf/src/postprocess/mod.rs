mod allocations;
mod assembly;
mod mem_samples;
mod memory;
mod roofline;
mod samples;
mod snapshot;
mod tma;
mod trace;

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use mperf_data::{EventType, RecordInfo, Scenario};

use store::query::quote_identifier;
use store::{Columns, Session as Tables};

/// Recording-level capture and analysis validity summary, materialized into
/// `recording_validity.parquet` and surfaced after `mperf record`.
#[derive(Debug, Clone, Default)]
pub struct RecordingValidity {
    pub total_samples: u64,
    pub retained_samples: u64,
    pub lost_samples: u64,
    pub dropped_unmapped_pid_samples: u64,
    pub precise_attribution: Option<bool>,
    pub unknown_frame_pct: f64,
    pub truncated_stack_pct: f64,
    pub dwarf_stack_pct: f64,
    pub lbr_stack_pct: f64,
    pub fp_stack_pct: f64,
    pub ip_only_stack_pct: f64,
    pub l1_sum: Option<f64>,
    pub l1_residual: Option<f64>,
    pub l1_validity: Option<String>,
    pub min_group_samples: Option<u64>,
    pub warnings: Vec<String>,
}

/// Turn a recording into the derived tables every consumer reads: one Parquet
/// file per table in the session directory.
pub async fn perform_postprocessing(
    res_dir: &Path,
    pb: kdam::Bar,
    disassemble: bool,
    mut capture: mperf_code::capture::Capture,
) -> Result<RecordingValidity> {
    let mut pb = pb;

    let (info, tables) = store::open_recording(res_dir)?;
    let sample_stats = samples::process(&tables, &info, res_dir, &mut pb).await?;
    allocations::process(&tables)?;
    snapshot::write_host_telemetry(&tables, res_dir)?;
    snapshot::write_collectors(&tables, &info)?;

    let mut tma_validity = None;
    match info.scenario {
        Scenario::Snapshot => {
            snapshot::process(&tables, &info, res_dir)?;
            write_hotspots(&tables)?;
        }
        Scenario::Mem => {
            memory::process(&tables, &info, res_dir)?;
            mem_samples::process(&tables, res_dir)?;
            write_hotspots(&tables)?;
        }
        Scenario::Roofline => {
            roofline::process(&tables, &info, res_dir)?;
            if res_dir.join("qemu-roofline.memory.json").exists() {
                memory::process(&tables, &info, res_dir)?;
            }
            write_hotspots(&tables)?;
            roofline::write_chart(&tables)?;
        }
        Scenario::TMA => {
            mem_samples::process(&tables, res_dir)?;
            tma_validity = Some(tma::process(&tables, &info.scenario_info)?);
        }
    }

    write_capture_fidelity(&tables, &info)?;
    trace::write_custom_events(&tables)?;
    write_derived_metrics(&tables)?;
    let validity = build_recording_validity(&info, &tables, &sample_stats, tma_validity.as_ref());
    write_recording_validity(&tables, &validity)?;
    if disassemble {
        assembly::process(&tables, &mut pb)?;
    }
    let modules = capture.finish(&tables)?;
    crate::code_runtime::runtime(&tables, &modules)?;
    samples::remove_raw_segments(&tables, res_dir)?;

    Ok(validity)
}

fn pct(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (part as f64 / total as f64) * 100.0
    }
}

fn build_recording_validity(
    info: &RecordInfo,
    tables: &Tables,
    stats: &samples::SampleStats,
    tma: Option<&tma::TmaValidity>,
) -> RecordingValidity {
    let retained = stats.retained_groups;
    let unknown_frame_pct = pct(stats.unknown_leaf_groups, retained);
    let truncated_stack_pct = pct(stats.truncated_stack_groups, retained);
    let dwarf_stack_pct = pct(stats.dwarf_groups, retained);
    let lbr_stack_pct = pct(stats.lbr_groups, retained);
    let fp_stack_pct = pct(stats.fp_groups, retained);
    let ip_only_stack_pct = pct(stats.ip_only_groups, retained);

    let mut warnings = Vec::new();
    if retained == 0 {
        warnings.push("zero PMU samples retained".to_owned());
    }
    if info.lost_samples > 0 {
        warnings.push(format!(
            "{} sample records lost in kernel perf ring",
            info.lost_samples
        ));
    }
    if stats.dropped_unmapped_pid_groups > 0 {
        warnings.push(format!(
            "{} sample groups dropped from unmapped PIDs",
            stats.dropped_unmapped_pid_groups
        ));
    }
    if retained > 0 && unknown_frame_pct > 20.0 {
        warnings.push(format!(
            "{unknown_frame_pct:.1}% of samples have unresolved [unknown] leaf frames"
        ));
    }
    if retained > 0 && truncated_stack_pct > 20.0 {
        warnings.push(format!(
            "{truncated_stack_pct:.1}% of call stacks truncated before reaching root (try --stack-size 64k)"
        ));
    }
    if let Some(tma) = tma {
        if !tma.precise_attribution {
            warnings.push(
                "TMA per-function metrics use window-smeared attribution (precise_attribution=false); \
                 functions with <30 samples in a metric's counter group are NULL"
                    .to_owned(),
            );
        }
        if let Some(min_samples) = tma.min_group_samples
            && min_samples < 30
        {
            warnings.push(format!(
                "lowest TMA counter group has only {min_samples} samples (<30); run longer for stable ratios"
            ));
        }
        if tma.zeroed_l1_category {
            warnings.push(format!(
                "L1 top-down has a zero/missing category with residual {:+.1}%",
                tma.l1_residual.unwrap_or(0.0) * 100.0
            ));
        } else if tma.l1_validity == "out_of_bounds" {
            warnings.push(format!(
                "L1 top-down sum is {:.1}% (expected 90%-110%, residual {:+.1}%)",
                tma.l1_sum.unwrap_or(0.0) * 100.0,
                tma.l1_residual.unwrap_or(0.0) * 100.0
            ));
        }
    }
    if tables.has_table("allocation_capture")
        && let Ok((complete, produced, observed)) = tables.connection().query_row(
            "SELECT MIN(complete)::BIGINT, SUM(produced)::BIGINT, SUM(observed_operations)::BIGINT
             FROM allocation_capture",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<i64>>(0)?.unwrap_or(1),
                    row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                ))
            },
        )
        && complete == 0
    {
        let missing = produced.saturating_sub(observed);
        warnings.push(format!(
            "allocation capture incomplete ({missing}/{produced} ops missing), alloc_site_memory omitted to avoid ambiguous address reuse"
        ));
    }

    RecordingValidity {
        total_samples: stats.total_groups,
        retained_samples: retained,
        lost_samples: info.lost_samples,
        dropped_unmapped_pid_samples: stats.dropped_unmapped_pid_groups,
        precise_attribution: tma.map(|t| t.precise_attribution),
        unknown_frame_pct,
        truncated_stack_pct,
        dwarf_stack_pct,
        lbr_stack_pct,
        fp_stack_pct,
        ip_only_stack_pct,
        l1_sum: tma.and_then(|t| t.l1_sum),
        l1_residual: tma.and_then(|t| t.l1_residual),
        l1_validity: tma.map(|t| t.l1_validity.clone()),
        min_group_samples: tma.and_then(|t| t.min_group_samples),
        warnings,
    }
}

fn write_recording_validity(tables: &Tables, validity: &RecordingValidity) -> Result<()> {
    let mut columns = Columns::default();
    columns.i64("total_samples", vec![validity.total_samples as i64]);
    columns.i64("retained_samples", vec![validity.retained_samples as i64]);
    columns.i64("lost_samples", vec![validity.lost_samples as i64]);
    columns.i64(
        "dropped_unmapped_pid_samples",
        vec![validity.dropped_unmapped_pid_samples as i64],
    );
    columns.bool_opt("precise_attribution", vec![validity.precise_attribution]);
    columns.f64("unknown_frame_pct", vec![validity.unknown_frame_pct]);
    columns.f64("truncated_stack_pct", vec![validity.truncated_stack_pct]);
    columns.f64("dwarf_stack_pct", vec![validity.dwarf_stack_pct]);
    columns.f64("lbr_stack_pct", vec![validity.lbr_stack_pct]);
    columns.f64("fp_stack_pct", vec![validity.fp_stack_pct]);
    columns.f64("ip_only_stack_pct", vec![validity.ip_only_stack_pct]);
    columns.f64_opt("l1_sum", vec![validity.l1_sum]);
    columns.f64_opt("l1_residual", vec![validity.l1_residual]);
    columns.text_opt("l1_validity", vec![validity.l1_validity.clone()]);
    columns.i64_opt(
        "min_group_samples",
        vec![validity.min_group_samples.map(|v| v as i64)],
    );
    columns.text("warnings", vec![validity.warnings.join("; ")]);
    tables.write("recording_validity", columns.finish()?)
}

/// The `pmu_counters` column a scenario counter is stored in.
pub(crate) fn event_column_name(event: &(EventType, String)) -> String {
    match event.0 {
        EventType::PmuCustom => format!("pmu_{}", event.1.replace('.', "_")),
        _ => event.0.to_string(),
    }
}

/// The `pmu_counters` column a recorded sample's interned event name maps to.
pub(crate) fn event_column_name_for(name: &str) -> String {
    let name = match name.to_ascii_lowercase().as_str() {
        "branches" => "pmu_branch_instructions",
        "cache_references" => "pmu_llc_references",
        "cache_misses" => "pmu_llc_misses",
        _ => name,
    };
    let column = format!("pmu_{}", name.replace('.', "_"));
    crate::utils::event_type_from_name(name)
        .or_else(|| crate::utils::event_type_from_name(&column))
        .map_or(column, |ty| ty.to_string())
}

/// One row per rung considered for this recording: the chosen capture strategy
/// and every better one, with the reason it was unavailable.
fn write_capture_fidelity(tables: &Tables, info: &RecordInfo) -> Result<()> {
    let mut scenario = Vec::new();
    let mut rung = Vec::new();
    let mut status = Vec::new();
    let mut reason = Vec::new();
    for fidelity in &info.capture_fidelity {
        for rejected in &fidelity.rejected {
            scenario.push(fidelity.scenario.clone());
            rung.push(rejected.rung.clone());
            status.push("rejected".to_string());
            reason.push(rejected.reason.clone());
        }
        scenario.push(fidelity.scenario.clone());
        rung.push(fidelity.rung.clone());
        status.push("chosen".to_string());
        reason.push(String::new());
    }

    let mut columns = Columns::default();
    columns.text("scenario", scenario);
    columns.text("rung", rung);
    columns.text("status", status);
    columns.text("reason", reason);
    tables.write("capture_fidelity", columns.finish()?)
}

fn write_hotspots(tables: &Tables) -> Result<()> {
    let available = tables.columns("pmu_counters");
    let counter = |name: &str| {
        if available.iter().any(|column| column == name) {
            format!("pmu_counters.{}", quote_identifier(name))
        } else {
            "CAST(NULL AS BIGINT)".to_owned()
        }
    };
    let total = |name: &str| {
        if available.iter().any(|column| column == name) {
            format!("(SELECT SUM({}) FROM pmu_counters)", quote_identifier(name))
        } else {
            "CAST(NULL AS BIGINT)".to_owned()
        }
    };
    let cycles = counter("pmu_cycles");
    let instructions = counter("pmu_instructions");
    let branch_misses = counter("pmu_branch_misses");
    let branch_instructions = counter("pmu_branch_instructions");
    let llc_misses = counter("pmu_llc_misses");
    let llc_references = counter("pmu_llc_references");

    tables.write_query(
        "hotspots",
        &format!(
            "SELECT
                proc_map.outer_func_name AS func_name,
                proc_map.outer_func_name AS outer_func_name,
                MODE(proc_map.leaf_func_name) AS leaf_func_name,
                SUM({cycles}) * 1.0 / {} AS total,
                CAST(SUM({cycles}) AS BIGINT) AS cycles,
                CAST(SUM({instructions}) AS BIGINT) AS instructions,
                SUM({instructions}) * 1.0 / SUM({cycles}) AS ipc,
                SUM({branch_misses} * 1.0 / pmu_counters.confidence) * 1.0
                    / SUM({branch_instructions} * 1.0 / pmu_counters.confidence) AS branch_miss_rate,
                SUM({branch_misses} * 1.0 / pmu_counters.confidence) * 1.0
                    / SUM({instructions}) * 1000 AS branch_mpki,
                SUM({llc_misses} * 1.0 / pmu_counters.confidence) * 1.0
                    / (SUM({llc_misses} * 1.0 / pmu_counters.confidence)
                       + SUM({llc_references} * 1.0 / pmu_counters.confidence)) AS cache_miss_rate,
                SUM({llc_misses} * 1.0 / pmu_counters.confidence) * 1.0
                    / SUM({instructions}) * 1000 AS cache_mpki
             FROM pmu_counters
             INNER JOIN proc_map
               ON pmu_counters.process_id = proc_map.pid AND pmu_counters.ip = proc_map.ip
             GROUP BY proc_map.outer_func_name",
            total("pmu_cycles")
        ),
    )
}

fn write_derived_metrics(tables: &Tables) -> Result<()> {
    write_metric_definitions(tables, &libprof::host_metrics())
}

fn write_metric_definitions(tables: &Tables, metrics: &[libprof::Metric]) -> Result<()> {
    let available = tables.columns("pmu_counters");
    let mut rows = Vec::<(String, f64, Option<String>, String)>::new();
    for metric in metrics {
        let Ok(event_names) = metric.expression.event_names() else {
            continue;
        };
        let mut values = HashMap::new();
        let mut applicable = true;
        for event_name in event_names {
            let column = event_column_name_for(&event_name);
            if !available.iter().any(|name| name == &column) {
                applicable = false;
                break;
            }
            let value: Option<f64> = tables.connection().query_row(
                &format!(
                    "SELECT CAST(SUM({}) AS DOUBLE) FROM pmu_counters",
                    quote_identifier(&column)
                ),
                [],
                |row| row.get(0),
            )?;
            let Some(value) = value else {
                applicable = false;
                break;
            };
            values.insert(event_name, value);
        }
        if !applicable {
            continue;
        }
        let Ok(value) = metric.expression.evaluate(&values) else {
            continue;
        };
        rows.retain(|row| row.0 != metric.name);
        rows.push((
            metric.name.clone(),
            value,
            metric.unit.clone(),
            metric.expression.0.clone(),
        ));
    }

    let mut columns = Columns::default();
    columns.text("name", rows.iter().map(|row| row.0.clone()).collect());
    columns.f64("value", rows.iter().map(|row| row.1).collect());
    columns.text_opt("unit", rows.iter().map(|row| row.2.clone()).collect());
    columns.text("expression", rows.iter().map(|row| row.3.clone()).collect());
    tables.write("derived_metrics", columns.finish()?)
}
