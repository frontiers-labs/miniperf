//! Secure source inputs before starting the workload. Keep mapped objects open
//! until indexing so an unlink or atomic replacement cannot swap in a new build.
use anyhow::{Context, Result, ensure};
use md5::Md5;
use object::{Object, ObjectSection, ObjectSegment, SectionKind, SegmentFlags};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use store::{Columns, Session};

pub struct Options {
    pub source: Vec<PathBuf>,
    pub exclude_source: Vec<PathBuf>,
    pub exclude_module: Vec<PathBuf>,
}

pub struct Capture {
    dir: PathBuf,
    roots: Vec<PathBuf>,
    sources: BTreeMap<PathBuf, Source>,
    exclude_module: Vec<PathBuf>,
    handles: BTreeMap<PathBuf, File>,
    restored: Vec<tempfile::NamedTempFile>,
}

struct Source {
    root: u64,
    hash: String,
    checksum: [u8; 16],
}

fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(path.canonicalize().or_else(|_| std::path::absolute(path))?)
}

impl Options {
    pub fn start(self, output: &Path) -> Result<Capture> {
        let dir = output.canonicalize()?;
        for kind in ["sources", "binaries"] {
            fs::create_dir_all(dir.join("code").join(kind))?;
        }
        let mut capture = Capture {
            dir,
            roots: Vec::new(),
            sources: BTreeMap::new(),
            exclude_module: self
                .exclude_module
                .iter()
                .map(|p| absolute(p))
                .collect::<Result<_>>()?,
            handles: BTreeMap::new(),
            restored: Vec::new(),
        };
        let mut excluded = Vec::new();
        for requested in self.source {
            let root = requested
                .canonicalize()
                .with_context(|| format!("source root {}", requested.display()))?;
            ensure!(root.is_dir(), "{} is not a directory", root.display());
            if capture.roots.contains(&root) {
                continue;
            }
            for path in &self.exclude_source {
                excluded.push(absolute(&root.join(path))?);
            }
            capture.roots.push(root);
        }
        // Exclusions apply globally, including across nested source roots.
        for (root_id, root) in capture.roots.iter().enumerate() {
            let mut queue = vec![root.clone()];
            while let Some(path) = queue.pop() {
                if path.starts_with(&capture.dir) || excluded.iter().any(|e| path.starts_with(e)) {
                    continue;
                }
                let kind = path.symlink_metadata()?.file_type();
                if kind.is_dir() {
                    for entry in fs::read_dir(&path)
                        .with_context(|| format!("reading {}", path.display()))?
                    {
                        let entry = entry?;
                        if !matches!(entry.file_name().to_str(), Some(".git" | ".hg" | ".svn")) {
                            queue.push(entry.path());
                        }
                    }
                } else if kind.is_file() && !capture.sources.contains_key(&path) {
                    let mut file =
                        File::open(&path).with_context(|| format!("reading {}", path.display()))?;
                    let mut bytes = Vec::new();
                    (&mut file).take(8192).read_to_end(&mut bytes)?;
                    if bytes.contains(&0) {
                        continue;
                    }
                    file.read_to_end(&mut bytes)?;
                    if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
                        continue;
                    }
                    let hash = capture.store("sources", &bytes)?;
                    capture.sources.insert(
                        path,
                        Source {
                            root: root_id as u64 + 1,
                            hash,
                            checksum: Md5::digest(&bytes).into(),
                        },
                    );
                }
            }
        }
        Ok(capture)
    }
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub(crate) fn register_file(files: &mut BTreeMap<PathBuf, u64>, path: PathBuf) -> u64 {
    if let Some(id) = files.get(&path) {
        return *id;
    }
    if let Ok(local) = path.canonicalize()
        && let Some(&id) = files.get(&local)
    {
        files.insert(path, id);
        return id;
    }
    let id = files.len() as u64 + 1;
    files.insert(path, id);
    id
}

fn language(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|x| x.to_str())
        .unwrap_or_default()
    {
        "c" => "C",
        "cpp" | "cc" | "cxx" | "C" | "hpp" | "hxx" | "hh" | "h" | "ipp" | "inl" => "C++",
        "m" => "Objective-C",
        "mm" => "Objective-C++",
        "rs" => "Rust",
        "go" => "Go",
        "s" | "S" | "asm" => "Assembly",
        "f" | "f90" | "F90" => "Fortran",
        "zig" => "Zig",
        "swift" => "Swift",
        "cu" | "cuh" => "CUDA",
        "py" => "Python",
        "java" => "Java",
        _ => "Unknown",
    }
}

struct Module {
    path: PathBuf,
    hash: String,
    build_id: Option<String>,
    arch: String,
    format: String,
}
struct Section {
    module: u64,
    name: String,
    address: u64,
    size: u64,
    hash: String,
}

impl Capture {
    fn store(&self, kind: &str, bytes: &[u8]) -> Result<String> {
        let hash = hex::encode(Sha256::digest(bytes));
        let path = self.dir.join("code").join(kind).join(&hash);
        if !path.exists() {
            let mut out = zstd::Encoder::new(File::create_new(path)?, 3)?;
            out.write_all(bytes)?;
            out.finish()?;
        }
        Ok(hash)
    }

    /// Called by the mapping writer. Defer parsing, hashing and compression
    /// until counters have stopped. Never open devices, pipes or pseudo paths.
    pub fn pin(&mut self, path: &Path) {
        if !path.is_absolute()
            || self.handles.contains_key(path)
            || self.exclude_module.iter().any(|p| path.starts_with(p))
        {
            return;
        }
        if !path.is_file() {
            return;
        }
        if !self.exclude_module.is_empty()
            && path
                .canonicalize()
                .is_ok_and(|real| self.exclude_module.iter().any(|p| real.starts_with(p)))
        {
            return;
        }
        if let Ok(file) = File::open(path) {
            self.handles.insert(path.to_owned(), file);
        }
    }

    pub fn finish(&mut self, tables: &Session) -> Result<Vec<(u64, PathBuf)>> {
        let mut modules = Vec::<Module>::new();
        let mut sections = Vec::new();
        let mut aliases = BTreeMap::new();
        let mut paths = Vec::new();
        for (original, handle) in &self.handles {
            let mut bytes = Vec::new();
            if let Err(error) = (&*handle).read_to_end(&mut bytes) {
                eprintln!("Cannot snapshot {}: {error}", original.display());
                continue;
            }
            let Ok(file) = object::File::parse(&*bytes) else {
                continue;
            };
            let hash = hex::encode(Sha256::digest(&bytes));
            if let Some(index) = modules.iter().position(|m| m.hash == hash) {
                aliases.insert(original, index as u64 + 1);
                continue;
            }
            let id = modules.len() as u64 + 1;
            for section in file.sections().filter(|s| s.kind() == SectionKind::Text) {
                let data = section.data()?;
                if data.is_empty() {
                    continue;
                }
                sections.push(Section {
                    module: id,
                    name: section.name().unwrap_or_default().into(),
                    address: section.address(),
                    size: data.len() as u64,
                    hash: self.store("binaries", data)?,
                });
            }
            // Stripped ELF images may omit the section table entirely.
            if sections.last().is_none_or(|s| s.module != id) {
                for segment in file.segments() {
                    let executable = match segment.flags() {
                        SegmentFlags::Elf { p_flags } => p_flags & object::elf::PF_X != 0,
                        SegmentFlags::MachO { initprot, .. } => {
                            initprot & object::macho::VM_PROT_EXECUTE != 0
                        }
                        SegmentFlags::Coff { characteristics } => {
                            characteristics & object::pe::IMAGE_SCN_MEM_EXECUTE != 0
                        }
                        _ => false,
                    };
                    if !executable {
                        continue;
                    }
                    let data = segment.data()?;
                    if data.is_empty() {
                        continue;
                    }
                    sections.push(Section {
                        module: id,
                        name: segment.name()?.unwrap_or("<executable>").into(),
                        address: segment.address(),
                        size: data.len() as u64,
                        hash: self.store("binaries", data)?,
                    });
                }
            }
            modules.push(Module {
                path: original.clone(),
                hash,
                build_id: file
                    .build_id()
                    .ok()
                    .flatten()
                    .map(hex::encode)
                    .or_else(|| file.mach_uuid().ok().flatten().map(hex::encode))
                    .or_else(|| {
                        file.pdb_info()
                            .ok()
                            .flatten()
                            .map(|p| format!("{}-{}", hex::encode(p.guid()), p.age()))
                    }),
                arch: format!("{:?}", file.architecture()),
                format: format!("{:?}", file.format()),
            });
            aliases.insert(original, id);
            // Preserve the real path for adjacent debug-file discovery unless
            // the object was replaced or unlinked while the target ran.
            let pinned = same_file::Handle::from_file(handle.try_clone()?)?;
            let path =
                if same_file::Handle::from_path(original).is_ok_and(|current| current == pinned) {
                    original.clone()
                } else {
                    let mut temp = tempfile::NamedTempFile::new()?;
                    temp.write_all(&bytes)?;
                    let path = temp.path().to_owned();
                    self.restored.push(temp);
                    path
                };
            paths.push((id, path));
        }
        let mut files = self
            .sources
            .keys()
            .enumerate()
            .map(|(i, p)| (p.clone(), i as u64 + 1))
            .collect();
        let mut checksums = BTreeMap::new();
        let mut debug = BTreeMap::new();
        crate::index::build(tables, &paths, &mut files, &mut checksums, &mut debug)?;
        self.write_files(tables, &files, &checksums)?;
        let mut m = Columns::default();
        m.u64("module_id", (1..=modules.len() as u64).collect());
        m.text(
            "original_path",
            modules.iter().map(|v| display(&v.path)).collect(),
        );
        m.text(
            "architecture",
            modules.iter().map(|v| v.arch.clone()).collect(),
        );
        m.text(
            "executable_format",
            modules.iter().map(|v| v.format.clone()).collect(),
        );
        m.text(
            "content_hash",
            modules.iter().map(|v| v.hash.clone()).collect(),
        );
        m.text_opt(
            "build_id",
            modules.iter().map(|v| v.build_id.clone()).collect(),
        );
        m.text(
            "debug_info_status",
            paths
                .iter()
                .map(|(id, _)| {
                    if debug.contains_key(id) {
                        "available"
                    } else {
                        "missing"
                    }
                    .into()
                })
                .collect(),
        );
        tables.write("code_modules", m.finish()?)?;
        let mut a = Columns::default();
        a.u64("module_id", aliases.values().copied().collect());
        a.text(
            "original_path",
            aliases.keys().map(|p| display(p)).collect(),
        );
        tables.write("code_paths", a.finish()?)?;
        let mut s = Columns::default();
        s.u64("module_id", sections.iter().map(|v| v.module).collect());
        s.u64("section_id", (1..=sections.len() as u64).collect());
        s.text("name", sections.iter().map(|v| v.name.clone()).collect());
        s.u64(
            "object_address",
            sections.iter().map(|v| v.address).collect(),
        );
        s.u64("size", sections.iter().map(|v| v.size).collect());
        s.text(
            "content_hash",
            sections.into_iter().map(|v| v.hash).collect(),
        );
        tables.write("code_sections", s.finish()?)?;
        Ok(paths)
    }
    fn write_files(
        &self,
        tables: &Session,
        files: &BTreeMap<PathBuf, u64>,
        checksums: &BTreeMap<u64, Vec<[u8; 16]>>,
    ) -> Result<()> {
        let mut r = Columns::default();
        r.u64("root_id", (1..=self.roots.len() as u64).collect());
        r.text(
            "original_path",
            self.roots.iter().map(|p| display(p)).collect(),
        );
        r.text(
            "display_name",
            self.roots
                .iter()
                .map(|p| {
                    p.file_name()
                        .unwrap_or(p.as_os_str())
                        .to_string_lossy()
                        .into_owned()
                })
                .collect(),
        );
        tables.write("code_roots", r.finish()?)?;
        let mut a = Columns::default();
        a.u64("file_id", files.values().copied().collect());
        a.text("original_path", files.keys().map(|p| display(p)).collect());
        tables.write("code_file_paths", a.finish()?)?;
        let mut ids = BTreeMap::new();
        for (path, id) in files {
            if self.sources.contains_key(path) {
                ids.insert(*id, path);
            } else {
                ids.entry(*id).or_insert(path);
            }
        }
        let mut c = Columns::default();
        c.u64("file_id", ids.keys().copied().collect());
        // Root zero denotes an external reference, never a captured root.
        c.u64(
            "root_id",
            ids.values()
                .map(|p| self.sources.get(*p).map_or(0, |s| s.root))
                .collect(),
        );
        c.text("original_path", ids.values().map(|p| display(p)).collect());
        c.text(
            "relative_path",
            ids.values()
                .map(|p| {
                    self.sources
                        .get(*p)
                        .and_then(|s| p.strip_prefix(&self.roots[s.root as usize - 1]).ok())
                        .map(display)
                        .unwrap_or_else(|| display(p))
                })
                .collect(),
        );
        c.text(
            "language",
            ids.values().map(|p| language(p).into()).collect(),
        );
        c.text_opt(
            "content_hash",
            ids.values()
                .map(|p| self.sources.get(*p).map(|s| s.hash.clone()))
                .collect(),
        );
        c.text(
            "capture_status",
            ids.values()
                .map(|p| {
                    if self.sources.contains_key(*p) {
                        "captured"
                    } else {
                        "external"
                    }
                    .into()
                })
                .collect(),
        );
        c.text(
            "verification_status",
            ids.iter()
                .map(|(id, p)| {
                    match (self.sources.get(*p), checksums.get(id)) {
                        (Some(source), Some(sums)) if !sums.is_empty() => {
                            if sums.iter().all(|v| *v == source.checksum) {
                                "verified"
                            } else {
                                "mismatch"
                            }
                        }
                        _ => "unknown",
                    }
                    .into()
                })
                .collect(),
        );
        tables.write("code_files", c.finish()?)?;
        Ok(())
    }
}
