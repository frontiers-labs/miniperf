use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use comfy_table::{Cell, CellAlignment, Color, Table};
use libprof::{CoScheduled, Counter, CounterValue, Metric, Process};
use num_format::{Locale, ToFormattedString};

/// PMU (hardware) counters, shown per-core on heterogeneous systems.
fn pmu_counters() -> Vec<Counter> {
    vec![
        Counter::Cycles,
        Counter::Instructions,
        Counter::LLCReferences,
        Counter::LLCMisses,
        Counter::BranchMisses,
        Counter::BranchInstructions,
        Counter::StalledCyclesBackend,
        Counter::StalledCyclesFrontend,
    ]
}

/// Software counters, which are not PMU/core specific.
fn software_counters() -> Vec<Counter> {
    vec![
        Counter::CpuClock,
        Counter::CpuMigrations,
        Counter::PageFaults,
        Counter::ContextSwitches,
    ]
}

pub fn do_stat(
    pid: Option<u32>,
    command: Vec<String>,
    event_names: Vec<String>,
    topdown_level: Option<u8>,
    duration: Option<Duration>,
    delay_ms: Option<i64>,
    control: Option<libprof::ControlSpec>,
) -> Result<()> {
    if pid.is_none() && command.is_empty() {
        anyhow::bail!(
            "stat requires a command, or --pid (optionally with --duration or a command)"
        );
    }

    let start_disabled = delay_ms.is_some_and(|ms| ms != 0);
    let mut control_channel = control
        .as_ref()
        .map(libprof::ControlChannel::open)
        .transpose()
        .context("failed to open --control channel")?;

    let process = if pid.is_none() || !command.is_empty() {
        Some(Process::new(&command, &[])?)
    } else {
        None
    };

    let capabilities = libprof::capabilities();
    if !capabilities.hardware_counters {
        eprintln!(
            "notice: no hardware PMU detected (VM/container or permissions); hardware counters may be unavailable"
        );
    }

    let supported = libprof::list_supported_counters(libprof::DriverKind::Default);
    let host_metrics = libprof::host_metrics();
    let topdown_scenario = if topdown_level.is_some() {
        Some(
            libprof::tma_scenario()
                .or_else(libprof::host_tma_scenario)
                .context("TMA is not supported on this CPU")?,
        )
    } else {
        None
    };
    let (mut counters, co_scheduled, metrics) = if let Some(scenario) = &topdown_scenario {
        let counters = scenario
            .events
            .iter()
            .map(|event| libprof::tma_counter(event))
            .collect();
        let co_scheduled = scenario
            .groups
            .iter()
            .map(|group| CoScheduled {
                counters: group
                    .events
                    .iter()
                    .map(|event| libprof::tma_counter(event))
                    .collect(),
                cpus: group.cpus.clone(),
            })
            .collect();
        (counters, co_scheduled, Vec::new())
    } else if event_names.is_empty() {
        let mut defaults = pmu_counters();
        defaults.extend(software_counters());
        let applicable = applicable_metrics(&host_metrics, &defaults);
        (defaults, Vec::new(), applicable)
    } else {
        let (counters, metrics) =
            requested_counters_and_metrics(&event_names, &supported, &host_metrics)?;
        (counters, Vec::new(), metrics)
    };

    let mut driver = loop {
        match libprof::CountingDriverBuilder::new()
            .counters(&counters)
            .co_scheduled(&co_scheduled)
            .process(process.as_ref())
            .pid(pid.map(|pid| pid as i32))
            .start_disabled(start_disabled)
            .build()
        {
            Ok(driver) => break driver,
            Err(error) if error.is_event_unsupported() => {
                let unsupported = error.counter_name().unwrap_or_default();
                let Some(index) = counters
                    .iter()
                    .position(|counter| counter.name() == unsupported)
                else {
                    return Err(error.into());
                };
                eprintln!("notice: {unsupported} is not supported by this PMU; omitting it");
                counters.remove(index);
                if counters.is_empty() {
                    return Err(error.into());
                }
            }
            Err(error) => return Err(error.into()),
        }
    };

    let interrupt = libprof::InterruptGuard::install();
    driver.reset()?;
    driver.start()?;
    let started = Instant::now();
    let mut delay_pending = delay_ms
        .filter(|&ms| ms > 0)
        .map(|ms| Duration::from_millis(ms as u64));
    if let Some(process) = &process
        && let Err(error) = process.cont()
    {
        let _ = driver.stop();
        return Err(anyhow!(error).context("failed to execute target command"));
    }
    loop {
        if let Some(delay) = delay_pending
            && started.elapsed() >= delay
        {
            driver.enable()?;
            delay_pending = None;
        }
        let target_exited = if let Some(process) = &process {
            process.try_wait()?
        } else if let Some(pid) = pid {
            !libprof::process_alive(pid)
        } else {
            true
        };
        if target_exited {
            break;
        }
        if interrupt.is_interrupted() || duration.is_some_and(|limit| started.elapsed() >= limit) {
            if let Some(process) = &process {
                terminate_child(process);
            }
            break;
        }
        if let Some(channel) = control_channel.as_mut() {
            let mut wait = Duration::from_millis(20);
            if let Some(delay) = delay_pending {
                wait = wait.min(delay.saturating_sub(started.elapsed()));
            }
            let mut stopped = false;
            while let Some(cmd) = channel.poll_command(wait)? {
                wait = Duration::ZERO;
                match cmd {
                    libprof::ControlCommand::Enable => {
                        delay_pending = None;
                        driver.enable()?;
                        channel.ack()?;
                    }
                    libprof::ControlCommand::Disable => {
                        delay_pending = None;
                        driver.disable()?;
                        channel.ack()?;
                    }
                    libprof::ControlCommand::Stop => {
                        let _ = driver.disable();
                        let _ = channel.ack();
                        if let Some(process) = &process {
                            terminate_child(process);
                        }
                        stopped = true;
                        break;
                    }
                    libprof::ControlCommand::Ping => {
                        channel.ack()?;
                    }
                    libprof::ControlCommand::Unknown(other) => {
                        eprintln!("Warning: ignoring unknown control command '{other}'");
                    }
                }
            }
            if stopped {
                break;
            }
        } else {
            let mut sleep_for = Duration::from_millis(if process.is_some() { 20 } else { 50 });
            if let Some(delay) = delay_pending {
                sleep_for = sleep_for.min(delay.saturating_sub(started.elapsed()));
            }
            if !sleep_for.is_zero() {
                std::thread::sleep(sleep_for);
            }
        }
    }
    driver.stop()?;
    let elapsed = started.elapsed();

    let result = driver.counters()?;
    let cpu_times = process.as_ref().and_then(|p| p.finish_and_cpu_times());

    if let (Some(level), Some(scenario)) = (topdown_level, &topdown_scenario) {
        render_topdown(scenario, level, &result, elapsed, cpu_times);
        return Ok(());
    }

    let selected_pmu: Vec<Counter> = counters
        .iter()
        .filter(|counter| !counter.is_software())
        .cloned()
        .collect();
    let selected_software: Vec<Counter> = counters
        .iter()
        .filter(|counter| counter.is_software())
        .cloned()
        .collect();

    eprintln!(
        "\nPerformance counter stats for '{}' (user-space counters :u; kernel excluded):\n",
        pid.map_or_else(|| command.join(" "), |pid| format!("pid {pid}"))
    );

    let cores = result.cores();

    if cores.is_empty() {
        // Homogeneous system: a single table with everything, as before.
        let table = render_table(&counters, &metrics, |c| result.get(c.clone()));
        eprintln!("{table}");
    } else {
        // Heterogeneous system: one table per core cluster, then a faithful
        // total summed across all clusters.
        for core in &cores {
            let core_metrics = applicable_metrics(&metrics, &selected_pmu);
            let table = render_table(&selected_pmu, &core_metrics, |c| {
                result.get_for(&Some(core.clone()), c.clone())
            });
            eprintln!("{} (cpus {})\n{table}\n", core.name, core.cpus);
        }

        let all = [selected_pmu, selected_software].concat();
        let table = render_table(&all, &metrics, |c| result.get(c.clone()));
        eprintln!("Total \u{2014} all cores (faithful sum)\n{table}");
    }

    render_timing(elapsed, cpu_times);

    Ok(())
}

fn terminate_child(process: &Process) {
    unsafe { libc::kill(process.pid(), libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if process.try_wait().unwrap_or(true) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe { libc::kill(process.pid(), libc::SIGKILL) };
    let _ = process.wait();
}

fn render_timing(elapsed: Duration, cpu_times: Option<(Duration, Duration)>) {
    eprintln!();
    eprintln!(
        "  {:>12.6} seconds time elapsed (wall)",
        elapsed.as_secs_f64()
    );
    if let Some((user, sys)) = cpu_times {
        eprintln!("  {:>12.6} seconds user", user.as_secs_f64());
        eprintln!("  {:>12.6} seconds sys", sys.as_secs_f64());
    }
}

fn render_topdown(
    scenario: &pmu_data::TmaScenario,
    level: u8,
    result: &libprof::CounterResult,
    elapsed: Duration,
    cpu_times: Option<(Duration, Duration)>,
) {
    let constants = scenario
        .constants
        .iter()
        .map(|constant| (constant.name.clone(), constant.value as f64))
        .collect::<HashMap<_, _>>();
    let mut evaluated = HashMap::<String, f64>::new();
    let mut rows = evaluate_scenario(scenario, result, &mut evaluated, &constants, level);
    rows.sort_by(|(left, _), (right, _)| {
        let (left, right) = (
            tree_sort_key(&left.name, &evaluated),
            tree_sort_key(&right.name, &evaluated),
        );
        left.iter()
            .zip(right.iter())
            .find_map(|(left, right)| {
                let ordering = left.total_cmp(right);
                (ordering != std::cmp::Ordering::Equal).then_some(ordering)
            })
            .unwrap_or_else(|| left.len().cmp(&right.len()))
    });

    eprintln!(
        "Top-down analysis ({}, user-space :u; kernel excluded)",
        scenario.name
    );

    let group_ids = result.group_ids();
    if !group_ids.is_empty() {
        let scalings: Vec<f64> = group_ids
            .iter()
            .filter_map(|&gid| {
                result
                    .group_entries(gid)
                    .first()
                    .map(|entry| entry.value.scaling)
            })
            .collect();
        if !scalings.is_empty() {
            let min_scale = scalings.iter().copied().fold(f64::INFINITY, f64::min);
            let max_scale = scalings.iter().copied().fold(0.0_f64, f64::max);
            let avg_running_pct = scalings
                .iter()
                .map(|s| if *s > 0.0 { 100.0 / *s } else { 0.0 })
                .sum::<f64>()
                / scalings.len() as f64;
            if max_scale <= 1.01 {
                eprintln!(
                    "Counters: {} co-scheduled group(s), no multiplexing (100.0% time running)",
                    group_ids.len()
                );
            } else {
                eprintln!(
                    "Counters: {} co-scheduled group(s), multiplexed {:.2}x..{:.2}x ({:.1}% avg time running)",
                    group_ids.len(),
                    min_scale,
                    max_scale,
                    avg_running_pct
                );
            }
        }
    }

    // Mark only the dominant Level-1 category (and its dominant child path).
    let dominant_l1 = evaluated
        .iter()
        .filter(|(name, value)| metric_depth(name) == 1 && value.is_finite())
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(name, _)| name.clone());

    for (metric, value) in &rows {
        let is_dominant = dominant_l1.as_deref() == Some(metric.name.as_str());
        let marker = if is_dominant { "*" } else { " " };
        let indent = "  ".repeat(metric_depth(&metric.name).saturating_sub(1) as usize);
        eprintln!(
            "{marker} {indent}{:<28} {:>6.2}%  {}",
            metric
                .name
                .rsplit('.')
                .next()
                .unwrap_or(&metric.name)
                .replace('_', " "),
            value * 100.0,
            metric.desc
        );
    }
    eprintln!("* dominant Level-1 category");

    let l1_metrics: Vec<(&str, Option<f64>)> = scenario
        .metrics
        .iter()
        .filter(|m| metric_depth(&m.name) == 1 && m.cpus.is_none())
        .map(|m| (m.name.as_str(), evaluated.get(&m.name).copied()))
        .collect();
    if !l1_metrics.is_empty() {
        let l1_sum: f64 = l1_metrics.iter().filter_map(|(_, v)| *v).sum();
        let residual = 1.0 - l1_sum;
        eprintln!(
            "L1 sum: {:.2}% (residual: {:+.2}%)",
            l1_sum * 100.0,
            residual * 100.0
        );
        let zeroed_category = l1_metrics
            .iter()
            .any(|(name, v)| *name != "smt_contention" && v.is_none_or(|x| x == 0.0));
        if !(0.90..=1.10).contains(&l1_sum) {
            eprintln!(
                "WARNING: L1 top-down sum is {:.2}% (expected 90%-110%, residual {:+.2}%); \
                 multiplexing or missing counters may have distorted the breakdown",
                l1_sum * 100.0,
                residual * 100.0
            );
        } else if zeroed_category && residual.abs() > 0.10 {
            eprintln!(
                "WARNING: an L1 category is zero/missing while residual is {:+.2}%",
                residual * 100.0
            );
        }
    }

    render_timing(elapsed, cpu_times);
}

fn metric_depth(name: &str) -> u8 {
    name.matches('.').count() as u8 + 1
}

/// Ranking key that keeps a top-down tree readable: the value of every
/// ancestor in turn, negated. Sorting by it lexicographically puts each metric
/// directly under its parent and ranks siblings by size, so a whole subtree
/// stays together instead of being scattered by a flat sort on value.
fn tree_sort_key(name: &str, values: &HashMap<String, f64>) -> Vec<f64> {
    let mut key = Vec::new();
    let mut path = String::new();
    for part in name.split('.') {
        if !path.is_empty() {
            path.push('.');
        }
        path.push_str(part);
        key.push(-values.get(&path).copied().unwrap_or(0.0));
    }
    key
}

/// Evaluate every metric in declaration order, reading each formula's counters
/// from a single co-scheduled group when grouped reads are present so
/// numerator and denominator share one `time_running` domain. Previously
/// evaluated metric values are fed forward so child formulas can reference
/// their parent by name.
fn evaluate_scenario<'a>(
    scenario: &'a pmu_data::TmaScenario,
    result: &libprof::CounterResult,
    evaluated: &mut HashMap<String, f64>,
    constants: &HashMap<String, f64>,
    level: u8,
) -> Vec<(&'a pmu_data::TmaMetric, f64)> {
    let fallback_events: HashMap<String, f64> = scenario
        .events
        .iter()
        .filter_map(|name| {
            result
                .get(libprof::tma_counter(name))
                .map(|value| (name.clone(), value.value as f64))
        })
        .collect();
    let group_ids = result.group_ids();

    let mut rows = Vec::new();
    for metric in &scenario.metrics {
        let mut scope = evaluated.clone();
        let group_events = select_group_values(scenario, metric, result, &group_ids);
        if let Some(events) = group_events {
            scope.extend(events);
        } else {
            scope.extend(fallback_events.clone());
        }
        let Ok(value) = eval_tma(&metric.formula, &scope, constants) else {
            continue;
        };
        if !value.is_finite() {
            continue;
        }
        evaluated.insert(metric.name.clone(), value);
        if metric_depth(&metric.name) <= level {
            rows.push((metric, value));
        }
    }
    rows
}

/// Find a co-scheduled group in `result` containing all hardware events named
/// by `metric`'s scenario group, so all raw counters in its formula come from
/// one `time_running` domain.
fn select_group_values(
    scenario: &pmu_data::TmaScenario,
    metric: &pmu_data::TmaMetric,
    result: &libprof::CounterResult,
    group_ids: &[usize],
) -> Option<HashMap<String, f64>> {
    if group_ids.is_empty() {
        return None;
    }
    let required: Vec<String> = metric
        .group
        .as_ref()
        .and_then(|group_name| scenario.groups.iter().find(|g| &g.name == group_name))
        .map(|g| g.events.clone())
        .unwrap_or_default();
    if required.is_empty() {
        return None;
    }

    for &gid in group_ids {
        let entries = result.group_entries(gid);
        let has_all = required.iter().all(|event_name| {
            let counter = libprof::tma_counter(event_name);
            entries.iter().any(|entry| entry.counter == counter)
        });
        if has_all {
            let mut values = HashMap::new();
            for entry in entries {
                let name = match &entry.counter {
                    Counter::Cycles => "cycles",
                    Counter::Instructions => "instructions",
                    Counter::StalledCyclesFrontend => "stalled_cycles_frontend",
                    Counter::StalledCyclesBackend => "stalled_cycles_backend",
                    Counter::Custom(name) => name.as_str(),
                    other => other.name(),
                };
                values.insert(name.to_owned(), entry.value.value as f64);
            }
            return Some(values);
        }
    }
    None
}

fn eval_tma(
    formula: &str,
    values: &HashMap<String, f64>,
    constants: &HashMap<String, f64>,
) -> Result<f64> {
    fn eval(
        expr: &pmu_data::arith_parser::Expr,
        values: &HashMap<String, f64>,
        constants: &HashMap<String, f64>,
    ) -> Result<f64> {
        use pmu_data::arith_parser::{BinOp, Expr};
        match expr {
            Expr::Variable(name) => values
                .get(name)
                .copied()
                .ok_or_else(|| anyhow!("missing event {name}")),
            Expr::Constant(name) => constants
                .get(name)
                .copied()
                .ok_or_else(|| anyhow!("missing constant {name}")),
            Expr::Num(value) => Ok(*value),
            Expr::Binary { op, lhs, rhs } => {
                let (left, right) = (eval(lhs, values, constants)?, eval(rhs, values, constants)?);
                Ok(match op {
                    BinOp::Add => left + right,
                    BinOp::Sub => left - right,
                    BinOp::Mul => left * right,
                    BinOp::Div => left / right,
                    BinOp::Eq => (left == right) as u8 as f64,
                    BinOp::Lt => (left < right) as u8 as f64,
                    BinOp::Le => (left <= right) as u8 as f64,
                    BinOp::Gt => (left > right) as u8 as f64,
                    BinOp::Ge => (left >= right) as u8 as f64,
                })
            }
            Expr::Call { name, args } => {
                let args = args
                    .iter()
                    .map(|arg| eval(arg, values, constants))
                    .collect::<Result<Vec<_>>>()?;
                match name.to_ascii_lowercase().as_str() {
                    "min" if args.len() == 2 => Ok(args[0].min(args[1])),
                    "max" if args.len() == 2 => Ok(args[0].max(args[1])),
                    "abs" if args.len() == 1 => Ok(args[0].abs()),
                    "if" if args.len() == 3 => Ok(if args[0] != 0.0 { args[1] } else { args[2] }),
                    _ => Err(anyhow!("unsupported TMA function {name}")),
                }
            }
        }
    }
    eval(
        &pmu_data::arith_parser::try_parse_expr(formula).map_err(|error| anyhow!(error))?,
        values,
        constants,
    )
}

/// Render one counter table for a given scope. `get` returns the counter value
/// within that scope (a single core, or the aggregate total).
fn render_table(
    counters: &[Counter],
    metrics: &[Metric],
    get: impl Fn(&Counter) -> Option<CounterValue>,
) -> Table {
    let cycles = get(&Counter::Cycles).map(|v| v.value);
    let instructions = get(&Counter::Instructions).map(|v| v.value);

    let mut table = Table::new();
    table.set_header(vec!["Counter", "Value", "Info", "Scaling", "Description"]);

    for cntr in counters {
        let Some(value) = get(cntr) else {
            continue;
        };

        let info = info_cell(cntr, &value, cycles, instructions);

        let display_name = if cntr.is_software() {
            cntr.name().to_owned()
        } else {
            format!("{}:u", cntr.name())
        };

        table.add_row(vec![
            Cell::new(display_name),
            Cell::new(value.value.to_formatted_string(&Locale::en))
                .set_alignment(CellAlignment::Right),
            info,
            Cell::new(format!("{:.2}", value.scaling)).set_alignment(CellAlignment::Right),
            Cell::new(cntr.description()),
        ]);
    }

    let values: HashMap<String, f64> = counters
        .iter()
        .filter_map(|counter| {
            get(counter).map(|value| (counter.name().to_owned(), value.value as f64))
        })
        .collect();
    for metric in metrics {
        let Ok(value) = metric.expression.evaluate(&values) else {
            continue;
        };
        let rendered = metric.unit.as_deref().map_or_else(
            || format!("{value:.3}"),
            |unit| format!("{value:.3} {unit}"),
        );
        table.add_row(vec![
            Cell::new(&metric.name),
            Cell::new(rendered).set_alignment(CellAlignment::Right),
            Cell::new("derived"),
            Cell::new("-"),
            Cell::new(&metric.desc),
        ]);
    }

    table
}

fn requested_counters_and_metrics(
    names: &[String],
    supported: &[Counter],
    host_metrics: &[Metric],
) -> Result<(Vec<Counter>, Vec<Metric>)> {
    let mut counters = Vec::new();
    let mut metrics = Vec::new();
    for name in names {
        if let Some(counter) = find_counter(supported, name) {
            push_counter(&mut counters, counter.clone());
            continue;
        }
        let Some(metric) = host_metrics
            .iter()
            .find(|metric| metric.name.eq_ignore_ascii_case(name))
        else {
            return Err(anyhow!(
                "unknown event or metric '{name}'; run `mperf list` to see supported names"
            ));
        };
        for event_name in metric.expression.event_names().map_err(|error| {
            anyhow!(
                "metric '{}' has an invalid expression: {error}",
                metric.name
            )
        })? {
            let counter = find_counter(supported, &event_name).ok_or_else(|| {
                anyhow!(
                    "metric '{}' requires unavailable event '{event_name}'",
                    metric.name
                )
            })?;
            push_counter(&mut counters, counter.clone());
        }
        metrics.push(metric.clone());
    }
    Ok((counters, metrics))
}

fn applicable_metrics(metrics: &[Metric], counters: &[Counter]) -> Vec<Metric> {
    metrics
        .iter()
        .filter(|metric| {
            metric.expression.event_names().is_ok_and(|names| {
                names
                    .iter()
                    .all(|name| find_counter(counters, name).is_some())
            })
        })
        .cloned()
        .collect()
}

fn find_counter<'a>(counters: &'a [Counter], name: &str) -> Option<&'a Counter> {
    if let Some(counter) = counters
        .iter()
        .find(|counter| counter.name().eq_ignore_ascii_case(name))
    {
        return Some(counter);
    }
    if name.contains('-') {
        let normalized = name.replace('-', "_");
        return counters
            .iter()
            .find(|counter| counter.name().eq_ignore_ascii_case(&normalized));
    }
    None
}

fn push_counter(counters: &mut Vec<Counter>, counter: Counter) {
    if find_counter(counters, counter.name()).is_none() {
        counters.push(counter);
    }
}

/// Compute the derived "Info" cell (IPC, MPKI, stall %) for a counter, relative
/// to the cycles/instructions of the same scope.
fn info_cell(
    cntr: &Counter,
    value: &CounterValue,
    cycles: Option<u64>,
    instructions: Option<u64>,
) -> Cell {
    match cntr {
        Counter::Instructions | Counter::BranchInstructions => {
            let Some(cycles) = cycles.filter(|c| *c > 0) else {
                return Cell::new("");
            };
            let ipc = value.value as f64 / cycles as f64;
            let mut cell = Cell::new(format!("{:.2} inst/cycle", ipc));

            if *cntr == Counter::Instructions {
                if ipc < 0.6 {
                    cell = cell.fg(Color::Red);
                } else if ipc < 1.5 {
                    cell = cell.fg(Color::Yellow);
                }
            }

            cell
        }
        Counter::BranchMisses | Counter::LLCMisses => {
            let Some(instructions) = instructions.filter(|i| *i > 0) else {
                return Cell::new("");
            };
            Cell::new(format!(
                "{:.2} MPKI",
                value.value as f64 / instructions as f64 * 1000_f64
            ))
        }
        Counter::StalledCyclesFrontend | Counter::StalledCyclesBackend => {
            let Some(cycles) = cycles.filter(|c| *c > 0) else {
                return Cell::new("");
            };
            let percentage = value.value as f64 / cycles as f64 * 100_f64;
            let mut cell = Cell::new(format!("{:.2}%", percentage));

            if percentage > 20_f64 {
                cell = cell.fg(Color::Red);
            } else if percentage > 10_f64 {
                cell = cell.fg(Color::Yellow);
            }

            cell
        }
        _ => Cell::new(""),
    }
}
