use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use mperf_data::{MemDataSource, MemLevel, MemSnoop};
use store::arrow::array::{Array, BinaryArray, Int64Array, ListArray, UInt32Array, UInt64Array};
use store::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

use super::samples::{RawSample, ResolvedIp, merge_lbr_stack, resolve_folded_stack};
use crate::utils;
use store::{Columns, Session as Tables};

const BATCH_ROWS: usize = 8192;

/// Allocation live ranges plus the frames of each site that produced them.
type AllocationMap = (Vec<Allocation>, HashMap<u64, Vec<u64>>);

/// A live heap allocation: an address range over a time window, attributed to
/// the call stack that requested it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Allocation {
    pub pid: u32,
    pub start: u64,
    pub end: u64,
    pub from_ns: i64,
    pub to_ns: i64,
    pub site: u64,
}

/// Match samples against process-local, half-open address and ownership ranges.
/// A time sweep keeps only live generations in the address map, so repeated
/// reuse of one address does not require scanning every historical allocation.
pub(crate) fn join_allocations(
    allocations: &[Allocation],
    probes: &[(u32, u64, i64)],
) -> Vec<Option<usize>> {
    let mut introductions = (0..allocations.len()).collect::<Vec<_>>();
    introductions.sort_unstable_by_key(|index| allocations[*index].from_ns);
    let mut probes_by_time = (0..probes.len()).collect::<Vec<_>>();
    probes_by_time.sort_unstable_by_key(|index| probes[*index].2);
    let mut live = BTreeMap::new();
    let mut endings = BinaryHeap::<Reverse<(i64, usize)>>::new();
    let mut matches = vec![None; probes.len()];
    let mut next = 0;
    for probe in probes_by_time {
        let (pid, address, time) = probes[probe];
        while next < introductions.len() && allocations[introductions[next]].from_ns <= time {
            let index = introductions[next];
            let allocation = &allocations[index];
            live.insert((allocation.pid, allocation.start), index);
            endings.push(Reverse((allocation.to_ns, index)));
            next += 1;
        }
        while endings.peek().is_some_and(|Reverse((end, _))| *end <= time) {
            let Reverse((_, index)) = endings.pop().unwrap();
            let allocation = &allocations[index];
            let key = (allocation.pid, allocation.start);
            if live.get(&key) == Some(&index) {
                live.remove(&key);
            }
        }
        matches[probe] = live
            .range(..=(pid, address))
            .next_back()
            .and_then(|(_, index)| {
                let allocation = &allocations[*index];
                (allocation.pid == pid
                    && allocation.start <= address
                    && address < allocation.end
                    && time < allocation.to_ns)
                    .then_some(*index)
            });
    }
    matches
}

/// One symbolized precise memory sample.
struct Sample {
    timestamp: i64,
    pid: u32,
    tid: u32,
    cpu: u32,
    ip: u64,
    data_addr: u64,
    latency: u64,
    source: MemDataSource,
}

/// Materialize `mem_samples` plus the derived `alloc_site_memory` and
/// `cacheline_contention` tables. A no-op unless the recording ran at the
/// precise-memory rung.
pub(crate) fn process(tables: &Tables, res_dir: &Path) -> Result<()> {
    let segments = raw_segments(res_dir)?;
    if segments.is_empty() {
        return Ok(());
    }

    let modules = if tables.has_table("modules") {
        utils::load_modules(tables.connection())?
    } else {
        Vec::new()
    };
    let resolver = utils::resolve_proc_maps(&modules);
    let mut unwinder = libprof::PostHocUnwinder::new(&utils::proc_addrs(&modules));
    let mut resolved_ips = HashMap::<(u32, u64), ResolvedIp>::new();

    let mut samples = Vec::new();
    let mut call_stacks = Vec::new();
    let mut stack_ids = Vec::new();
    for path in &segments {
        let file = std::fs::File::open(path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        let reader = ParquetRecordBatchReaderBuilder::try_new(file)
            .with_context(|| format!("failed to read {}", path.display()))?
            .with_batch_size(BATCH_ROWS)
            .build()?;
        for batch in reader {
            let batch = batch?;
            let timestamp = column::<Int64Array>(&batch, "timestamp")?;
            let pid = column::<UInt32Array>(&batch, "pid")?;
            let tid = column::<UInt32Array>(&batch, "tid")?;
            let cpu = column::<UInt32Array>(&batch, "cpu")?;
            let ip = column::<UInt64Array>(&batch, "ip")?;
            let data_addr = column::<UInt64Array>(&batch, "data_addr")?;
            let latency = column::<UInt64Array>(&batch, "latency")?;
            let data_src = column::<UInt64Array>(&batch, "data_src")?;
            let callchain = column::<ListArray>(&batch, "callchain")?;
            let lbr_callchain = column::<ListArray>(&batch, "lbr_callchain")?;
            let regs_mask = column::<UInt64Array>(&batch, "regs_mask")?;
            let regs = column::<ListArray>(&batch, "regs")?;
            let user_stack = column::<BinaryArray>(&batch, "user_stack")?;

            for index in 0..batch.num_rows() {
                let chain = list_values(callchain, index)?;
                let lbr_chain = list_values(lbr_callchain, index)?;
                let registers = list_values(regs, index)?;
                let raw = RawSample {
                    timestamp: timestamp.value(index),
                    pid: pid.value(index),
                    tid: tid.value(index),
                    cpu: cpu.value(index),
                    group_id: 0,
                    event_id: 0,
                    value: 0,
                    time_enabled: 0,
                    time_running: 0,
                    ip: ip.value(index),
                    callchain: &chain,
                    lbr_callchain: &lbr_chain,
                    regs_mask: regs_mask.value(index),
                    regs: &registers,
                    user_stack: user_stack.value(index),
                };
                let frames = unwinder.resolve(&raw.stack());
                let frames = merge_lbr_stack(frames.into_iter().collect(), &lbr_chain);
                stack_ids.push(store::stack_hash(&frames));
                call_stacks.push(resolve_folded_stack(
                    &resolver,
                    &mut resolved_ips,
                    raw.pid,
                    &frames,
                ));
                samples.push(Sample {
                    timestamp: raw.timestamp,
                    pid: raw.pid,
                    tid: raw.tid,
                    cpu: raw.cpu,
                    ip: raw.ip,
                    data_addr: data_addr.value(index),
                    latency: latency.value(index),
                    source: MemDataSource::from_perf(data_src.value(index)),
                });
            }
        }
    }

    write_mem_samples(tables, &samples, stack_ids, call_stacks)?;
    write_mem_samples_summary(tables)?;
    write_alloc_site_memory(tables, res_dir, &samples, &resolver, &mut resolved_ips)?;
    write_cacheline_contention(tables)?;

    tables
        .connection()
        .execute_batch("DROP VIEW IF EXISTS mem_samples_raw;")?;
    for path in segments {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

fn write_mem_samples(
    tables: &Tables,
    samples: &[Sample],
    stack_ids: Vec<u64>,
    call_stacks: Vec<String>,
) -> Result<()> {
    let mut columns = Columns::default();
    columns.i64("timestamp", samples.iter().map(|s| s.timestamp).collect());
    columns.i64("pid", samples.iter().map(|s| s.pid as i64).collect());
    columns.i64("tid", samples.iter().map(|s| s.tid as i64).collect());
    columns.i64("cpu", samples.iter().map(|s| s.cpu as i64).collect());
    columns.u64("ip", samples.iter().map(|s| s.ip).collect());
    columns.u64("stack_id", stack_ids);
    columns.text("call_stack", call_stacks);
    columns.u64("data_addr", samples.iter().map(|s| s.data_addr).collect());
    columns.u64(
        "cache_line",
        samples.iter().map(|s| s.data_addr >> 6).collect(),
    );
    // Emit NULL when hardware did not measure access latency (e.g., AMD IBS L1
    // hits or stores without load-latency tracking) so `0` never distorts means
    // or percentiles.
    columns.i64_opt(
        "latency_cycles",
        samples
            .iter()
            .map(|s| (s.latency > 0).then_some(s.latency as i64))
            .collect(),
    );
    columns.text(
        "op",
        samples
            .iter()
            .map(|s| s.source.op.as_str().to_owned())
            .collect(),
    );
    columns.text(
        "level",
        samples
            .iter()
            .map(|s| s.source.level.as_str().to_owned())
            .collect(),
    );
    columns.text(
        "hit_miss",
        samples
            .iter()
            .map(|s| match s.source.hit {
                Some(true) => "hit".to_owned(),
                Some(false) => "miss".to_owned(),
                None => "unknown".to_owned(),
            })
            .collect(),
    );
    columns.text(
        "snoop",
        samples
            .iter()
            .map(|s| s.source.snoop.as_str().to_owned())
            .collect(),
    );
    columns.text(
        "tlb",
        samples
            .iter()
            .map(|s| s.source.tlb.as_str().to_owned())
            .collect(),
    );
    columns.i64(
        "remote",
        samples.iter().map(|s| s.source.remote as i64).collect(),
    );
    columns.i64(
        "locked",
        samples.iter().map(|s| s.source.locked as i64).collect(),
    );
    tables.write("mem_samples", columns.finish()?)
}

/// Per allocation-site memory behaviour: the flagship join of precise samples
/// against the libc shim's live allocation ranges.
fn write_alloc_site_memory(
    tables: &Tables,
    res_dir: &Path,
    samples: &[Sample],
    resolver: &symbolize::Resolver,
    resolved_ips: &mut HashMap<(u32, u64), ResolvedIp>,
) -> Result<()> {
    let (allocations, sites) = load_allocations(tables, res_dir)?;
    let probes: Vec<(u32, u64, i64)> = samples
        .iter()
        .map(|sample| (sample.pid, sample.data_addr, sample.timestamp))
        .collect();
    let matches = join_allocations(&allocations, &probes);

    #[derive(Default)]
    struct SiteStats {
        allocations: i64,
        allocated_bytes: i64,
        samples: i64,
        misses: i64,
        hitm: i64,
        levels: HashMap<&'static str, i64>,
        latencies: Vec<u64>,
    }

    let mut stats = HashMap::<(u32, u64), SiteStats>::new();
    for allocation in &allocations {
        let entry = stats.entry((allocation.pid, allocation.site)).or_default();
        entry.allocations += 1;
        entry.allocated_bytes += allocation.end.saturating_sub(allocation.start) as i64;
    }
    for (sample, matched) in samples.iter().zip(&matches) {
        let Some(allocation) = matched.map(|index| &allocations[index]) else {
            continue;
        };
        let entry = stats.entry((allocation.pid, allocation.site)).or_default();
        entry.samples += 1;
        entry.misses += i64::from(sample.source.hit == Some(false));
        entry.hitm += i64::from(sample.source.snoop == MemSnoop::Hitm);
        *entry
            .levels
            .entry(sample.source.level.as_str())
            .or_default() += 1;
        if sample.latency > 0 {
            entry.latencies.push(sample.latency);
        }
    }

    let mut rows: Vec<((u32, u64), SiteStats)> = stats.into_iter().collect();
    rows.sort_unstable_by_key(|(site, entry)| {
        (Reverse(entry.latencies.iter().sum::<u64>()), *site)
    });

    let level_count = |entry: &SiteStats, level: MemLevel| {
        entry
            .levels
            .get(level.as_str())
            .copied()
            .unwrap_or_default()
    };
    let mut columns = Columns::default();
    columns.u64("pid", rows.iter().map(|(site, _)| site.0 as u64).collect());
    columns.text(
        "alloc_site",
        rows.iter()
            .map(|(site, _)| {
                if site.1 == 0 {
                    "[unattributed (stack not sampled)]".to_owned()
                } else {
                    sites
                        .get(&site.1)
                        .map(|frames| resolve_folded_stack(resolver, resolved_ips, site.0, frames))
                        .unwrap_or_else(|| "[unknown]".to_owned())
                }
            })
            .collect(),
    );
    columns.u64(
        "alloc_stack_id",
        rows.iter().map(|(site, _)| site.1).collect(),
    );
    columns.i64(
        "allocation_count",
        rows.iter().map(|(_, e)| e.allocations).collect(),
    );
    columns.i64(
        "allocated_bytes",
        rows.iter().map(|(_, e)| e.allocated_bytes).collect(),
    );
    columns.i64(
        "sample_count",
        rows.iter().map(|(_, e)| e.samples).collect(),
    );
    columns.i64("miss_count", rows.iter().map(|(_, e)| e.misses).collect());
    columns.i64("hitm_count", rows.iter().map(|(_, e)| e.hitm).collect());
    for level in [MemLevel::L1, MemLevel::L2, MemLevel::L3, MemLevel::Ram] {
        columns.i64(
            &format!("{}_count", level.as_str()),
            rows.iter().map(|(_, e)| level_count(e, level)).collect(),
        );
    }
    columns.f64_opt(
        "avg_latency_cycles",
        rows.iter().map(|(_, e)| mean(&e.latencies)).collect(),
    );
    columns.i64_opt(
        "p50_latency_cycles",
        rows.iter()
            .map(|(_, e)| percentile(&e.latencies, 0.50).map(|value| value as i64))
            .collect(),
    );
    columns.i64_opt(
        "p95_latency_cycles",
        rows.iter()
            .map(|(_, e)| percentile(&e.latencies, 0.95).map(|value| value as i64))
            .collect(),
    );
    tables.write("alloc_site_memory", columns.finish()?)
}

/// Aggregated memory-access latency summary by `(op, level, hit_miss)`, using
/// only non-NULL measured latencies for average and percentile columns.
fn write_mem_samples_summary(tables: &Tables) -> Result<()> {
    tables.write_query(
        "mem_samples_summary",
        "SELECT op, level, hit_miss,
                COUNT(*)::BIGINT AS sample_count,
                COUNT(latency_cycles)::BIGINT AS measured_latency_count,
                AVG(latency_cycles) AS avg_latency_cycles,
                CAST(QUANTILE_DISC(latency_cycles, 0.50) AS BIGINT) AS p50_latency_cycles,
                CAST(QUANTILE_DISC(latency_cycles, 0.95) AS BIGINT) AS p95_latency_cycles,
                MAX(latency_cycles)::BIGINT AS max_latency_cycles
         FROM mem_samples
         GROUP BY op, level, hit_miss
         ORDER BY sample_count DESC, op, level, hit_miss",
    )
}

fn mean(values: &[u64]) -> Option<f64> {
    (!values.is_empty()).then(|| values.iter().sum::<u64>() as f64 / values.len() as f64)
}

fn percentile(values: &[u64], fraction: f64) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let index = ((sorted.len() as f64 * fraction).ceil() as usize).clamp(1, sorted.len()) - 1;
    Some(sorted[index])
}

/// Cache lines touched by more than one thread, ordered by how strongly they
/// look like false sharing.
fn write_cacheline_contention(tables: &Tables) -> Result<()> {
    tables.write_query(
        "cacheline_contention",
        "SELECT cache_line,
                COUNT(*)::BIGINT AS sample_count,
                COUNT(DISTINCT tid)::BIGINT AS distinct_threads,
                COUNT(DISTINCT cpu)::BIGINT AS distinct_cpus,
                SUM(CASE WHEN snoop = 'hitm' THEN 1 ELSE 0 END)::BIGINT AS hitm_count,
                AVG(latency_cycles) AS avg_latency_cycles,
                CAST(QUANTILE_DISC(latency_cycles, 0.50) AS BIGINT) AS p50_latency_cycles,
                CAST(QUANTILE_DISC(latency_cycles, 0.95) AS BIGINT) AS p95_latency_cycles,
                MAX(latency_cycles)::BIGINT AS max_latency_cycles
         FROM mem_samples
         GROUP BY cache_line
         HAVING COUNT(DISTINCT tid) > 1 OR SUM(CASE WHEN snoop = 'hitm' THEN 1 ELSE 0 END) > 0
         ORDER BY hitm_count DESC, distinct_threads DESC, sample_count DESC",
    )
}

/// Prefer typed, unthrottled lifetimes. Legacy sampled trace events remain a
/// reader fallback for recordings made before allocation capture was typed.
fn load_allocations(tables: &Tables, res_dir: &Path) -> Result<AllocationMap> {
    if tables.has_table("allocations") {
        return typed_allocations(tables);
    }
    if !tables.has_table("events") || !tables.has_table("payloads") {
        return Ok((Vec::new(), HashMap::new()));
    }
    // Stack metadata is only present when the collector captured frames; without
    // it every allocation still joins, under a single unattributed site.
    let stack_id = if tables.has_table("event_meta") {
        "COALESCE(m.value_int, 0)"
    } else {
        "0"
    };
    let stack_join = if tables.has_table("event_meta") {
        "LEFT JOIN event_meta m
           ON m.event_instance = e.instance
          AND m.key_id = (SELECT id FROM strings WHERE string = 'stack_id' LIMIT 1)"
    } else {
        ""
    };

    let connection = tables.connection();
    let mut statement = connection.prepare(&format!(
        "SELECT e.timestamp, e.flow_id, e.value, s.string, {stack_id},e.pid
         FROM events e
         JOIN payloads p ON p.event_id = e.event_id
         JOIN strings s ON s.id = p.name_id
         {stack_join}
         WHERE e.\"type\" = 2 AND s.string IN ('malloc', 'free') AND e.flow_id <> 0
         ORDER BY e.timestamp"
    ))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, u64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, u32>(5)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut open = HashMap::<(u32, u64), (i64, i64, u64)>::new();
    let mut allocations = Vec::new();
    for (timestamp, pointer, size, name, stack_id, pid) in rows {
        if name == "malloc" {
            if let Some((start, size, site)) =
                open.insert((pid, pointer), (timestamp, size, stack_id as u64))
            {
                allocations.push(Allocation {
                    pid,
                    start: pointer,
                    end: pointer.saturating_add(size.max(0) as u64),
                    from_ns: start,
                    to_ns: timestamp,
                    site,
                });
            }
        } else if let Some((start, size, site)) = open.remove(&(pid, pointer)) {
            allocations.push(Allocation {
                pid,
                start: pointer,
                end: pointer.saturating_add(size.max(0) as u64),
                from_ns: start,
                to_ns: timestamp,
                site,
            });
        }
    }
    for ((pid, pointer), (start, size, site)) in open {
        allocations.push(Allocation {
            pid,
            start: pointer,
            end: pointer.saturating_add(size.max(0) as u64),
            from_ns: start,
            to_ns: i64::MAX,
            site,
        });
    }

    Ok((allocations, collector_stacks(res_dir)?))
}

/// Call stacks captured inside the profiled process by the collector, keyed by
/// stack id. `samples` postprocessing replaces the shared `stacks` view with
/// the PMU stacks alone, so read the collector's segments straight from disk.
fn collector_stacks(res_dir: &Path) -> Result<HashMap<u64, Vec<u64>>> {
    let mut stacks = HashMap::new();
    for entry in std::fs::read_dir(res_dir)? {
        let path = entry?.path();
        let is_collector_stack = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("stacks-") && name.ends_with(".parquet"));
        if !is_collector_stack {
            continue;
        }
        let file = std::fs::File::open(&path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        let reader = ParquetRecordBatchReaderBuilder::try_new(file)
            .with_context(|| format!("failed to read {}", path.display()))?
            .with_batch_size(BATCH_ROWS)
            .build()?;
        for batch in reader {
            let batch = batch?;
            let ids = column::<UInt64Array>(&batch, "stack_id")?;
            let frames = column::<ListArray>(&batch, "frames")?;
            for index in 0..batch.num_rows() {
                stacks.insert(ids.value(index), list_values(frames, index)?);
            }
        }
    }
    Ok(stacks)
}

fn raw_segments(res_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(res_dir)? {
        let path = entry?.path();
        let is_segment = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("mem_samples_raw-") && name.ends_with(".parquet"));
        if is_segment {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn column<'a, T: 'static>(
    batch: &'a store::arrow::record_batch::RecordBatch,
    name: &str,
) -> Result<&'a T> {
    batch
        .column_by_name(name)
        .and_then(|column| column.as_any().downcast_ref::<T>())
        .with_context(|| format!("mem_samples_raw is missing column '{name}'"))
}

fn list_values(list: &ListArray, index: usize) -> Result<Vec<u64>> {
    let values = list.value(index);
    let values = values
        .as_any()
        .downcast_ref::<UInt64Array>()
        .context("expected a list of unsigned 64-bit values")?;
    Ok(values.values().to_vec())
}

fn typed_allocations(tables: &Tables) -> Result<AllocationMap> {
    // A missing ownership boundary can make address reuse ambiguous. Keep
    // observed totals available, but do not attach samples to uncertain ranges.
    if tables.scalar_f64("SELECT complete FROM allocation_summary") != Some(1.0) {
        return Ok((Vec::new(), HashMap::new()));
    }
    let mut statement = tables.connection().prepare(
        "SELECT pid,address,requested_bytes,allocated_ns,freed_ns,stack_id FROM allocations",
    )?;
    let allocations = statement
        .query_map([], |row| {
            let start = row.get::<_, u64>(1)?;
            Ok(Allocation {
                pid: row.get::<_, u64>(0)? as u32,
                start,
                end: start.saturating_add(row.get(2)?),
                from_ns: row.get::<_, u64>(3)? as i64,
                to_ns: row.get::<_, Option<i64>>(4)?.unwrap_or(i64::MAX),
                site: row.get(5)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut statement = tables
        .connection()
        .prepare("SELECT stack_id,pc FROM allocation_stack_raw ORDER BY stack_id,frame_index")?;
    let mut stacks = HashMap::<u64, Vec<u64>>::new();
    for row in statement.query_map([], |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)))? {
        let (stack, pc) = row?;
        stacks.entry(stack).or_default().push(pc);
    }
    Ok((allocations, stacks))
}
