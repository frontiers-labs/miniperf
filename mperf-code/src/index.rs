//! Eager object-address indexes. Instructions are decoded separately from captured bytes.
use anyhow::Result;
use gimli::{AttributeValue, ColumnType, Dwarf, EndianSlice, RunTimeEndian, Unit, UnitOffset};
use object::{Object, ObjectSection, ObjectSymbol, SymbolKind};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
};
use store::{
    Session,
    duckdb::{Appender, params},
};

use crate::capture::register_file;

const SCHEMAS: &[(&str, &str)] = &[
    (
        "functions",
        "function_id UBIGINT, module_id UBIGINT, linkage_name VARCHAR, display_name VARCHAR, declaration_file_id UBIGINT, declaration_line UBIGINT",
    ),
    (
        "ranges",
        "module_id UBIGINT, function_id UBIGINT, start_address UBIGINT, end_address UBIGINT",
    ),
    (
        "locations",
        r#"location_id UBIGINT, module_id UBIGINT, function_id UBIGINT, start_address UBIGINT, end_address UBIGINT, file_id UBIGINT, line UBIGINT, "column" UBIGINT, discriminator UBIGINT, inline_frame_id UBIGINT"#,
    ),
    (
        "inline_frames",
        "inline_frame_id UBIGINT, module_id UBIGINT, parent_frame_id UBIGINT, function_id UBIGINT, call_file_id UBIGINT, call_line UBIGINT, call_column UBIGINT",
    ),
    (
        "types",
        "type_id UBIGINT, module_id UBIGINT, name VARCHAR, language VARCHAR, kind VARCHAR, size UBIGINT, alignment UBIGINT, declaration_file_id UBIGINT, declaration_line UBIGINT",
    ),
    (
        "fields",
        "field_id UBIGINT, type_id UBIGINT, name VARCHAR, type_name VARCHAR, field_type_id UBIGINT, byte_offset UBIGINT, size UBIGINT, bit_offset UBIGINT, bit_size UBIGINT",
    ),
];

struct Index<'a> {
    files: &'a mut BTreeMap<PathBuf, u64>,
    checksums: &'a mut BTreeMap<u64, Vec<[u8; 16]>>,
    functions: Appender<'a>,
    ranges: Appender<'a>,
    locations: Appender<'a>,
    frames: Appender<'a>,
    types: Appender<'a>,
    fields: Appender<'a>,
    function: u64,
    location: u64,
    frame: u64,
    ty: u64,
    field: u64,
}

pub(crate) fn build(
    tables: &Session,
    modules: &[(u64, PathBuf)],
    files: &mut BTreeMap<PathBuf, u64>,
    checksums: &mut BTreeMap<u64, Vec<[u8; 16]>>,
    debug_paths: &mut BTreeMap<u64, PathBuf>,
) -> Result<()> {
    let c = tables.connection();
    for (name, columns) in SCHEMAS {
        c.execute_batch(&format!("CREATE TABLE idx_{name} ({columns})"))?;
    }
    let mut idx = Index {
        files,
        checksums,
        functions: c.appender("idx_functions")?,
        ranges: c.appender("idx_ranges")?,
        locations: c.appender("idx_locations")?,
        frames: c.appender("idx_inline_frames")?,
        types: c.appender("idx_types")?,
        fields: c.appender("idx_fields")?,
        function: 0,
        location: 0,
        frame: 0,
        ty: 0,
        field: 0,
    };
    for (module, path) in modules {
        let debug = symbolize::debug_object(path);
        let mut starts = BTreeSet::new();
        match idx.debug(*module, &debug, &mut starts) {
            Ok(true) => {
                debug_paths.insert(*module, debug.clone());
            }
            Ok(false) => {}
            Err(error) if error.is::<store::duckdb::Error>() => return Err(error),
            Err(error) => eprintln!("Cannot fully index {}: {error:#}", debug.display()),
        }
        idx.symbols(*module, path, &mut starts)?;
        if debug != *path {
            idx.symbols(*module, &debug, &mut starts)?;
        }
    }
    for app in [
        &mut idx.functions,
        &mut idx.ranges,
        &mut idx.locations,
        &mut idx.frames,
        &mut idx.types,
        &mut idx.fields,
    ] {
        app.flush()?;
    }
    drop(idx);
    // Line-tables-only builds retain source rows without subprogram DIEs.
    // Recover their physical owner from the narrowest containing symbol
    // before exporting either table, so all readers see the same owner.
    c.execute_batch(
        "CREATE TEMP TABLE fragments AS
         WITH matches AS (
            SELECT x.location_id,r.function_id,r.start_address,r.end_address
            FROM idx_locations x JOIN idx_ranges r
              ON x.module_id=r.module_id AND x.start_address<r.end_address
              AND x.end_address>r.start_address
            WHERE x.function_id IS NULL
         ), boundaries AS (
            SELECT location_id,start_address AS point FROM idx_locations WHERE function_id IS NULL
            UNION SELECT location_id,end_address FROM idx_locations WHERE function_id IS NULL
            UNION SELECT location_id,start_address FROM matches
            UNION SELECT location_id,end_address FROM matches
         ), pieces AS (
            SELECT location_id,point AS lo,
                   lead(point) OVER (PARTITION BY location_id ORDER BY point) AS hi
            FROM boundaries
         )
         SELECT x.location_id,x.module_id,m.function_id,p.lo,p.hi,x.file_id,x.line,
                x.\"column\",x.discriminator,x.inline_frame_id
         FROM pieces p JOIN idx_locations x USING(location_id)
         LEFT JOIN matches m ON m.location_id=x.location_id
              AND p.lo>=m.start_address AND p.hi<=m.end_address
         WHERE p.lo>=x.start_address AND p.hi<=x.end_address
         QUALIFY row_number() OVER (
            PARTITION BY x.location_id,p.lo ORDER BY m.end_address-m.start_address,m.function_id
         )=1;
         DELETE FROM idx_locations WHERE function_id IS NULL;
         INSERT INTO idx_locations
         SELECT (SELECT coalesce(max(location_id),0) FROM idx_locations)
                    + row_number() OVER (ORDER BY location_id,lo),
                module_id,function_id,lo,hi,file_id,line,\"column\",discriminator,inline_frame_id
         FROM fragments;
         DROP TABLE fragments;",
    )?;
    for (name, _) in SCHEMAS {
        tables.write_query(
            &format!("code_{name}"),
            &format!("SELECT * FROM idx_{name}"),
        )?;
        c.execute_batch(&format!("DROP TABLE idx_{name}"))?;
    }
    Ok(())
}

type R<'a> = EndianSlice<'a, RunTimeEndian>;
type D<'a> = Dwarf<R<'a>>;
type U<'a> = Unit<R<'a>>;

impl Index<'_> {
    fn symbols(&mut self, module: u64, path: &Path, starts: &mut BTreeSet<u64>) -> Result<()> {
        let Ok(bytes) = fs::read(path) else {
            return Ok(());
        };
        let Ok(obj) = object::File::parse(&*bytes) else {
            return Ok(());
        };
        let mut symbols: Vec<_> = obj
            .symbols()
            .chain(obj.dynamic_symbols())
            .filter(|s| s.kind() == SymbolKind::Text && s.is_definition())
            .collect();
        symbols.sort_by_key(|s| (s.address(), std::cmp::Reverse(s.size())));
        for (i, s) in symbols.iter().enumerate() {
            let Ok(name) = s.name() else { continue };
            let start = s.address();
            if !starts.insert(start) {
                continue;
            }
            self.function += 1;
            self.functions.append_row(params![
                self.function,
                module,
                name,
                symbolize::demangle_full(name),
                None::<u64>,
                None::<u64>
            ])?;
            let end = if s.size() != 0 {
                start.checked_add(s.size())
            } else {
                // Mach-O text symbols generally lack sizes. Never span another section.
                let section = s
                    .section_index()
                    .and_then(|id| obj.section_by_index(id).ok());
                section
                    .and_then(|sec| sec.address().checked_add(sec.size()))
                    .map(|end| {
                        symbols[i + 1..]
                            .iter()
                            .find(|other| other.address() > start)
                            .map_or(end, |next| end.min(next.address()))
                    })
            };
            if let Some(end) = end.filter(|e| *e > start) {
                self.ranges
                    .append_row([module, self.function, start, end])?;
            }
        }
        Ok(())
    }

    fn debug(&mut self, module: u64, path: &Path, starts: &mut BTreeSet<u64>) -> Result<bool> {
        let bytes = fs::read(path)?;
        let object = object::File::parse(&*bytes)?;
        let endian = if object.is_little_endian() {
            RunTimeEndian::Little
        } else {
            RunTimeEndian::Big
        };
        let sections = gimli::DwarfSections::load(|id| match object.section_by_name(id.name()) {
            Some(s) => s.uncompressed_data(),
            None => Ok(Cow::Borrowed(&[][..])),
        })?;
        let dwarf = sections.borrow(|bytes| EndianSlice::new(bytes, endian));
        let mut units = dwarf.units();
        let mut found = false;
        while let Some(header) = units.next()? {
            let unit = dwarf.unit(header)?;
            found = true;
            self.unit(module, &dwarf, &unit, starts)?;
        }
        if found {
            self.layouts(module, path)?;
        }
        Ok(found)
    }

    fn layouts(&mut self, module: u64, path: &Path) -> Result<()> {
        let layouts = symbolize::type_layout::load_linked(path)?;
        let base = self.ty + 1;
        for (t, targets) in layouts.object.types.iter().zip(layouts.targets) {
            self.ty += 1;
            let file = t
                .source
                .as_ref()
                .map(|p| register_file(self.files, p.clone()));
            self.types.append_row(params![
                self.ty,
                module,
                t.name,
                t.language,
                t.kind,
                t.size,
                t.alignment,
                file,
                t.line.map(|n| n as u64)
            ])?;
            for (m, reference) in t.fields.iter().zip(targets) {
                self.field += 1;
                let target = reference.map(|i| base + i as u64);
                self.fields.append_row(params![
                    self.field,
                    self.ty,
                    m.name,
                    m.type_name,
                    target,
                    m.offset,
                    m.size,
                    m.bit_offset,
                    m.bit_size
                ])?;
            }
        }
        Ok(())
    }
}

fn string<'a>(d: &D<'a>, u: &U<'a>, v: AttributeValue<R<'a>>) -> Option<String> {
    Some(d.attr_string(u, v).ok()?.to_string_lossy().into_owned())
}

#[derive(Default, Clone, Copy)]
struct Context {
    function: Option<u64>,
    frame: Option<u64>,
}

#[derive(Default)]
struct Function {
    name: Option<String>,
    linkage: Option<String>,
    file: Option<u64>,
    line: Option<u64>,
}

fn function<'a>(
    d: &D<'a>,
    u: &U<'a>,
    mut offset: UnitOffset,
    files: &HashMap<u64, u64>,
) -> gimli::Result<Function> {
    let mut f = Function::default();
    // Concrete subprograms and inline instances often inherit the entire
    // declaration from abstract_origin, then from a separate specification.
    for _ in 0..16 {
        let e = u.entry(offset)?;
        let mut attrs = e.attrs();
        let mut next = None;
        while let Some(attr) = attrs.next()? {
            let v = attr.value();
            match attr.name() {
                gimli::DW_AT_name if f.name.is_none() => f.name = string(d, u, v),
                gimli::DW_AT_linkage_name | gimli::DW_AT_MIPS_linkage_name
                    if f.linkage.is_none() =>
                {
                    f.linkage = string(d, u, v)
                }
                gimli::DW_AT_decl_file if f.file.is_none() => {
                    if let AttributeValue::FileIndex(i) = v {
                        f.file = files.get(&i).copied()
                    }
                }
                gimli::DW_AT_decl_line if f.line.is_none() => f.line = v.udata_value(),
                gimli::DW_AT_abstract_origin | gimli::DW_AT_specification => {
                    if let AttributeValue::UnitRef(r) = v {
                        next = Some(r)
                    }
                }
                _ => {}
            }
        }
        let Some(n) = next else { break };
        offset = n;
    }
    Ok(f)
}

impl Index<'_> {
    fn unit<'a>(
        &mut self,
        module: u64,
        d: &D<'a>,
        u: &U<'a>,
        starts: &mut BTreeSet<u64>,
    ) -> Result<()> {
        let mut files = HashMap::new();
        if let Some(program) = u.line_program.as_ref() {
            let header = program.header();
            for i in 0..=header.file_names().len() as u64 {
                let Some(file) = header.file(i) else { continue };
                let Some(name) = string(d, u, file.path_name()) else {
                    continue;
                };
                let mut path = PathBuf::new();
                if let Some(dir) = u.comp_dir.as_ref().map(|r| r.to_string_lossy()) {
                    path.push(dir.as_ref());
                }
                if let Some(dir) = file.directory(header).and_then(|dir| string(d, u, dir)) {
                    path.push(dir);
                }
                path.push(name);
                let id = register_file(self.files, path);
                files.insert(i, id);
                if header.file_has_md5() && file.md5() != &[0; 16] {
                    let sums = self.checksums.entry(id).or_default();
                    if !sums.contains(file.md5()) {
                        sums.push(*file.md5());
                    }
                }
            }
        }
        let mut ancestors: Vec<Context> = Vec::new();
        let mut entries = u.entries();
        let mut depth = 0isize;
        let mut events = Vec::new();
        while let Some((delta, entry)) = entries.next_dfs()? {
            depth += delta;
            ancestors.truncate(depth as usize);
            let mut ctx = ancestors.last().copied().unwrap_or_default();
            let inline = entry.tag() == gimli::DW_TAG_inlined_subroutine;
            if entry.tag() == gimli::DW_TAG_subprogram || inline {
                let mut ranges = d.die_ranges(u, entry)?;
                let mut spans = Vec::new();
                while let Some(r) = ranges.next()? {
                    if r.begin < r.end {
                        spans.push(r);
                    }
                }
                if !spans.is_empty() {
                    let f = function(d, u, entry.offset(), &files)?;
                    let display = f
                        .linkage
                        .as_deref()
                        .map(symbolize::demangle_full)
                        .or(f.name)
                        .unwrap_or_else(|| format!("<anonymous@{:#x}>", spans[0].begin));
                    self.function += 1;
                    self.functions.append_row(params![
                        self.function,
                        module,
                        f.linkage,
                        display,
                        f.file,
                        f.line
                    ])?;
                    if inline {
                        let file = match entry.attr_value(gimli::DW_AT_call_file)? {
                            Some(AttributeValue::FileIndex(i)) => files.get(&i).copied(),
                            _ => None,
                        };
                        let line = entry
                            .attr_value(gimli::DW_AT_call_line)?
                            .and_then(|a| a.udata_value());
                        let column = entry
                            .attr_value(gimli::DW_AT_call_column)?
                            .and_then(|a| a.udata_value());
                        self.frame += 1;
                        self.frames.append_row(params![
                            self.frame,
                            module,
                            ctx.frame,
                            self.function,
                            file,
                            line,
                            column
                        ])?;
                        ctx.frame = Some(self.frame);
                    } else {
                        ctx = Context {
                            function: Some(self.function),
                            frame: None,
                        };
                    }
                    for r in spans {
                        if !inline {
                            starts.insert(r.begin);
                        }
                        self.ranges
                            .append_row([module, self.function, r.begin, r.end])?;
                        let key = (depth, events.len());
                        events.push((r.begin, key, Some(ctx)));
                        events.push((r.end, key, None));
                    }
                }
            }
            ancestors.push(ctx);
        }

        // Inline boundaries can split a line row. Sweep DIE endpoints once,
        // retaining the innermost active frame at every transition.
        events.sort_unstable_by_key(|e| e.0);
        let mut active = BTreeMap::new();
        let mut contexts = BTreeMap::new();
        for (addr, key, value) in events {
            if let Some(ctx) = value {
                active.insert(key, ctx);
            } else {
                active.remove(&key);
            }
            contexts.insert(
                addr,
                active
                    .last_key_value()
                    .map(|(_, ctx)| *ctx)
                    .unwrap_or_default(),
            );
        }
        let Some(program) = u.line_program.clone() else {
            return Ok(());
        };
        let mut rows = program.rows();
        let mut prev = None;
        while let Some((_, row)) = rows.next_row()? {
            let end = row.address();
            if let Some((mut start, file, line, column, disc)) = prev.take() {
                while start < end {
                    let ctx = contexts
                        .range(..=start)
                        .next_back()
                        .map(|(_, ctx)| *ctx)
                        .unwrap_or_default();
                    let next = contexts
                        .range((start + 1)..end)
                        .next()
                        .map_or(end, |(&addr, _)| addr);
                    self.location += 1;
                    self.locations.append_row(params![
                        self.location,
                        module,
                        ctx.function,
                        start,
                        next,
                        file,
                        line,
                        column,
                        disc,
                        ctx.frame
                    ])?;
                    start = next;
                }
            }
            if !row.end_sequence()
                && let Some(file) = files.get(&row.file_index())
                && let Some(line) = row.line()
            {
                let col = match row.column() {
                    ColumnType::LeftEdge => None,
                    ColumnType::Column(c) => Some(c.get()),
                };
                prev = Some((end, *file, line.get(), col, row.discriminator()));
            }
        }
        Ok(())
    }
}
