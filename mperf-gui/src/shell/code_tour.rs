//! Exercise the same source tabs and captured type catalog the GUI presents.
//! The existing packaged GUI tour calls this on every recorded snapshot.
use super::*;
use anyhow::{Result, ensure};
use std::path::Path;

impl ShellView {
    pub fn tour_code(&mut self, cx: &mut Context<Self>) -> Result<Option<PathBuf>> {
        let session = self.session.as_ref().unwrap().clone();
        let Some(code) = &session.code else {
            return Ok(None);
        };
        let db = store::Session::open(&session.result_directory)?;
        let conn = db.connection();
        if !code.local_sources {
            let collapsed = code.sidebar(&BTreeSet::new());
            let roots = conn
                .prepare("SELECT original_path FROM code_roots")?
                .query_map([], |r| r.get::<_, String>(0).map(PathBuf::from))?
                .collect::<store::duckdb::Result<BTreeSet<_>>>()?;
            let names = collapsed.iter().map(|r| &r.1).collect::<BTreeSet<_>>();
            ensure!(
                names.len() == roots.len() && collapsed.len() == roots.len(),
                "duplicate or missing source roots"
            );
            ensure!(
                collapsed
                    .iter()
                    .all(|(p, _, d, f)| !f && *d == 0 && roots.contains(p)),
                "files outside source roots"
            );
            println!("tour: roots: {}", serde_json::to_string(&names)?);
            let expanded = code
                .files
                .keys()
                .flat_map(|p| p.ancestors().skip(1).map(PathBuf::from))
                .chain(roots)
                .collect();
            let visible = code.sidebar(&expanded);
            let mut paths = BTreeSet::new();
            for (p, _, depth, file) in visible {
                if file {
                    ensure!(
                        paths.insert(p.clone())
                            && code.files[&p].captured
                            && depth == code.files[&p].relative.components().count(),
                        "wrong sidebar nesting for {}",
                        p.display()
                    );
                }
            }
            ensure!(
                paths.len() == code.files.values().filter(|f| f.captured).count(),
                "lost captured files"
            );
        }
        let mut files=conn.prepare("SELECT file_id, original_path FROM code_files WHERE capture_status='captured' ORDER BY file_id")?;
        let mut rows = files.query([])?;
        let mut visit = None;
        while let Some(row) = rows.next()? {
            let path = PathBuf::from(row.get::<_, String>(1)?);
            ensure!(
                code.files.get(&path).map(|file| file.id) == Some(row.get::<_, u64>(0)?),
                "missing captured file {}",
                path.display()
            );
            visit.get_or_insert(path);
        }
        let count = conn.query_row("SELECT count(*) FROM code_types", [], |row| {
            row.get::<_, u64>(0)
        })?;
        let catalog = super::code::layouts(conn, &session.result_directory)?;
        ensure!(
            catalog.types.len() as u64 == count,
            "incomplete recording type inventory"
        );
        if let Some(layout) = catalog.types.iter().find(|ty| {
            ty.line.is_some()
                && ty
                    .source
                    .as_ref()
                    .is_some_and(|p| code.files.get(p).is_some_and(|f| f.captured))
        }) {
            let path = layout.source.as_ref().unwrap();
            self.open_location(path.clone(), layout.line, cx);
            let tab = self
                .workspace
                .sources()
                .find(|t| t.id == DocumentId::File(path.clone()))
                .unwrap();
            ensure!(tab.pinned_line == layout.line, "jump lost definition line");
        }
        // Prefer a file with generated code. Files with no sampled frame are also valid.
        if let Ok(path)=conn.query_row("SELECT original_path FROM code_files JOIN code_locations USING(file_id) WHERE capture_status='captured' GROUP BY original_path ORDER BY count(*) DESC LIMIT 1",[],|r|r.get::<_,String>(0)) {visit=Some(PathBuf::from(path));}
        if let Some(path) = &visit {
            self.open_location(path.clone(), None, cx);
        }
        Ok(visit)
    }

    pub fn tour_code_ready(&self, path: &Path) -> Result<bool> {
        let session = self.session.as_ref().unwrap();
        let tab = self
            .workspace
            .sources()
            .find(|t| t.id == DocumentId::File(path.into()))
            .unwrap();
        let Some(doc) = &tab.document else {
            return Ok(false);
        };
        let file = &session.code.as_ref().unwrap().files[path];
        let snapshot = mperf_code::Code::open(&session.result_directory)?.source(file.id)?;
        ensure!(
            doc.error.is_none() && doc.lines.iter().map(String::as_str).eq(snapshot.lines()),
            "source drift for {}",
            path.display()
        );
        ensure!(
            tab.asm_error.is_none(),
            "indexed assembly failed: {:?}",
            tab.asm_error
        );
        let Some(listing) = &tab.asm else {
            return Ok(false);
        };
        ensure!(
            listing
                .instructions
                .windows(2)
                .all(|p| (p[0].module_id, p[0].address) < (p[1].module_id, p[1].address)),
            "duplicate or reordered code"
        );
        let filtered = super::code::apply_filter(
            session,
            &SampleFilter {
                threads: Some(BTreeSet::new()),
                ..Default::default()
            },
            listing.clone().as_ref().clone(),
        );
        ensure!(
            filtered.total_samples == 0
                && filtered.total_llc_misses == 0
                && filtered.instructions.len() == listing.instructions.len(),
            "filter must preserve unsampled code"
        );
        println!(
            "tour: code {}",
            serde_json::json!({"path":path,"lines":doc.lines.len(),"instructions":listing.instructions.len(),"samples":listing.total_samples})
        );
        Ok(true)
    }
}
