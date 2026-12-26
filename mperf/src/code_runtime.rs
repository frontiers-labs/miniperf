//! Translate runtime IPs once, without joining the many-to-many line index into sample counts.
use anyhow::Result;
use std::{collections::HashMap, path::PathBuf};
use store::{Columns, Session};

pub(crate) fn runtime(tables: &Session, modules: &[(u64, PathBuf)]) -> Result<()> {
    let paths: HashMap<_, _> = modules.iter().map(|(id, p)| (*id, p)).collect();
    let (mut pids, mut ids, mut starts, mut ends, mut objects) =
        (vec![], vec![], vec![], vec![], vec![]);
    if tables.has_table("modules") {
        let mut stmt=tables.connection().prepare("SELECT DISTINCT pid,module_id,address,size,\"offset\" FROM modules JOIN code_paths ON path=original_path WHERE address>=0 AND size>0 AND \"offset\">=0")?;
        let mut rows = stmt.query([])?;
        let mut offsets = HashMap::new();
        while let Some(row) = rows.next()? {
            let id: u64 = row.get(1)?;
            let start: u64 = row.get(2)?;
            let size: u64 = row.get(3)?;
            let offset: u64 = row.get(4)?;
            let Some(path) = paths.get(&id) else { continue };
            let object = *offsets.entry((id, offset)).or_insert_with(|| {
                symbolize::mapping_object_address(path, offset).unwrap_or(offset)
            });
            pids.push(row.get(0)?);
            ids.push(id);
            starts.push(start);
            ends.push(start.saturating_add(size));
            objects.push(object);
        }
    }
    let mut cols = Columns::default();
    for (name, data) in [
        ("pid", pids),
        ("module_id", ids),
        ("start_address", starts),
        ("end_address", ends),
        ("object_address", objects),
    ] {
        cols.u64(name, data)
    }
    tables.write("code_mappings", cols.finish()?)?;
    let names = tables.columns("pmu_counters");
    let metric = |name: &str| {
        if names.iter().any(|n| n == name) {
            format!("coalesce(p.{name},0)")
        } else {
            "0".into()
        }
    };
    let sql = if names.is_empty() {
        "SELECT 0::UBIGINT pid,0::UBIGINT tid,0::BIGINT AS timestamp,0::UBIGINT runtime_address,0::UBIGINT module_id,0::UBIGINT object_address,0::BIGINT llc_misses,0::BIGINT cycles,0::BIGINT instructions WHERE false".to_string()
    } else {
        format!("WITH attribution AS (
 SELECT DISTINCT p.process_id,p.ip,m.module_id,m.object_address+(p.ip-m.start_address) AS addr
 FROM (SELECT DISTINCT process_id,ip FROM pmu_counters) p
 JOIN code_mappings m ON m.pid=p.process_id AND p.ip>=m.start_address AND p.ip<m.end_address
 ), unambiguous AS (
 SELECT * FROM attribution QUALIFY count(*) OVER (PARTITION BY process_id,ip)=1)
 SELECT p.process_id AS pid,p.thread_id AS tid,p.timestamp,p.ip AS runtime_address,a.module_id,a.addr AS object_address,
 {} AS llc_misses, {} AS cycles, {} AS instructions
 FROM pmu_counters p JOIN unambiguous a USING(process_id,ip)",metric("pmu_llc_misses"),metric("pmu_cycles"),metric("pmu_instructions"))
    };
    tables.write_query("code_events", &sql)?;
    tables.write_query("code_samples","SELECT module_id,object_address,pid,count(*)::UBIGINT AS samples,sum(llc_misses)::UBIGINT AS llc_misses,sum(cycles)::UBIGINT AS cycles,sum(instructions)::UBIGINT AS instructions FROM code_events GROUP BY ALL")
}
