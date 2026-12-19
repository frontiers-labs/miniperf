use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use mperf_data::{RecordInfo, ScenarioInfo};

use store::query::quote_identifier;
use store::{Columns, Session as Tables};

/// Materialize the host-scoped resource tables. Clocks, temperatures and the
/// procfs telemetry are host state, so every scenario gets them.
pub(crate) fn write_host_telemetry(tables: &Tables, res_dir: &Path) -> Result<()> {
    let rows = if tables.has_table("resource_samples") {
        ResourceRows::read(
            tables,
            "SELECT timestamp_ns, resource, resource_id, category, metric, value, unit, \
             scope, source, quality FROM resource_samples ORDER BY timestamp_ns",
        )?
    } else {
        ResourceRows::default()
    };
    rows.write(tables)?;
    write_summary(tables)?;
    remove_intermediates(tables, res_dir, "resource_samples")
}

/// One row per thing measured. Provenance is reported as it stood at the end
/// of the run rather than grouped on: a sensor that improved mid-recording —
/// a cluster's clock promoted off the governor's request onto the AMU, say —
/// would otherwise split one series into a row per source.
fn write_summary(tables: &Tables) -> Result<()> {
    tables.write_query(
        "snapshot_summary",
        "SELECT resource, resource_id, category, metric, MAX(value) AS value, unit, scope,
                arg_max(source, timestamp_ns) AS source,
                arg_max(quality, timestamp_ns) AS quality
         FROM snapshot_resource_samples
         GROUP BY resource, resource_id, category, metric, unit, scope",
    )
}

/// Materialize the snapshot-only tables from the procfs and bpftrace side files.
pub(crate) fn process(tables: &Tables, info: &RecordInfo, res_dir: &Path) -> Result<()> {
    merge_bpf_metrics(tables)?;
    write_processes(tables)?;
    remove_intermediates(tables, res_dir, "process_samples")?;
    write_findings(tables, info)
}

/// Delete the record-time intermediates once the final snapshot tables are
/// materialized, mirroring `samples_raw`.
fn remove_intermediates(tables: &Tables, res_dir: &Path, table: &str) -> Result<()> {
    tables
        .connection()
        .execute_batch(&format!("DROP VIEW IF EXISTS {};", quote_identifier(table)))?;
    for entry in std::fs::read_dir(res_dir)? {
        let path = entry?.path();
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if path.extension().is_some_and(|ext| ext == "parquet")
            && store::table_base_name(stem) == table
        {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// The `snapshot_resource_samples` columns, accumulated for one rewrite.
#[derive(Default)]
struct ResourceRows {
    timestamp_ns: Vec<i64>,
    resource: Vec<String>,
    resource_id: Vec<String>,
    category: Vec<String>,
    metric: Vec<String>,
    value: Vec<f64>,
    unit: Vec<String>,
    scope: Vec<String>,
    source: Vec<String>,
    quality: Vec<String>,
}

impl ResourceRows {
    fn read(tables: &Tables, select: &str) -> Result<Self> {
        let mut rows = Self::default();
        let mut statement = tables.connection().prepare(select)?;
        let mut result = statement.query([])?;
        while let Some(row) = result.next()? {
            rows.timestamp_ns.push(row.get(0)?);
            rows.resource.push(row.get(1)?);
            rows.resource_id.push(row.get(2)?);
            rows.category.push(row.get(3)?);
            rows.metric.push(row.get(4)?);
            rows.value.push(row.get(5)?);
            rows.unit.push(row.get(6)?);
            rows.scope.push(row.get(7)?);
            rows.source.push(row.get(8)?);
            rows.quality.push(row.get(9)?);
        }
        Ok(rows)
    }

    fn write(self, tables: &Tables) -> Result<()> {
        let mut columns = Columns::default();
        columns.i64("timestamp_ns", self.timestamp_ns);
        columns.text("resource", self.resource);
        columns.text("resource_id", self.resource_id);
        columns.text("category", self.category);
        columns.text("metric", self.metric);
        columns.f64("value", self.value);
        columns.text("unit", self.unit);
        columns.text("scope", self.scope);
        columns.text("source", self.source);
        columns.text("quality", self.quality);
        tables.write("snapshot_resource_samples", columns.finish()?)
    }
}

/// Append the bpftrace-derived aggregates to the materialized resource
/// samples. They are attributed to the profiled process tree, so unlike clocks
/// and temperatures they belong to the snapshot scenario only.
fn merge_bpf_metrics(tables: &Tables) -> Result<()> {
    if !tables.has_table("bpf_metrics") {
        return Ok(());
    }
    let mut rows = ResourceRows::read(
        tables,
        "SELECT timestamp_ns, resource, resource_id, category, metric, value, unit, \
         scope, source, quality FROM snapshot_resource_samples ORDER BY timestamp_ns",
    )?;
    let mut statement = tables
        .connection()
        .prepare("SELECT metric, value FROM bpf_metrics")?;
    let values = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        })?
        .collect::<store::duckdb::Result<HashMap<_, _>>>()?;
    let latest = rows.timestamp_ns.iter().copied().max().unwrap_or(0);
    for (bpf_resource, bpf_category, bpf_metric, bpf_unit, bpf_value) in [
        (
            "cpu",
            "saturation",
            "run_queue_latency",
            "nanoseconds",
            values.get("runq_ns").copied().unwrap_or(0.0)
                / values.get("runq_count").copied().unwrap_or(0.0).max(1.0),
        ),
        (
            "disk",
            "saturation",
            "block_latency",
            "nanoseconds",
            values.get("block_latency_ns").copied().unwrap_or(0.0)
                / values.get("block_count").copied().unwrap_or(0.0).max(1.0),
        ),
        (
            "disk",
            "utilization",
            "block_bytes",
            "bytes",
            values.get("block_bytes").copied().unwrap_or(0.0),
        ),
        (
            "network",
            "errors",
            "tcp_retransmits",
            "events",
            values.get("tcp_retransmits").copied().unwrap_or(0.0),
        ),
    ] {
        rows.timestamp_ns.push(latest);
        rows.resource.push(bpf_resource.to_owned());
        rows.resource_id.push("process_tree".to_owned());
        rows.category.push(bpf_category.to_owned());
        rows.metric.push(bpf_metric.to_owned());
        rows.value.push(bpf_value);
        rows.unit.push(bpf_unit.to_owned());
        rows.scope.push("process_tree".to_owned());
        rows.source.push("bpftrace".to_owned());
        rows.quality.push("attributed".to_owned());
    }
    rows.write(tables)?;
    write_summary(tables)
}

fn write_processes(tables: &Tables) -> Result<()> {
    if tables.has_table("process_samples") {
        return tables.write_query(
            "snapshot_processes",
            "SELECT pid, ppid, start_ticks, first_seen_ns, last_seen_ns, command, quality \
             FROM process_samples ORDER BY first_seen_ns, pid",
        );
    }
    let mut columns = Columns::default();
    columns.i64("pid", Vec::new());
    columns.i64("ppid", Vec::new());
    columns.i64("start_ticks", Vec::new());
    columns.i64("first_seen_ns", Vec::new());
    columns.i64("last_seen_ns", Vec::new());
    columns.text("command", Vec::new());
    columns.text("quality", Vec::new());
    tables.write("snapshot_processes", columns.finish()?)
}

pub(crate) fn write_collectors(tables: &Tables, info: &RecordInfo) -> Result<()> {
    let mut name = Vec::new();
    let mut status = Vec::new();
    let mut source = Vec::new();
    let mut quality = Vec::new();
    let mut message = Vec::new();
    // Recordings made before collector status was scenario-independent carry
    // it inside `ScenarioInfo::Snapshot`.
    let collectors = if info.collectors.is_empty() {
        match &info.scenario_info {
            ScenarioInfo::Snapshot(snapshot) => snapshot.collectors.as_slice(),
            _ => &[],
        }
    } else {
        info.collectors.as_slice()
    };
    for collector in collectors {
        name.push(collector.name.clone());
        status.push(collector.status.clone());
        source.push(collector.source.clone());
        quality.push(collector.quality.clone());
        message.push(collector.message.clone());
    }

    let mut columns = Columns::default();
    columns.text("name", name);
    columns.text("status", status);
    columns.text("source", source);
    columns.text("quality", quality);
    columns.text("message", message);
    tables.write("snapshot_collectors", columns.finish()?)
}

fn write_findings(tables: &Tables, info: &RecordInfo) -> Result<()> {
    let duration_ns = tables
        .scalar_f64("SELECT MAX(timestamp_ns) FROM snapshot_resource_samples")
        .unwrap_or(0.0)
        .max(1.0);
    let duration_s = duration_ns / 1_000_000_000.0;
    let cgroup_cpu_s = max_metric(tables, "cgroup_cpu_time");
    let user_s = {
        let cg = max_metric(tables, "cgroup_user_time");
        if cg > 0.0 {
            cg
        } else {
            max_metric(tables, "user_time")
        }
    };
    let sys_s = {
        let cg = max_metric(tables, "cgroup_system_time");
        if cg > 0.0 {
            cg
        } else {
            max_metric(tables, "system_time")
        }
    };
    let cpu_s = if cgroup_cpu_s > 0.0 {
        cgroup_cpu_s
    } else {
        user_s + sys_s
    };
    let logical = info.logical_cpu_count.unwrap_or(1).max(1) as f64;
    let busy_cores = cpu_s / duration_s;
    let cpu_percent = busy_cores / logical * 100.0;
    let active_threads = if tables.has_table("pmu_counters") {
        tables
            .scalar_f64("SELECT COUNT(DISTINCT thread_id) FROM pmu_counters")
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let on_cpu_ratio = if active_threads > 0.0 {
        busy_cores / active_threads
    } else {
        0.0
    };
    let on_cpu_pct = (on_cpu_ratio * 100.0).clamp(0.0, 100.0);
    let user_sys_total = user_s + sys_s;
    let user_pct = if user_sys_total > 0.0 {
        user_s / user_sys_total * 100.0
    } else {
        0.0
    };
    let sys_pct = if user_sys_total > 0.0 {
        sys_s / user_sys_total * 100.0
    } else {
        0.0
    };
    let cgroup_memory = max_metric(tables, "cgroup_memory_peak");
    let rss = if cgroup_memory > 0.0 {
        cgroup_memory
    } else {
        max_metric(tables, "pss").max(max_metric(tables, "rss"))
    };
    let host_total = max_metric(tables, "host_total");
    let cgroup_limit = max_metric(tables, "cgroup_memory_limit");
    let memory_capacity = if cgroup_limit > 0.0 {
        if host_total > 0.0 {
            cgroup_limit.min(host_total)
        } else {
            cgroup_limit
        }
    } else {
        host_total
    };
    let memory_percent = if memory_capacity > 0.0 {
        rss / memory_capacity * 100.0
    } else {
        0.0
    };
    let cpu_psi =
        max_metric(tables, "cgroup_psi_some_avg10").max(max_metric(tables, "psi_some_avg10"));
    let major_faults = max_metric(tables, "major_faults");
    let oom_kills = max_metric(tables, "oom_kills");
    let read_gbps = rate_metric(tables, "dram_read_bytes", duration_s) / 1e9;
    let write_gbps = rate_metric(tables, "dram_write_bytes", duration_s) / 1e9;
    let network_errors = metric_delta_sum(
        tables,
        &[
            "receive_errors",
            "receive_drops",
            "transmit_errors",
            "transmit_drops",
        ],
    );
    let network_bytes = metric_delta_sum(tables, &["receive_bytes", "transmit_bytes"]);
    let tcp_retransmits = max_metric(tables, "tcp_retransmits");
    let network_utilization = max_network_utilization(tables, duration_s)?;
    let disk_busy = max_device_rate(tables, "busy_time", duration_s * 1_000.0) * 100.0;
    let tree_quality = if cgroup_cpu_s > 0.0 {
        "exact_process_tree"
    } else {
        "best_effort"
    };

    struct Finding {
        severity: &'static str,
        impact: f64,
        tie_order: u8,
        resource: &'static str,
        finding: String,
        evidence: String,
        recommendation: String,
        scope: &'static str,
        quality: &'static str,
    }

    let severity_tier = |severity: &str| match severity {
        "high" => 0_u8,
        "medium" => 1_u8,
        _ => 2_u8,
    };

    let mut findings = Vec::<Finding>::new();
    let cpu_evidence = if active_threads > 0.0 && cpu_s > 0.0 {
        format!(
            "average {busy_cores:.2} busy cores across {active_threads:.0} sampled thread(s) \
             ({on_cpu_pct:.0}% on-CPU; {user_pct:.0}% user / {sys_pct:.0}% sys); \
             {cpu_percent:.1}% of {logical:.0} logical CPUs; CPU PSI {cpu_psi:.1}%"
        )
    } else {
        format!(
            "average {busy_cores:.2} busy cores ({cpu_percent:.1}% of {logical:.0} logical CPUs); \
             CPU PSI {cpu_psi:.1}%"
        )
    };
    if cpu_percent >= 85.0 || cpu_psi >= 5.0 {
        findings.push(Finding {
            severity: "high",
            impact: cpu_percent.max(cpu_psi * 10.0),
            tie_order: 1,
            resource: "cpu",
            finding: "CPU capacity or run queue pressure is high".into(),
            evidence: cpu_evidence,
            recommendation: "Run `mperf record -s tma` to classify the CPU pipeline bottleneck, or `perf sched timehist` if scheduling delay is high.".into(),
            scope: "mixed",
            quality: tree_quality,
        });
    } else if cpu_s > 0.0 && busy_cores >= 0.70 && (active_threads <= 1.0 || on_cpu_ratio >= 0.70) {
        findings.push(Finding {
            severity: "high",
            impact: on_cpu_pct.max(cpu_percent),
            tie_order: 1,
            resource: "cpu",
            finding: "Workload is CPU-bound on active threads".into(),
            evidence: cpu_evidence,
            recommendation: "Run `mperf record -s tma` to classify the CPU pipeline bottleneck (frontend/code-size, memory, compute/retiring, or bad speculation).".into(),
            scope: "process_tree",
            quality: tree_quality,
        });
    } else if cpu_s > 0.0
        && duration_s >= 0.5
        && active_threads >= 1.0
        && busy_cores < 0.70
        && on_cpu_ratio < 0.50
    {
        findings.push(Finding {
            severity: "medium",
            impact: ((1.0 - on_cpu_ratio) * 100.0).clamp(0.0, 100.0),
            tie_order: 4,
            resource: "cpu",
            finding: "Workload spends substantial time off-CPU / waiting".into(),
            evidence: cpu_evidence,
            recommendation: "CPU sampling only observes on-CPU time. Inspect disk, network, memory, and scheduling findings, then trace waits with `strace -c -f` or `perf sched`.".into(),
            scope: "process_tree",
            quality: tree_quality,
        });
    } else {
        findings.push(Finding {
            severity: "info",
            impact: cpu_percent,
            tie_order: 10,
            resource: "cpu",
            finding: "CPU capacity has headroom".into(),
            evidence: cpu_evidence,
            recommendation: "Run `mperf record -s tma` if this workload is latency- or throughput-sensitive on CPU.".into(),
            scope: "process_tree",
            quality: tree_quality,
        });
    }

    // Ignore trivial startup page faults: require sustained or non-trivial
    // paging volume before raising a high-severity memory pressure finding.
    let major_faults_per_s = major_faults / duration_s.max(1.0);
    let paging_pressure =
        major_faults >= 50.0 || (major_faults >= 10.0 && major_faults_per_s >= 10.0);
    if memory_percent >= 85.0 || paging_pressure || oom_kills > 0.0 {
        let impact = if oom_kills > 0.0 {
            100.0
        } else {
            memory_percent.max((major_faults_per_s * 2.0).min(100.0))
        };
        findings.push(Finding {
            severity: "high",
            impact,
            tie_order: 2,
            resource: "memory",
            finding: "Memory capacity or paging pressure is visible".into(),
            evidence: format!(
                "peak tree memory {:.1} MiB ({memory_percent:.1}% of host); major faults {major_faults:.0} ({major_faults_per_s:.1}/s); OOM kills {oom_kills:.0}",
                rss / 1048576.0
            ),
            recommendation: "Run `mperf record --scenario mem` and inspect allocation lifetime, working set, locality, and DRAM traffic.".into(),
            scope: "mixed",
            quality: if cgroup_memory > 0.0 {
                "exact_process_tree"
            } else {
                "best_effort"
            },
        });
    }
    if read_gbps + write_gbps > 0.0 {
        findings.push(Finding {
            severity: "info",
            impact: read_gbps + write_gbps,
            tie_order: 20,
            resource: "memory",
            finding: "System DRAM traffic was measurable".into(),
            evidence: format!(
                "average {:.2} GB/s read and {:.2} GB/s write",
                read_gbps, write_gbps
            ),
            recommendation: "Treat this as system-scoped. Run the memory scenario when workload-specific traffic and a sustainable bandwidth comparison are needed.".into(),
            scope: "system_during_target",
            quality: "exact_system",
        });
    }
    if disk_busy >= 80.0 {
        findings.push(Finding {
            severity: "high",
            impact: disk_busy,
            tie_order: 3,
            resource: "disk",
            finding: "A block device was highly utilized".into(),
            evidence: format!("maximum device busy estimate {disk_busy:.1}%"),
            recommendation: "Use `iostat -xz 1` and BPF block latency tracing (`biolatency`/`biosnoop`) to identify the device and I/O path.".into(),
            scope: "system_during_target",
            quality: "exact_system",
        });
    }

    // Gate unattributed host NIC errors/drops on non-trivial traffic and error
    // rate so ambient host drops do not fire on offline local workloads.
    let network_error_rate = network_errors / duration_s.max(1.0);
    let significant_host_errors = network_errors >= 10.0
        && network_error_rate >= 5.0
        && (network_utilization >= 1.0 || network_bytes >= 1_000_000.0);
    if network_utilization >= 70.0 || tcp_retransmits > 0.0 || significant_host_errors {
        findings.push(Finding {
            severity: "medium",
            impact: network_utilization.max(tcp_retransmits).max(network_error_rate),
            tie_order: 4,
            resource: "network",
            finding: "Network utilization or reliability needs attention".into(),
            evidence: format!(
                "maximum known-link utilization {network_utilization:.1}%; {network_errors:.0} host interface errors/drops; {tcp_retransmits:.0} attributed TCP retransmits"
            ),
            recommendation: "Inspect `ip -s link`, `ss -ti`, retransmits, and then capture packets on the affected interface if needed.".into(),
            scope: "mixed",
            quality: if tcp_retransmits > 0.0 {
                "attributed"
            } else {
                "exact_system"
            },
        });
    }

    let throttle_events = metric_delta_sum(tables, &["throttle_events"]);
    let cpufreq_degraded = host_telemetry_degraded(tables);
    let slowest = slowest_cpu_cluster(tables);
    if let Some((id, frequency, frequency_max)) = slowest {
        let shortfall_pct = ((1.0 - frequency / frequency_max) * 100.0).max(0.0);
        if throttle_events > 0.0 || (frequency < frequency_max * 0.9 && !cpufreq_degraded) {
            findings.push(Finding {
                severity: "high",
                impact: shortfall_pct.max(throttle_events),
                tie_order: 5,
                resource: "cpu",
                finding: "The host clocked below its ceiling".into(),
                evidence: format!(
                    "{id} averaged {:.2} GHz of its {:.2} GHz ceiling; {throttle_events:.0} throttle events during the run",
                    frequency / 1e9,
                    frequency_max / 1e9
                ),
                recommendation: "Check cooling, the power limits (`cpupower frequency-info`, RAPL/`platform_profile`) and the governor before micro-optimizing: every counter in this recording was measured at the reduced clock.".into(),
                scope: "system_during_target",
                quality: "exact_system",
            });
        } else if frequency < frequency_max * 0.9 && cpufreq_degraded {
            findings.push(Finding {
                severity: "info",
                impact: shortfall_pct,
                tie_order: 30,
                resource: "cpu",
                finding: "Clock-ceiling check downgraded due to unreliable cpufreq readings".into(),
                evidence: format!(
                    "{id} averaged {:.2} GHz of its {:.2} GHz ceiling, but host_telemetry discarded invalid cpufreq readings and observed 0 hardware throttle events",
                    frequency / 1e9,
                    frequency_max / 1e9
                ),
                recommendation: "Verify actual CPU frequency with hardware APERF/MPERF or `turbostat` before concluding thermal or power throttling.".into(),
                scope: "system_during_target",
                quality: "best_effort",
            });
        }
    }

    let mut unavailable = tables.connection().prepare(
        "SELECT name, status, message FROM snapshot_collectors WHERE status <> 'available'",
    )?;
    let degraded = unavailable
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<store::duckdb::Result<Vec<_>>>()?;
    for (name, state, message) in degraded {
        findings.push(Finding {
            severity: "info",
            impact: 0.0,
            tie_order: 90,
            resource: "coverage",
            finding: format!("Collector {name} is {state}"),
            evidence: message,
            recommendation: "Use the recorded fallback data or grant the documented kernel capabilities before repeating a latency-attributed snapshot.".into(),
            scope: "collector",
            quality: "unavailable",
        });
    }
    findings.sort_by(|left, right| {
        severity_tier(left.severity)
            .cmp(&severity_tier(right.severity))
            .then_with(|| right.impact.total_cmp(&left.impact))
            .then_with(|| left.tie_order.cmp(&right.tie_order))
            .then_with(|| left.finding.cmp(&right.finding))
    });

    let mut columns = Columns::default();
    columns.i64("rank", (1..=findings.len() as i64).collect::<Vec<_>>());
    columns.text(
        "severity",
        findings.iter().map(|f| f.severity.to_owned()).collect(),
    );
    columns.text(
        "resource",
        findings.iter().map(|f| f.resource.to_owned()).collect(),
    );
    columns.text(
        "finding",
        findings.iter().map(|f| f.finding.clone()).collect(),
    );
    columns.text(
        "evidence",
        findings.iter().map(|f| f.evidence.clone()).collect(),
    );
    columns.text(
        "recommendation",
        findings.iter().map(|f| f.recommendation.clone()).collect(),
    );
    columns.text(
        "scope",
        findings.iter().map(|f| f.scope.to_owned()).collect(),
    );
    columns.text(
        "quality",
        findings.iter().map(|f| f.quality.to_owned()).collect(),
    );
    tables.write("snapshot_findings", columns.finish()?)
}

fn host_telemetry_degraded(tables: &Tables) -> bool {
    tables
        .scalar_f64(
            "SELECT COUNT(*) FROM snapshot_collectors
             WHERE name = 'host_telemetry' AND status <> 'available'",
        )
        .is_some_and(|count| count > 0.0)
}

fn max_metric(tables: &Tables, metric: &str) -> f64 {
    let metric = metric.replace('\'', "''");
    tables
        .scalar_f64(&format!(
            "SELECT COALESCE(MAX(value), 0) FROM snapshot_resource_samples WHERE metric = '{metric}'"
        ))
        .unwrap_or(0.0)
}

/// The CPU cluster that spent the run furthest below its own ceiling, as
/// `(id, mean_hz, max_hz)`. Clocks only compare within a cluster: a machine
/// whose little cores sit at their 1.8GHz ceiling is not throttled just
/// because its big cores can reach 2.6GHz, and a GPU domain is not a CPU at
/// all.
fn slowest_cpu_cluster(tables: &Tables) -> Option<(String, f64, f64)> {
    let mut statement = tables
        .connection()
        .prepare(
            "SELECT resource_id, mean_hz, max_hz FROM (
               SELECT resource_id,
                      AVG(value) FILTER (WHERE metric = 'frequency') AS mean_hz,
                      MAX(value) FILTER (WHERE metric = 'frequency_max') AS max_hz
               FROM snapshot_resource_samples
               WHERE resource = 'cpu' AND metric IN ('frequency', 'frequency_max')
               GROUP BY resource_id
             ) WHERE mean_hz > 0 AND max_hz > 0 ORDER BY mean_hz / max_hz LIMIT 1",
        )
        .ok()?;
    statement
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .ok()
}

fn rate_metric(tables: &Tables, metric: &str, duration_s: f64) -> f64 {
    let metric = metric.replace('\'', "''");
    tables
        .scalar_f64(&format!(
            "SELECT COALESCE(MAX(value) - MIN(value), 0) FROM snapshot_resource_samples
             WHERE metric = '{metric}'"
        ))
        .unwrap_or(0.0)
        / duration_s.max(f64::EPSILON)
}

fn metric_delta_sum(tables: &Tables, metrics: &[&str]) -> f64 {
    metrics
        .iter()
        .map(|metric| {
            let metric = metric.replace('\'', "''");
            tables
                .scalar_f64(&format!(
                    "SELECT COALESCE(SUM(delta), 0) FROM (
                       SELECT MAX(value)-MIN(value) AS delta
                       FROM snapshot_resource_samples
                       WHERE metric='{metric}' GROUP BY resource_id
                     )"
                ))
                .unwrap_or(0.0)
        })
        .sum()
}

fn max_device_rate(tables: &Tables, metric: &str, duration_units: f64) -> f64 {
    tables
        .scalar_f64(&format!(
            "SELECT COALESCE(MAX(delta), 0) FROM (
               SELECT MAX(value)-MIN(value) AS delta FROM snapshot_resource_samples
               WHERE metric='{metric}' GROUP BY resource_id
             )"
        ))
        .unwrap_or(0.0)
        / duration_units.max(f64::EPSILON)
}

fn max_network_utilization(tables: &Tables, duration_s: f64) -> Result<f64> {
    let mut statement = tables.connection().prepare(
        "SELECT resource_id, metric, MAX(value) AS maximum, MIN(value) AS minimum
         FROM snapshot_resource_samples
         WHERE resource='network' AND metric IN ('receive_bytes','transmit_bytes','link_capacity')
         GROUP BY resource_id, metric",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, f64>(3)?,
            ))
        })?
        .collect::<store::duckdb::Result<Vec<_>>>()?;
    let mut devices = HashMap::<String, (f64, f64)>::new();
    for (device, metric, maximum, minimum) in rows {
        let values = devices.entry(device).or_default();
        if metric == "link_capacity" {
            values.1 = maximum;
        } else {
            values.0 += (maximum - minimum).max(0.0);
        }
    }
    Ok(devices
        .values()
        .filter(|(_, capacity)| *capacity > 0.0)
        .map(|(bytes, capacity)| bytes * 8.0 / duration_s.max(f64::EPSILON) / capacity * 100.0)
        .fold(0.0, f64::max))
}
