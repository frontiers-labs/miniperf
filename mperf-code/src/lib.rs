//! Recording-local code snapshots. Readers never reopen original source or module paths.
pub mod capture;
mod index;
use anyhow::{Context, Result, bail, ensure};
use capstone::arch::riscv::RiscVOperand as R;
use capstone::{
    arch::{ArchOperand, arm64::Arm64OperandType as A, x86::X86OperandType as X},
    prelude::*,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use store::Session;

#[derive(Clone, Debug, Serialize)]
pub enum Operand {
    Register(String),
    Immediate(i64),
    Memory {
        base: Option<String>,
        index: Option<String>,
        scale: i32,
        displacement: i64,
    },
    Other(String),
}

#[derive(Clone, Debug, Serialize)]
pub struct Instruction {
    pub address: u64,
    pub size: u16,
    pub mnemonic: String,
    pub operands: String,
    pub operand_parts: Vec<Operand>,
    pub branch_target: Option<u64>,
}

struct Section {
    start: u64,
    end: u64,
    hash: String,
    arch: String,
}
type Cache = HashMap<String, Arc<[u8]>>;
pub struct Code {
    dir: PathBuf,
    sources: HashMap<u64, String>,
    sections: HashMap<u64, Vec<Section>>,
    cache: RefCell<Cache>,
}

impl Code {
    pub fn open(dir: &Path) -> Result<Self> {
        let tables = Session::open(dir)?;
        let mut code = Self {
            dir: dir.into(),
            sources: HashMap::new(),
            sections: HashMap::new(),
            cache: RefCell::default(),
        };
        let mut q = tables.connection().prepare(
            "select file_id,content_hash from code_files where content_hash is not null",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            code.sources.insert(r.get(0)?, r.get(1)?);
        }
        let mut q=tables.connection().prepare("select module_id,object_address,size,code_sections.content_hash,architecture from code_sections join code_modules using(module_id) order by object_address")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let start: u64 = r.get(1)?;
            code.sections.entry(r.get(0)?).or_default().push(Section {
                start,
                end: start.checked_add(r.get(2)?).context("invalid section")?,
                hash: r.get(3)?,
                arch: r.get(4)?,
            });
        }
        Ok(code)
    }
    fn payload(&self, kind: &str, hash: &str) -> Result<Arc<[u8]>> {
        ensure!(
            hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid snapshot hash"
        );
        if let Some(data) = self.cache.borrow().get(hash) {
            return Ok(data.clone());
        }
        let path = self.dir.join("code").join(kind).join(hash);
        let file = std::fs::File::open(&path)
            .with_context(|| format!("missing snapshot {}", path.display()))?;
        let bytes: Arc<[u8]> = zstd::decode_all(file)?.into();
        ensure!(
            hex::encode(Sha256::digest(&bytes)) == hash,
            "snapshot checksum mismatch"
        );
        const LIMIT: usize = 64 * 1024 * 1024;
        if bytes.len() <= LIMIT {
            let mut cache = self.cache.borrow_mut();
            if cache.values().map(|b| b.len()).sum::<usize>() + bytes.len() > LIMIT {
                cache.clear()
            }
            cache.insert(hash.into(), bytes.clone());
        }
        Ok(bytes)
    }
    pub fn source(&self, file_id: u64) -> Result<String> {
        let hash = self
            .sources
            .get(&file_id)
            .context("source contents were not captured")?;
        Ok(String::from_utf8_lossy(&self.payload("sources", hash)?).into_owned())
    }
    pub fn decode(&self, module_id: u64, start: u64, end: u64) -> Result<Vec<Instruction>> {
        self.decode_limit(module_id, start, end, usize::MAX)
    }
    pub fn decode_limit(
        &self,
        module_id: u64,
        start: u64,
        end: u64,
        limit: usize,
    ) -> Result<Vec<Instruction>> {
        let mut result = Vec::new();
        for s in self
            .sections
            .get(&module_id)
            .context("no executable sections")?
        {
            let lo = start.max(s.start);
            let hi = end.min(s.end);
            if lo >= hi || result.len() >= limit {
                continue;
            }
            let bytes = self.payload("binaries", &s.hash)?;
            let mut data = bytes
                .get((lo - s.start) as usize..(hi - s.start) as usize)
                .context("invalid section bounds")?;
            let mut cs = match s.arch.as_str() {
                "X86_64" | "X86_64_X32" => Capstone::new()
                    .x86()
                    .mode(arch::x86::ArchMode::Mode64)
                    .detail(true)
                    .build()?,
                "I386" => Capstone::new()
                    .x86()
                    .mode(arch::x86::ArchMode::Mode32)
                    .detail(true)
                    .build()?,
                "Aarch64" | "Aarch64_Ilp32" => Capstone::new()
                    .arm64()
                    .mode(arch::arm64::ArchMode::Arm)
                    .detail(true)
                    .build()?,
                "Riscv64" | "Riscv32" => Capstone::new()
                    .riscv()
                    .mode(if s.arch == "Riscv64" {
                        arch::riscv::ArchMode::RiscV64
                    } else {
                        arch::riscv::ArchMode::RiscV32
                    })
                    .extra_mode([arch::riscv::ArchExtraMode::RiscVC].into_iter())
                    .detail(true)
                    .build()?,
                other => bail!("unsupported instruction architecture {other}"),
            };
            cs.set_skipdata(true)?;
            let mut address = lo;
            while !data.is_empty() && result.len() < limit {
                let insns = cs.disasm_count(data, address, (limit - result.len()).min(1024))?;
                if insns.is_empty() {
                    break;
                }
                for i in insns.iter() {
                    let mut parts = Vec::new();
                    let mut target = None;
                    if i.id().0 != 0 {
                        let detail = cs.insn_detail(i)?;
                        let branch = detail.groups().iter().any(|g| {
                            matches!(
                                cs.group_name(*g).as_deref(),
                                Some("jump" | "call" | "branch_relative")
                            )
                        });
                        let reg = |id| cs.reg_name(id);
                        for op in detail.arch_detail().operands() {
                            let part = match op {
                                ArchOperand::RiscVOperand(x) => match x {
                                    R::Reg(r) => Operand::Register(reg(r).unwrap_or_default()),
                                    R::Imm(n) => Operand::Immediate(n),
                                    R::Mem(m) => Operand::Memory {
                                        base: reg(m.base()),
                                        index: None,
                                        scale: 1,
                                        displacement: m.disp(),
                                    },
                                    R::Invalid => Operand::Other("invalid".into()),
                                },
                                ArchOperand::X86Operand(x) => match x.op_type {
                                    X::Reg(r) => Operand::Register(reg(r).unwrap_or_default()),
                                    X::Imm(n) => Operand::Immediate(n),
                                    X::Mem(m) => Operand::Memory {
                                        base: reg(m.base()),
                                        index: reg(m.index()),
                                        scale: m.scale(),
                                        displacement: m.disp(),
                                    },
                                    other => Operand::Other(format!("{other:?}")),
                                },
                                ArchOperand::Arm64Operand(x) => match x.op_type {
                                    A::Reg(r) => Operand::Register(reg(r).unwrap_or_default()),
                                    A::Imm(n) => Operand::Immediate(n),
                                    A::Mem(m) => Operand::Memory {
                                        base: reg(m.base()),
                                        index: reg(m.index()),
                                        scale: 1,
                                        displacement: m.disp().into(),
                                    },
                                    other => Operand::Other(format!("{other:?}")),
                                },
                                other => Operand::Other(format!("{other:?}")),
                            };
                            if branch && let Operand::Immediate(n) = part {
                                target = if s.arch.starts_with("Riscv") {
                                    (!i.mnemonic().unwrap_or_default().ends_with("jalr"))
                                        .then(|| i.address().wrapping_add_signed(n))
                                } else {
                                    Some(n as u64)
                                }
                            }
                            parts.push(part);
                        }
                    }
                    result.push(Instruction {
                        address: i.address(),
                        size: i.bytes().len() as u16,
                        mnemonic: i.mnemonic().unwrap_or_default().into(),
                        operands: i.op_str().unwrap_or_default().into(),
                        operand_parts: parts,
                        branch_target: target,
                    });
                    address += i.bytes().len() as u64;
                    data = &data[i.bytes().len()..];
                }
            }
        }
        Ok(result)
    }
}

/// Shared file selection for the viewer and agent queries. Keep physical ranges
/// alongside the source rows so callers can also decode unmapped prologues.
pub const FILE_SPANS: &str = "
WITH RECURSIVE callers(id,call_line) AS (
    SELECT inline_frame_id,call_line FROM code_inline_frames WHERE call_file_id=$1
    UNION
    SELECT child.inline_frame_id,c.call_line FROM code_inline_frames child JOIN callers c ON child.parent_frame_id=c.id
), selected AS (
    SELECT module_id,function_id,start_address,end_address,line,false AS inlined,inline_frame_id FROM code_locations WHERE file_id=$1
    UNION ALL SELECT l.module_id,l.function_id,l.start_address,l.end_address,c.call_line,true,l.inline_frame_id FROM code_locations l JOIN callers c ON l.inline_frame_id=c.id
), owners AS (
    SELECT function_id FROM selected UNION SELECT function_id FROM code_functions WHERE declaration_file_id=$1
), spans AS (
    SELECT * FROM selected
    UNION ALL SELECT r.module_id,r.function_id,r.start_address,r.end_address,NULL,false,NULL FROM code_ranges r JOIN owners o USING(function_id)
)
SELECT s.module_id,s.start_address,s.end_address,coalesce(f.display_name,'?') AS display_name,s.line,s.inlined,s.function_id,s.inline_frame_id
FROM spans s LEFT JOIN code_functions f USING(function_id) ORDER BY 1,2,3,6";
