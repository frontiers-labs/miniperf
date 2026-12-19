use std::collections::{HashMap, HashSet};

use anyhow::Result;
use mperf_data::{EventType, ScenarioInfo};

use super::event_column_name;
use store::{Columns, Session as Tables};

/// Minimum number of samples required in a metric's counter group(s) before
/// emitting a per-function TMA ratio. Below this threshold a ratio is mostly
/// sampling noise and is emitted as `NULL`.
const MIN_GROUP_SAMPLES: u64 = 30;

/// Recording-wide TMA validity summary surfaced into `recording_validity`.
#[derive(Debug, Clone, Default)]
pub(crate) struct TmaValidity {
    pub precise_attribution: bool,
    pub l1_sum: Option<f64>,
    pub l1_residual: Option<f64>,
    pub l1_validity: String,
    pub min_group_samples: Option<u64>,
    pub zeroed_l1_category: bool,
}

/// Materialize the per-function `tma` table plus the interval and summary
/// tables the UI reads without re-expanding formulas.
pub(crate) fn process(tables: &Tables, info: &ScenarioInfo) -> Result<TmaValidity> {
    let ScenarioInfo::TMA(info) = info else {
        unreachable!("TMA tables require TMA recording metadata");
    };

    let attribution_quality = if info.precise_attribution {
        "precise"
    } else {
        "window_smeared"
    };

    let columns = info
        .metrics
        .iter()
        .map(|metric| {
            let sql = metric_expression(info, metric)?;
            let filters = metric_required_filters(info, metric)?;
            let guard = sample_count_guard(&filters, MIN_GROUP_SAMPLES);
            let col = metric.name.replace('.', "_");
            Ok::<String, anyhow::Error>(format!(
                "CASE WHEN {guard} THEN CAST(({sql}) AS DOUBLE) ELSE NULL END AS {col}"
            ))
        })
        .collect::<Result<Vec<_>>>()?
        .join(",\n");

    let all_group_filters = distinct_group_filters(info);
    let min_group_samples_expr = min_group_count_expr(&all_group_filters);

    let symbol = "COALESCE(proc_map.symbol_name, CASE WHEN proc_map.outer_func_name = '[unknown]'
                   THEN printf('0x%x', proc_map.ip) ELSE proc_map.outer_func_name END)";

    let metric_cols = if columns.is_empty() {
        String::new()
    } else {
        format!("{columns},")
    };

    let has_metric = |name: &str| {
        info.metrics
            .iter()
            .any(|m| m.name == name && m.cpus.is_none())
    };
    let has_core_l1 = has_metric("retiring")
        && has_metric("fe_bound")
        && has_metric("be_bound")
        && has_metric("bad_speculation");
    let has_smt = has_metric("smt_contention");

    let l1_columns = if has_core_l1 {
        let sum_expr = if has_smt {
            "retiring + fe_bound + be_bound + bad_speculation + COALESCE(smt_contention, 0.0)"
        } else {
            "retiring + fe_bound + be_bound + bad_speculation"
        };
        format!(
            "CAST(({sum_expr}) AS DOUBLE) AS l1_sum,
             CAST((1.0 - ({sum_expr})) AS DOUBLE) AS l1_residual,
             CASE
                 WHEN ({sum_expr}) IS NULL THEN 'insufficient_samples'
                 WHEN (retiring = 0.0 OR fe_bound = 0.0 OR be_bound = 0.0 OR bad_speculation = 0.0)
                      AND ABS(1.0 - ({sum_expr})) > 0.10 THEN 'suspect_zero_category'
                 WHEN ({sum_expr}) < 0.90 OR ({sum_expr}) > 1.10 THEN 'out_of_bounds'
                 ELSE 'valid'
             END AS l1_validity"
        )
    } else {
        "CAST(NULL AS DOUBLE) AS l1_sum,
         CAST(NULL AS DOUBLE) AS l1_residual,
         CAST(NULL AS VARCHAR) AS l1_validity"
            .to_owned()
    };

    tables.write_query(
        "tma",
        &format!(
            "WITH per_func AS (
                 SELECT
                     FIRST(proc_map.outer_func_name ORDER BY pmu_counters.timestamp) AS func_name,
                     FIRST(proc_map.outer_func_name ORDER BY pmu_counters.timestamp) AS outer_func_name,
                     MODE(proc_map.leaf_func_name) AS leaf_func_name,
                     COUNT(pmu_counters.pmu_cycles) AS num_samples,
                     CAST({min_group_samples_expr} AS BIGINT) AS min_group_samples,
                     '{attribution_quality}' AS attribution_quality,
                     SUM(pmu_counters.pmu_cycles) * 1.0 /
                         NULLIF((SELECT SUM(pmu_cycles) FROM pmu_counters), 0) AS total,
                     CAST(SUM(pmu_counters.pmu_cycles) AS BIGINT) AS cycles,
                     CAST(SUM(pmu_counters.pmu_instructions) AS BIGINT) AS instructions,
                     SUM(pmu_counters.pmu_instructions) * 1.0 /
                         NULLIF(SUM(pmu_counters.pmu_cycles), 0) AS ipc,
                     {metric_cols}
                     {symbol} AS symbol_name,
                     proc_map.module_path
                 FROM pmu_counters
                 INNER JOIN proc_map
                   ON pmu_counters.process_id = proc_map.pid AND pmu_counters.ip = proc_map.ip
                 GROUP BY {symbol}, proc_map.module_path
             )
             SELECT per_func.*,
                    {l1_columns}
             FROM per_func"
        ),
    )?;

    let mut intervals = Vec::new();
    for metric in &info.metrics {
        let sql = metric_expression(info, metric)?;
        let name = metric.name.replace('\'', "''");
        intervals.push(format!(
            "SELECT (timestamp // 1000000000) * 1000000000 AS start_ns, '{name}' AS metric,
                    CAST({sql} AS DOUBLE) AS value
             FROM pmu_counters GROUP BY timestamp // 1000000000"
        ));
    }
    tables.write_query(
        "tma_intervals",
        &if intervals.is_empty() {
            "SELECT CAST(NULL AS BIGINT) AS start_ns, CAST(NULL AS VARCHAR) AS metric,
                    CAST(NULL AS DOUBLE) AS value WHERE FALSE"
                .to_owned()
        } else {
            intervals.join("\nUNION ALL\n")
        },
    )?;

    // Evaluate recording-wide TMA summary rows in Rust so hierarchy ordering,
    // Level-1-only dominant ranking, and L1 residual validation share one exact
    // calculation.
    struct SummaryRow {
        metric: String,
        level: i64,
        parent: Option<String>,
        value: Option<f64>,
        samples: i64,
        cpus: Option<String>,
    }

    let mut summary_rows = Vec::with_capacity(info.metrics.len());
    let mut value_map = HashMap::<String, f64>::new();
    for metric in &info.metrics {
        let sql = metric_expression(info, metric)?;
        let filters = metric_required_filters(info, metric)?;
        let samples_expr = min_group_count_expr(&filters);
        let (raw_value, samples): (Option<f64>, i64) = tables.connection().query_row(
            &format!(
                "SELECT CAST(({sql}) AS DOUBLE), CAST({samples_expr} AS BIGINT) FROM pmu_counters"
            ),
            [],
            |row| Ok((row.get(0)?, row.get::<_, Option<i64>>(1)?.unwrap_or(0))),
        )?;
        let value = raw_value.filter(|v| v.is_finite());
        if let Some(v) = value {
            value_map.insert(metric.name.clone(), v);
        }
        let level = metric.name.matches('.').count() as i64 + 1;
        let parent = metric.name.rsplit_once('.').map(|(p, _)| p.to_owned());
        summary_rows.push(SummaryRow {
            metric: metric.name.clone(),
            level,
            parent,
            value,
            samples,
            cpus: metric.cpus.clone(),
        });
    }

    // Rank 'dominant' strictly within Level 1, and 'dominant_child' among the
    // dominant Level-1 category's direct Level-2 children.
    let dominant_l1 = summary_rows
        .iter()
        .filter(|row| row.level == 1 && row.value.is_some())
        .max_by(|a, b| a.value.unwrap().total_cmp(&b.value.unwrap()))
        .map(|row| row.metric.clone());

    let dominant_l2 = dominant_l1.as_ref().and_then(|parent| {
        summary_rows
            .iter()
            .filter(|row| {
                row.level == 2
                    && row.parent.as_deref() == Some(parent.as_str())
                    && row.value.is_some()
            })
            .max_by(|a, b| a.value.unwrap().total_cmp(&b.value.unwrap()))
            .map(|row| row.metric.clone())
    });

    // Order rows hierarchically: L1 categories descending by value, each
    // immediately followed by its L2 children descending by value, etc.
    summary_rows.sort_by(|left, right| {
        let left_key = tree_sort_key(&left.metric, &value_map);
        let right_key = tree_sort_key(&right.metric, &value_map);
        left_key
            .iter()
            .zip(right_key.iter())
            .find_map(|(l, r)| {
                let ord = l.total_cmp(r);
                (ord != std::cmp::Ordering::Equal).then_some(ord)
            })
            .unwrap_or_else(|| left_key.len().cmp(&right_key.len()))
            .then_with(|| left.metric.cmp(&right.metric))
    });

    let mut summary_cols = Columns::default();
    summary_cols.text(
        "metric",
        summary_rows.iter().map(|r| r.metric.clone()).collect(),
    );
    summary_cols.i64("level", summary_rows.iter().map(|r| r.level).collect());
    summary_cols.text_opt(
        "parent",
        summary_rows.iter().map(|r| r.parent.clone()).collect(),
    );
    summary_cols.f64_opt("value", summary_rows.iter().map(|r| r.value).collect());
    summary_cols.i64("samples", summary_rows.iter().map(|r| r.samples).collect());
    summary_cols.text_opt(
        "verdict",
        summary_rows
            .iter()
            .map(|r| {
                if dominant_l1.as_deref() == Some(r.metric.as_str()) {
                    Some("dominant".to_owned())
                } else if dominant_l2.as_deref() == Some(r.metric.as_str()) {
                    Some("dominant_child".to_owned())
                } else {
                    None
                }
            })
            .collect(),
    );
    tables.write("tma_summary", summary_cols.finish()?)?;

    // Compute recording-wide TMA validity metrics.
    let min_group_samples: Option<u64> = tables
        .connection()
        .query_row(
            &format!("SELECT CAST({min_group_samples_expr} AS BIGINT) FROM pmu_counters"),
            [],
            |row| row.get::<_, Option<i64>>(0),
        )?
        .map(|v| v.max(0) as u64);

    let canonical_l1: Vec<&SummaryRow> = summary_rows
        .iter()
        .filter(|r| r.level == 1 && r.cpus.is_none())
        .collect();
    let (l1_sum, l1_residual, zeroed_l1_category, l1_validity) = if canonical_l1.is_empty() {
        (None, None, false, "not_applicable".to_owned())
    } else if canonical_l1.iter().all(|r| r.value.is_none()) {
        (None, None, false, "missing".to_owned())
    } else {
        let sum: f64 = canonical_l1.iter().filter_map(|r| r.value).sum();
        let residual = 1.0 - sum;
        let zeroed = canonical_l1
            .iter()
            .any(|r| r.metric != "smt_contention" && r.value.is_none_or(|v| v == 0.0))
            && residual.abs() > 0.10;
        let validity = if zeroed {
            "suspect_zero_category"
        } else if !(0.90..=1.10).contains(&sum) {
            "out_of_bounds"
        } else {
            "valid"
        };
        (Some(sum), Some(residual), zeroed, validity.to_owned())
    };

    Ok(TmaValidity {
        precise_attribution: info.precise_attribution,
        l1_sum,
        l1_residual,
        l1_validity,
        min_group_samples,
        zeroed_l1_category,
    })
}

fn tree_sort_key(name: &str, values: &HashMap<String, f64>) -> Vec<f64> {
    let mut key = Vec::new();
    let mut path = String::new();
    for part in name.split('.') {
        if !path.is_empty() {
            path.push('.');
        }
        path.push_str(part);
        key.push(-values.get(&path).copied().unwrap_or(f64::NEG_INFINITY));
    }
    key
}

fn group_filter(
    info: &mperf_data::TMAInfo,
    group_name: &str,
    cpus: Option<&str>,
) -> Option<String> {
    let marker = info
        .groups
        .iter()
        .find(|candidate| candidate.name == group_name)
        .and_then(|group| {
            group
                .events
                .iter()
                .find(|event| event.as_str() != "cycles" && event.as_str() != "instructions")
        })
        .map(|event| tma_marker_column(&info.counters, event));
    let mut conditions = Vec::new();
    if let Some(marker) = marker {
        conditions.push(format!("pmu_counters.{marker} IS NOT NULL"));
    }
    if let Some(cpus) = cpus {
        conditions.push(cpu_predicate(cpus));
    }
    (!conditions.is_empty()).then(|| conditions.join(" AND "))
}

fn distinct_group_filters(info: &mperf_data::TMAInfo) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut filters = Vec::new();
    for group in &info.groups {
        if let Some(filter) = group_filter(info, &group.name, group.cpus.as_deref())
            && seen.insert(filter.clone())
        {
            filters.push(filter);
        }
    }
    filters
}

fn min_group_count_expr(filters: &[String]) -> String {
    match filters {
        [] => "COUNT(pmu_counters.pmu_cycles)".to_owned(),
        [only] => format!("COUNT(*) FILTER (WHERE {only})"),
        many => {
            let parts = many
                .iter()
                .map(|f| format!("COUNT(*) FILTER (WHERE {f})"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("LEAST({parts})")
        }
    }
}

fn sample_count_guard(filters: &[String], min_samples: u64) -> String {
    if filters.is_empty() {
        return format!("COUNT(pmu_counters.pmu_cycles) >= {min_samples}");
    }
    filters
        .iter()
        .map(|f| format!("COUNT(*) FILTER (WHERE {f}) >= {min_samples}"))
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// Collect every counter-group filter that a metric (and any nested metrics it
/// references) depends on.
fn metric_required_filters(
    info: &mperf_data::TMAInfo,
    metric: &pmu_data::TmaMetric,
) -> Result<Vec<String>> {
    fn collect(
        info: &mperf_data::TMAInfo,
        metric: &pmu_data::TmaMetric,
        visited: &mut HashSet<String>,
        seen: &mut HashSet<String>,
        out: &mut Vec<String>,
    ) -> Result<()> {
        if !visited.insert(metric.name.clone()) {
            return Ok(());
        }
        if let Some(group) = &metric.group
            && let Some(filter) = group_filter(info, group, metric.cpus.as_deref())
            && seen.insert(filter.clone())
        {
            out.push(filter);
        } else if let Some(cpus) = &metric.cpus {
            let filter = cpu_predicate(cpus);
            if seen.insert(filter.clone()) {
                out.push(filter);
            }
        }
        let expr = pmu_data::arith_parser::try_parse_expr(&metric.formula)
            .map_err(|error| anyhow::anyhow!("invalid TMA formula '{}': {error}", metric.name))?;
        let mut refs = Vec::new();
        collect_variables(&expr, &mut refs);
        for var in refs {
            if let Some(nested) = info.metrics.iter().find(|m| m.name == var) {
                collect(info, nested, visited, seen, out)?;
            }
        }
        Ok(())
    }

    let mut visited = HashSet::new();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    collect(info, metric, &mut visited, &mut seen, &mut out)?;
    Ok(out)
}

fn collect_variables(expr: &pmu_data::arith_parser::Expr, out: &mut Vec<String>) {
    use pmu_data::arith_parser::Expr;
    match expr {
        Expr::Variable(v) => out.push(v.clone()),
        Expr::Binary { lhs, rhs, .. } => {
            collect_variables(lhs, out);
            collect_variables(rhs, out);
        }
        Expr::Call { args, .. } => {
            for arg in args {
                collect_variables(arg, out);
            }
        }
        Expr::Constant(_) | Expr::Num(_) => {}
    }
}

fn metric_expression(info: &mperf_data::TMAInfo, metric: &pmu_data::TmaMetric) -> Result<String> {
    let expression = pmu_data::arith_parser::try_parse_expr(&metric.formula)
        .map_err(|error| anyhow::anyhow!("invalid TMA formula '{}': {error}", metric.name))?;
    let filter = match (&metric.group, &metric.cpus) {
        (Some(group), cpus) => group_filter(info, group, cpus.as_deref()),
        (None, Some(cpus)) => Some(cpu_predicate(cpus)),
        (None, None) => None,
    };
    Ok(build_tma_sql_expr(info, &expression, filter.as_deref()))
}

/// A predicate restricting a metric to one core cluster, from its sysfs
/// cpumask (`0,5-11`). Metrics on a heterogeneous host are only meaningful
/// within one core type, whose topdown parameters they were written for.
fn cpu_predicate(cpus: &str) -> String {
    let ranges = cpus
        .split(',')
        .filter_map(|part| match part.trim().split_once('-') {
            Some((low, high)) => Some((low.trim().parse::<u32>().ok()?, high.trim().parse().ok()?)),
            None => part.trim().parse::<u32>().ok().map(|cpu| (cpu, cpu)),
        })
        .map(|(low, high)| format!("pmu_counters.cpu BETWEEN {low} AND {high}"))
        .collect::<Vec<_>>();
    if ranges.is_empty() {
        return "TRUE".to_owned();
    }
    format!("({})", ranges.join(" OR "))
}

fn tma_marker_column(events: &[(EventType, String)], event: &str) -> String {
    events
        .iter()
        .find(|(_, name)| name == event)
        .map(event_column_name)
        .unwrap_or_else(|| format!("pmu_{}", event.replace('.', "_")))
}

fn build_tma_sql_expr(
    info: &mperf_data::TMAInfo,
    expression: &pmu_data::arith_parser::Expr,
    filter: Option<&str>,
) -> String {
    use pmu_data::arith_parser::{BinOp, Expr};

    match expression {
        Expr::Variable(variable) => info
            .counters
            .iter()
            .find_map(|(event_type, name)| {
                (name == variable).then(|| {
                    // Raw sums, not confidence-scaled ones: a formula divides
                    // events by the cycles of the same samples, and its group
                    // was scheduled as a whole, so both cover the same time.
                    let column = event_column_name(&(*event_type, name.clone()));
                    match filter {
                        Some(filter) => {
                            format!("SUM(CASE WHEN {filter} THEN pmu_counters.{column} END)")
                        }
                        None => format!("SUM(pmu_counters.{column})"),
                    }
                })
            })
            .unwrap_or_else(|| {
                let metric = info
                    .metrics
                    .iter()
                    .find(|metric| metric.name == *variable)
                    .unwrap_or_else(|| panic!("unknown TMA variable '{variable}'"));
                // A referenced metric is a ratio over its own group's
                // samples. The counter groups rotate, so the referencing
                // metric's samples do not carry the other group's events.
                let nested =
                    metric_expression(info, metric).unwrap_or_else(|error| panic!("{error}"));
                format!("({nested})")
            }),
        Expr::Constant(name) => info
            .constants
            .iter()
            .find(|constant| constant.name == *name)
            // A missing constant must make the metric unavailable, never turn
            // into a plausible-looking zero-valued result.
            .map_or_else(|| "NULL".to_string(), |constant| constant.value.to_string()),
        Expr::Binary { op, lhs, rhs } => {
            let lhs = build_tma_sql_expr(info, lhs, filter);
            let rhs = build_tma_sql_expr(info, rhs, filter);
            match op {
                BinOp::Add => format!("({lhs}) + ({rhs})"),
                BinOp::Sub => format!("({lhs}) - ({rhs})"),
                BinOp::Mul => format!("({lhs}) * ({rhs})"),
                BinOp::Div => {
                    format!("CAST(({lhs}) AS DOUBLE) / NULLIF(CAST(({rhs}) AS DOUBLE), 0)")
                }
                BinOp::Eq => format!("({lhs}) = ({rhs})"),
                BinOp::Lt => format!("({lhs}) < ({rhs})"),
                BinOp::Le => format!("({lhs}) <= ({rhs})"),
                BinOp::Gt => format!("({lhs}) > ({rhs})"),
                BinOp::Ge => format!("({lhs}) >= ({rhs})"),
            }
        }
        Expr::Call { name, args } => {
            let args = args
                .iter()
                .map(|arg| build_tma_sql_expr(info, arg, filter))
                .collect::<Vec<_>>();
            match name.to_ascii_lowercase().as_str() {
                "min" if args.len() == 2 => format!("least({}, {})", args[0], args[1]),
                "max" if args.len() == 2 => format!("greatest({}, {})", args[0], args[1]),
                "abs" if args.len() == 1 => format!("ABS({})", args[0]),
                "if" if args.len() == 3 => format!(
                    "CASE WHEN ({}) <> 0 THEN ({}) ELSE ({}) END",
                    args[0], args[1], args[2]
                ),
                _ => "NULL".to_owned(),
            }
        }
        Expr::Num(number) => number.to_string(),
    }
}
