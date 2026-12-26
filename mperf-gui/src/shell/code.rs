//! Recorded code is selected by file, independently of sampled stack frames.
use super::{
    asm::{self, AsmInstruction, AsmListing, InstructionSource},
    session::ShellSession,
};
use crate::{
    profile_analysis::SampleFilter,
    source::{SourceDocument, SourceLocation},
    sql::Connection,
};
use anyhow::Result;
use mperf_code::FILE_SPANS;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};
use symbolize::type_layout::{FieldLayout, ObjectLayouts, TypeLayout};

pub(super) struct File {
    pub id: u64,
    pub root: u64,
    pub captured: bool,
    pub verification: String,
    pub relative: PathBuf,
}

pub(super) struct Inventory {
    pub files: BTreeMap<PathBuf, File>,
    pub local_sources: bool,
    roots: Vec<(u64, PathBuf, String)>,
    aliases: HashMap<PathBuf, PathBuf>,
    pub modules: HashMap<String, u64>,
    // PID, TID, timestamp and sampled IP identify a dynamic measurement.
    events: HashMap<(u32, u32, u64, u64), (u64, u64)>,
}

impl Inventory {
    pub fn load(conn: &Connection) -> Result<Self> {
        let mut files = conn
            .prepare(
                "SELECT f.original_path,file_id,capture_status,verification_status,
                    relative_path,root_id FROM code_files f",
            )?
            .query_map([], |r| {
                let path = PathBuf::from(r.get::<_, String>(0)?);
                let relative = PathBuf::from(r.get::<_, String>(4)?);
                let file = File {
                    id: r.get(1)?,
                    root: r.get(5)?,
                    captured: r.get::<_, String>(2)? == "captured",
                    verification: r.get(3)?,
                    relative,
                };
                Ok((path, file))
            })?
            .collect::<store::duckdb::Result<BTreeMap<PathBuf, File>>>()?;
        let aliases=conn.prepare(
            "SELECT a.original_path,f.original_path FROM code_file_paths a JOIN code_files f USING(file_id)"
        )?.query_map([],|r|{
            let alias=PathBuf::from(r.get::<_,String>(0)?);
            let source=PathBuf::from(r.get::<_,String>(1)?);
            Ok((alias,source))
        })?.collect::<store::duckdb::Result<_>>()?;
        let modules = conn
            .prepare("SELECT original_path,module_id FROM code_paths")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<store::duckdb::Result<_>>()?;
        let events = conn
            .prepare(
                "SELECT pid,tid,timestamp,runtime_address,module_id,object_address FROM code_events
             WHERE module_id IS NOT NULL AND object_address IS NOT NULL",
            )?
            .query_map([], |r| {
                let key = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
                Ok((key, (r.get(4)?, r.get(5)?)))
            })?
            .collect::<store::duckdb::Result<_>>()?;
        let paths = conn
            .prepare("SELECT root_id,original_path FROM code_roots ORDER BY root_id")?
            .query_map([], |r| {
                Ok((r.get::<_, u64>(0)?, PathBuf::from(r.get::<_, String>(1)?)))
            })?
            .collect::<store::duckdb::Result<Vec<_>>>()?;
        // An older capture may have assigned a nested root's files to the
        // first enclosing root. Show each file once under its closest root.
        for (path, file) in &mut files {
            if file.captured
                && let Some((id, relative)) = paths
                    .iter()
                    .filter_map(|(id, root)| {
                        path.strip_prefix(root).ok().map(|relative| (*id, relative))
                    })
                    .min_by_key(|(_, relative)| relative.components().count())
            {
                file.root = id;
                file.relative = relative.to_owned();
            }
        }
        let roots = paths
            .iter()
            .map(|(id, path)| {
                // The label is one row, even when disambiguation needs parent names.
                let mut label = path.as_path();
                for parent in path.ancestors().skip(1) {
                    let suffix = path.strip_prefix(parent).unwrap();
                    if !paths
                        .iter()
                        .any(|(other, p)| other != id && p.ends_with(suffix))
                    {
                        label = suffix;
                        break;
                    }
                }
                (*id, path.clone(), label.to_string_lossy().into_owned())
            })
            .collect();
        Ok(Self {
            local_sources: paths.is_empty(),
            roots,
            files,
            aliases,
            modules,
            events,
        })
    }

    pub(super) fn sidebar(
        &self,
        expanded: &BTreeSet<PathBuf>,
    ) -> Vec<(PathBuf, String, usize, bool)> {
        let mut entries = Vec::new();
        for (id, root, label) in &self.roots {
            entries.push((root.clone(), label.clone(), 0, false));
            if !expanded.contains(root) {
                continue;
            }
            let mut seen = BTreeSet::new();
            for (path, file) in &self.files {
                if !file.captured || file.root != *id {
                    continue;
                }
                let mut dir = root.clone();
                let mut parts = file.relative.components().peekable();
                let mut depth = 1;
                while let Some(part) = parts.next() {
                    dir.push(part);
                    let name = part.as_os_str().to_string_lossy().into_owned();
                    if parts.peek().is_none() {
                        entries.push((path.clone(), name, depth, true));
                    } else {
                        if seen.insert(dir.clone()) {
                            entries.push((dir.clone(), name, depth, false));
                        }
                        if !expanded.contains(&dir) {
                            break;
                        }
                    }
                    depth += 1;
                }
            }
        }
        entries
    }

    pub fn resolve(&self, path: &Path) -> PathBuf {
        if let Some(alias) = self.aliases.get(path) {
            return alias.clone();
        }
        if path.is_relative() && !self.files.contains_key(path) {
            let mut matching = self.files.iter().filter(|(_, f)| f.relative == path);
            if let Some((p, _)) = matching.next()
                && matching.next().is_none()
            {
                return p.clone();
            }
        }
        path.to_owned()
    }
}

pub(super) fn document(dir: &Path, path: PathBuf, file: &File, line: usize) -> SourceDocument {
    let source = if file.captured {
        mperf_code::Code::open(dir).and_then(|code| code.source(file.id))
    } else {
        Err(anyhow::anyhow!(
            "Source outside recorded roots: {}",
            path.display()
        ))
    };
    match source {
        Ok(source) => SourceDocument {
            path,
            lines: source.lines().map(str::to_owned).collect(),
            focus_line: line,
            error: None,
        },
        Err(e) => SourceDocument {
            path,
            lines: Vec::new(),
            focus_line: line,
            error: Some(format!("{e:#}")),
        },
    }
}

pub(super) fn layouts(conn: &Connection, dir: &Path) -> Result<ObjectLayouts> {
    let mut fields: HashMap<u64, Vec<FieldLayout>> = HashMap::new();
    let mut stmt=conn.prepare("SELECT type_id,name,type_name,byte_offset,size,bit_size,bit_offset FROM code_fields ORDER BY field_id")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        fields.entry(row.get(0)?).or_default().push(FieldLayout {
            name: row.get(1)?,
            type_name: row.get(2)?,
            offset: row.get(3)?,
            size: row.get(4)?,
            bit_size: row.get(5)?,
            bit_offset: row.get(6)?,
        });
    }
    let mut types_stmt = conn.prepare(
        "SELECT t.type_id,t.name,t.language,t.kind,t.size,t.alignment,f.original_path,
                t.declaration_line,m.original_path
         FROM code_types t JOIN code_modules m ON m.module_id=t.module_id
         LEFT JOIN code_files f ON f.file_id=t.declaration_file_id ORDER BY t.type_id",
    )?;
    let types = types_stmt
        .query_map([], |r| {
            Ok(TypeLayout {
                name: r.get(1)?,
                language: r.get(2)?,
                kind: r.get(3)?,
                size: r.get(4)?,
                alignment: r.get(5)?,
                source: r.get::<_, Option<String>>(6)?.map(PathBuf::from),
                line: r.get::<_, Option<u64>>(7)?.map(|l| l as usize),
                module: PathBuf::from(r.get::<_, String>(8)?),
                fields: fields.remove(&r.get::<_, u64>(0)?).unwrap_or_default(),
            })
        })?
        .collect::<store::duckdb::Result<_>>()?;
    Ok(ObjectLayouts {
        types,
        path: dir.to_owned(),
        architecture: "recorded".into(),
        build_id: None,
    })
}

type Counts = HashMap<(u64, u64), (u64, u64)>;

pub(super) fn apply_filter(
    session: &ShellSession,
    filter: &SampleFilter,
    listing: AsmListing,
) -> AsmListing {
    with_counts(listing, &counts(session, filter))
}

pub(super) fn counts(session: &ShellSession, filter: &SampleFilter) -> Counts {
    let Some(code) = &session.code else {
        return Counts::new();
    };
    let llc = session
        .profile
        .counter_metrics
        .iter()
        .position(|m| m.key == "pmu_llc_misses");
    let mut counts = HashMap::<_, (u64, u64)>::new();
    for sample in &session.profile.samples {
        let Some(ip) = sample.ip else { continue };
        if !filter.matches(sample) {
            continue;
        }
        if let Some(&key) =
            code.events
                .get(&(sample.process_id, sample.thread_id, sample.timestamp_ns, ip))
        {
            let count = counts.entry(key).or_default();
            count.0 += 1;
            count.1 = count
                .1
                .saturating_add(llc.and_then(|i| sample.counters[i]).unwrap_or_default() as u64);
        }
    }
    counts
}

pub(super) fn with_counts(mut listing: AsmListing, counts: &Counts) -> AsmListing {
    for ins in &mut listing.instructions {
        (ins.samples, ins.llc_misses) = counts
            .get(&(ins.module_id, ins.address))
            .copied()
            .unwrap_or_default();
    }
    asm::summarize(listing.instructions, listing.source_file)
}

struct Span {
    module: u64,
    start: u64,
    end: u64,
    name: Arc<str>,
    line: Option<usize>,
    inline: bool,
}

pub(super) fn listing(
    dir: &Path,
    file: Option<(u64, PathBuf)>,
    function: Option<(String, String)>,
) -> Result<AsmListing> {
    let database = store::Session::open(dir)?;
    let conn = database.connection();
    let sql = if file.is_some() {
        FILE_SPANS
    } else {
        "SELECT r.module_id,r.start_address,r.end_address,f.display_name,NULL,false FROM code_ranges r
         JOIN code_functions f USING(function_id,module_id) JOIN code_paths p USING(module_id)
         WHERE p.original_path=$1 AND (f.display_name=$2 OR f.linkage_name=$2) ORDER BY 1,2"
    };
    let mut stmt = conn.prepare(sql)?;
    let mut rows = if let Some((id, _)) = &file {
        stmt.query([*id])?
    } else if let Some((module, name)) = &function {
        stmt.query([module, name])?
    } else {
        return Ok(asm::summarize(Vec::new(), None));
    };
    let mut spans = Vec::new();
    let mut ranges = Vec::<(u64, u64, u64)>::new();
    while let Some(r) = rows.next()? {
        let span = Span {
            module: r.get(0)?,
            start: r.get(1)?,
            end: r.get(2)?,
            name: r.get::<_, String>(3)?.into(),
            line: r
                .get::<_, Option<u64>>(4)?
                .filter(|&n| n > 0)
                .map(|n| n as usize),
            inline: r.get(5)?,
        };
        if span.end <= span.start {
            continue;
        }
        if let Some(last) = ranges.last_mut()
            && last.0 == span.module
            && span.start <= last.2
        {
            last.2 = last.2.max(span.end);
        } else {
            ranges.push((span.module, span.start, span.end))
        }
        spans.push(span);
    }
    let code = mperf_code::Code::open(dir)?;
    let mut instructions = Vec::new();
    let mut spans = spans.iter().peekable();
    let mut active = Vec::<&Span>::new();
    for (module, start, end) in ranges {
        for decoded in code.decode(module, start, end)? {
            let address = decoded.address;
            while let Some(s) = spans.next_if(|s| (s.module, s.start) <= (module, address)) {
                active.push(s)
            }
            active.retain(|s| s.module == module && s.end > address);
            let mut links = active
                .iter()
                .filter_map(|s| s.line.map(|line| (s.inline, line)))
                .collect::<Vec<_>>();
            links.sort_unstable();
            links.dedup();
            let source = file.as_ref().and_then(|(_, path)| {
                links.first().map(|&(inline, line)| InstructionSource {
                    location: SourceLocation {
                        path: path.clone(),
                        line,
                    },
                    inline_callsite: inline,
                })
            });
            let also_at = links
                .iter()
                .skip(1)
                .filter(|l| l.1 != links[0].1)
                .map(|l| l.1)
                .collect();
            let text = format!("{} {}", decoded.mnemonic, decoded.operands);
            instructions.push(AsmInstruction {
                module_id: module,
                address,
                text,
                source,
                also_at,
                function: active
                    .iter()
                    .find(|s| s.name.as_ref() != "?")
                    .map(|s| s.name.clone()),
                samples: 0,
                llc_misses: 0,
            });
        }
    }
    Ok(asm::summarize(instructions, file.map(|(_, path)| path)))
}
