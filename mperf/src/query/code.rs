use super::*;
use mperf_code::Code;
use store::Session;

#[derive(Debug, Default, PartialEq, clap::Args)]
pub struct CodeOptions {
    /// Recorded source file ID instead of a path.
    #[arg(long)]
    file_id: Option<u64>,
    /// Inclusive source range FIRST:LAST.
    #[arg(long)]
    lines: Option<String>,
    /// Source line for code assembly.
    #[arg(long)]
    line: Option<u64>,
    /// Module ID for code resolve or assembly.
    #[arg(long)]
    module: Option<u64>,
    /// Object address in decimal or hexadecimal.
    #[arg(long)]
    address: Option<String>,
    /// Type name for code type.
    #[arg(long)]
    name: Option<String>,
}

impl CodeOptions {
    fn object_address(&self) -> Result<u64> {
        let value = self.address.as_deref().context("supply --address")?;
        Ok(if let Some(hex) = value.strip_prefix("0x") {
            u64::from_str_radix(hex, 16)?
        } else {
            value.parse()?
        })
    }

    fn range(&self) -> Result<(u64, u64)> {
        let (lo, hi) = match (&self.lines, self.line) {
            (Some(pair), None) => {
                let (a, b) = pair.split_once(':').context("expected FIRST:LAST")?;
                (a.parse()?, b.parse()?)
            }
            (None, Some(n)) => (n, n),
            (None, None) => (1, u64::MAX),
            _ => bail!("choose either --line or --lines"),
        };
        anyhow::ensure!(lo > 0 && hi >= lo, "invalid line range");
        Ok((lo, hi))
    }
    fn file(&self, c: &Connection, path: Option<String>) -> Result<u64> {
        if let Some(id) = self.file_id {
            anyhow::ensure!(path.is_none(), "choose either --file or --file-id");
            return Ok(id);
        }
        let path = path.context("supply --file or --file-id")?;
        let mut q=c.prepare("SELECT DISTINCT file_id FROM code_files WHERE original_path=? OR relative_path=? OR ends_with(relative_path,'/'||?) LIMIT 2")?;
        let mut rows = q.query([&path, &path, &path])?;
        let id = rows.next()?.context("file not in recording")?.get(0)?;
        anyhow::ensure!(rows.next()?.is_none(), "ambiguous file; use --file-id");
        Ok(id)
    }
    pub(super) fn run(
        self,
        dir: &Path,
        tables: &Session,
        op: &str,
        file: Option<String>,
        limit: usize,
    ) -> Result<QueryResult> {
        let c = tables.connection();
        anyhow::ensure!(
            tables.has_table("code_files"),
            "recording has no code index"
        );
        let sql = |query: &str| execute(c, query, limit);
        let module = self
            .module
            .map(|n| format!(" AND module_id={n}"))
            .unwrap_or_default();
        match op {
            "files" => sql("SELECT * FROM code_files ORDER BY file_id"),
            "functions" => sql(&format!(
                "SELECT * FROM code_functions WHERE true {module} ORDER BY function_id"
            )),
            "type" => {
                let name = self.name.context("supply --name")?.replace('\'', "''");
                sql(&format!(
                    "SELECT t.*,f.field_id,f.name AS field_name,f.type_name,f.field_type_id,f.byte_offset,f.size AS field_size,f.bit_offset,f.bit_size FROM code_types t LEFT JOIN code_fields f USING(type_id) WHERE t.name='{name}' {module} ORDER BY t.type_id,f.field_id"
                ))
            }
            "resolve" => {
                let id = self.module.context("supply --module")?;
                let addr = self.object_address()?;
                sql(&format!(
                    "WITH RECURSIVE locations AS (
                        SELECT * FROM code_locations
                        WHERE module_id={id} AND {addr}>=start_address AND {addr}<end_address
                    ), physical AS (
                        SELECT * FROM locations
                        UNION ALL
                        SELECT NULL,module_id,function_id,start_address,end_address,
                               NULL,NULL,NULL,NULL,NULL
                        FROM code_ranges
                        WHERE module_id={id} AND {addr}>=start_address AND {addr}<end_address
                          AND NOT EXISTS (SELECT 1 FROM locations)
                    ), chain AS (
                        SELECT p.*,0 AS depth FROM physical p
                        UNION ALL
                        SELECT c.location_id,c.module_id,c.function_id,c.start_address,c.end_address,
                               i.call_file_id,i.call_line,i.call_column,c.discriminator,i.parent_frame_id,c.depth+1
                        FROM chain c JOIN code_inline_frames i ON c.inline_frame_id=i.inline_frame_id
                        WHERE c.depth<{limit}
                    )
                    SELECT c.*,f.original_path,fn.function_id AS context_function_id,fn.display_name
                    FROM chain c LEFT JOIN code_files f USING(file_id)
                    LEFT JOIN code_inline_frames leaf ON leaf.inline_frame_id=c.inline_frame_id
                    LEFT JOIN code_functions fn ON fn.function_id=coalesce(leaf.function_id,c.function_id)
                    ORDER BY location_id,depth,c.function_id"
                ))
            }
            "source" | "assembly" => {
                let by_address = op == "assembly" && self.address.is_some();
                let id = if by_address {
                    anyhow::ensure!(
                        file.is_none()
                            && self.file_id.is_none()
                            && self.line.is_none()
                            && self.lines.is_none(),
                        "choose a file range or an object address"
                    );
                    None
                } else {
                    Some(self.file(c, file)?)
                };
                let (lo, hi) = self.range()?;
                let code = Code::open(dir)?;
                let mut result = QueryResult {
                    columns: vec![],
                    rows: vec![],
                    truncated: false,
                };
                if let Some(id) = id
                    && op == "source"
                {
                    result.columns = ["file_id", "line", "source"].map(String::from).to_vec();
                    for (i, text) in code.source(id)?.lines().enumerate() {
                        let line = i as u64 + 1;
                        if !(lo..=hi).contains(&line) {
                            continue;
                        }
                        if result.rows.len() == limit {
                            result.truncated = true;
                            break;
                        }
                        result.rows.push(vec![
                            Value::Unsigned(id),
                            Value::Unsigned(line),
                            Value::String(text.into()),
                        ]);
                    }
                } else {
                    result.columns = [
                        "module_id",
                        "address",
                        "size",
                        "mnemonic",
                        "operands",
                        "operand_parts",
                        "branch_target",
                        "file_id",
                        "line",
                        "function_id",
                        "inline_frame_id",
                        "samples",
                        "llc_misses",
                        "contexts",
                    ]
                    .map(String::from)
                    .to_vec();
                    let ranges = if let Some(id) = id {
                        let mut stmt=c.prepare(&format!("SELECT DISTINCT module_id,start_address,end_address,line,function_id,inline_frame_id,inlined
                            FROM ({}) spans WHERE line BETWEEN $2 AND $3 {module}
                            ORDER BY module_id,start_address,inlined,line",mperf_code::FILE_SPANS))?;
                        stmt.query_map(store::duckdb::params![id, lo, hi], |r| {
                            Ok((
                                r.get::<_, u64>(0)?,
                                r.get::<_, u64>(1)?,
                                r.get::<_, u64>(2)?,
                                r.get::<_, Option<u64>>(3)?,
                                r.get::<_, Option<u64>>(4)?,
                                r.get::<_, Option<u64>>(5)?,
                                r.get::<_, bool>(6)?,
                            ))
                        })?
                        .collect::<store::duckdb::Result<Vec<_>>>()?
                    } else {
                        let mid = self.module.context("supply --module")?;
                        let addr = self.object_address()?;
                        let end:u64=c.query_row("SELECT object_address+size FROM code_sections WHERE module_id=? AND object_address<=? AND object_address+size>?",store::duckdb::params![mid,addr,addr],|r|r.get(0)).context("address outside recorded code")?;
                        vec![(mid, addr, end, None, None, None, false)]
                    };
                    let mut metrics = HashMap::new();
                    let mut q=c.prepare("SELECT module_id,object_address,sum(samples)::UBIGINT,sum(llc_misses)::UBIGINT FROM code_samples GROUP BY ALL")?;
                    let mut rows = q.query([])?;
                    while let Some(r) = rows.next()? {
                        metrics.insert(
                            (r.get::<_, u64>(0)?, r.get::<_, u64>(1)?),
                            (r.get(2)?, r.get(3)?),
                        );
                    }
                    // Decode each physical byte interval once. A source line and
                    // its inline callers may all refer to the same instruction.
                    let mut merged = Vec::<(u64, u64, u64)>::new();
                    for &(mid, start, end, ..) in &ranges {
                        if let Some(last) = merged.last_mut()
                            && last.0 == mid
                            && start <= last.2
                        {
                            last.2 = last.2.max(end);
                        } else {
                            merged.push((mid, start, end))
                        }
                    }
                    let mut spans = ranges.into_iter().peekable();
                    let mut active = Vec::new();
                    'ranges: for (mid, start, end) in merged {
                        for ins in
                            code.decode_limit(mid, start, end, limit + 1 - result.rows.len())?
                        {
                            if result.rows.len() == limit {
                                result.truncated = true;
                                break 'ranges;
                            }
                            while let Some(span) =
                                spans.next_if(|s| (s.0, s.1) <= (mid, ins.address))
                            {
                                active.push(span);
                            }
                            active.retain(|s| s.0 == mid && ins.address < s.2);
                            let (_, _, _, line, function, inline, _) = active[0];
                            let contexts=active.iter().filter(|s|s.3.is_some()).map(|s|serde_json::json!({
                                "file_id":id,"line":s.3,"function_id":s.4,"inline_frame_id":s.5,"callsite":s.6
                            })).collect();
                            let (samples, misses) = metrics
                                .get(&(mid, ins.address))
                                .copied()
                                .unwrap_or_default();
                            result.rows.push(vec![
                                Value::Unsigned(mid),
                                Value::Unsigned(ins.address),
                                Value::Unsigned(ins.size.into()),
                                Value::String(ins.mnemonic),
                                Value::String(ins.operands),
                                Value::Json(serde_json::to_value(&ins.operand_parts)?),
                                ins.branch_target.map_or(Value::Null, Value::Unsigned),
                                id.map_or(Value::Null, Value::Unsigned),
                                line.map_or(Value::Null, Value::Unsigned),
                                function.map_or(Value::Null, Value::Unsigned),
                                inline.map_or(Value::Null, Value::Unsigned),
                                Value::Unsigned(samples),
                                Value::Unsigned(misses),
                                Value::Json(JsonValue::Array(contexts)),
                            ]);
                        }
                    }
                }
                Ok(result)
            }
            _ => bail!("unknown code operation; see mperf query help"),
        }
    }
}
