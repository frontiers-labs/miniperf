//! Pure CPU hardware identifier to PMU family mapping.
//!
//! Kept in `miniperf-pmu-data` so architecture-independent unit tests verify
//! every shipped x86_64, AArch64, and RISC-V identification table on any host.

use crate::{
    AMDZEN1, AMDZEN2, AMDZEN3, AMDZEN4, AMDZEN5, AMDZEN6, ARM_CORTEX_A520, ARM_CORTEX_A720,
    INTEL_ALDERLAKE, INTEL_BROADWELL, INTEL_COMETLAKE, INTEL_HASWELL, INTEL_ICELAKE, INTEL_ICX,
    INTEL_KABYLAKE, INTEL_RAPTORLAKE, INTEL_ROCKETLAKE, INTEL_SKYLAKE, INTEL_TIGERLAKE, SIFIVE_U7,
    SPACEMIT_A100, SPACEMIT_X100, SPACEMIT_X60,
};

/// Maps an x86 `CPUID` leaf 1 `EAX` processor signature to a known CPU family id.
pub fn x86_family_from_signature(eax: u32) -> &'static str {
    let model = (eax >> 4) & 0xf;
    let family = (eax >> 8) & 0xf;
    let extended_model = (eax >> 16) & 0xf;
    let extended_family = (eax >> 20) & 0xff;

    // AMD generations share a family and split it by model range, as in
    // Linux perf's `arch/x86/mapfile.csv`. The extended model is the range.
    if family == 0xf && extended_family == 0x8 {
        // Family 17h
        return match extended_model {
            0x0..=0x2 => AMDZEN1,
            _ => AMDZEN2,
        };
    } else if family == 0xf && extended_family == 0xa {
        // Family 19h
        return match extended_model {
            0x0 | 0x2 | 0x4 | 0x5 => AMDZEN3,
            _ => AMDZEN4,
        };
    } else if family == 0xf && extended_family == 0xb {
        // Family 1Ah
        return match extended_model {
            0x0..=0x2 | 0x4 | 0x6 | 0x7 => AMDZEN5,
            _ => AMDZEN6,
        };
    } else if family == 0x6 && extended_family == 0 {
        // Recent Intel processors
        if (extended_model == 0x3 && model == 0xc)
            || (extended_model == 0x4 && (model == 0x5 || model == 0x6))
        {
            return INTEL_HASWELL;
        } else if (extended_model == 0x3 && model == 0xd) || (extended_model == 0x4 && model == 0x7)
        {
            return INTEL_BROADWELL;
        } else if model == 0xe && (extended_model == 0x5 || extended_model == 0x4) {
            return INTEL_SKYLAKE;
        } else if model == 0xe && (extended_model == 0x8 || extended_model == 0x9) {
            return INTEL_KABYLAKE;
        } else if extended_model == 0xa && model == 0x5 {
            return INTEL_COMETLAKE;
        } else if extended_model == 0x7 && model == 0xe {
            return INTEL_ICELAKE;
        } else if extended_model == 0x6 && (model == 0xc || model == 0xa) {
            return INTEL_ICX;
        } else if extended_model == 0x8 && (model == 0xc || model == 0xd) {
            return INTEL_TIGERLAKE;
        } else if extended_model == 0xa && model == 0x7 {
            return INTEL_ROCKETLAKE;
        } else if extended_model == 0x9 && (model == 0x7 || model == 0xa) {
            return INTEL_ALDERLAKE;
        } else if extended_model == 0xb && (model == 0x7 || model == 0xa) {
            return INTEL_RAPTORLAKE;
        }
    }

    "unknown"
}

/// Maps a RISC-V `marchid` string to a known CPU family id.
pub fn riscv_family(marchid: &str) -> &'static str {
    match marchid.trim() {
        "0x8000000000000007" => SIFIVE_U7,
        "0x8000000058000001" => SPACEMIT_X60,
        "0x8000000058000002" => SPACEMIT_X100,
        "0x8000000041000002" => SPACEMIT_A100,
        _ => "unknown",
    }
}

/// Maps an AArch64 `(implementer, part)` `MIDR_EL1` pair to a known CPU family id.
pub fn aarch64_family(implementer: u32, part: u32) -> &'static str {
    // 0x41 == 'A', the Arm Limited implementer code.
    const ARM: u32 = 0x41;

    match (implementer, part) {
        (ARM, 0xd80) => ARM_CORTEX_A520,
        (ARM, 0xd81) => ARM_CORTEX_A720,
        _ => "unknown",
    }
}

/// Parses the first CPU id out of a sysfs cpumask list such as `"0,5-11"`.
pub fn first_cpu_in_mask(mask: &str) -> Option<u32> {
    let first = mask.trim().split(',').next()?;
    let start = first.split('-').next()?;
    start.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn x86_signature(family: u32, model: u32, extended_model: u32, extended_family: u32) -> u32 {
        (model << 4) | (family << 8) | (extended_model << 16) | (extended_family << 20)
    }

    #[test]
    fn maps_both_tiger_lake_models() {
        assert_eq!(
            x86_family_from_signature(x86_signature(6, 0xc, 8, 0)),
            INTEL_TIGERLAKE
        );
        assert_eq!(
            x86_family_from_signature(x86_signature(6, 0xd, 8, 0)),
            INTEL_TIGERLAKE
        );
    }

    #[test]
    fn maps_amd_models_to_zen_generations() {
        let cases = [
            (0x8, 0x0, AMDZEN1),
            (0x8, 0x7, AMDZEN2),
            (0x8, 0xa, AMDZEN2),
            (0xa, 0x2, AMDZEN3),
            (0xa, 0x6, AMDZEN4),
            (0xa, 0xa, AMDZEN4),
            (0xb, 0x4, AMDZEN5),
            (0xb, 0x7, AMDZEN5),
            (0xb, 0x5, AMDZEN6),
        ];
        for (extended_family, extended_model, expected) in cases {
            assert_eq!(
                x86_family_from_signature(x86_signature(0xf, 0, extended_model, extended_family)),
                expected,
            );
        }
    }

    #[test]
    fn maps_known_riscv_cores() {
        assert_eq!(riscv_family("0x8000000058000002"), SPACEMIT_X100);
        assert_eq!(riscv_family("0x8000000058000001"), SPACEMIT_X60);
        assert_eq!(riscv_family("0x8000000000000007"), SIFIVE_U7);
        assert_eq!(riscv_family("0x8000000041000002"), SPACEMIT_A100);
        assert_eq!(riscv_family("0x0"), "unknown");
    }

    #[test]
    fn maps_known_arm_cores() {
        assert_eq!(aarch64_family(0x41, 0xd80), ARM_CORTEX_A520);
        assert_eq!(aarch64_family(0x41, 0xd81), ARM_CORTEX_A720);
        assert_eq!(aarch64_family(0x41, 0xd46), "unknown");
        assert_eq!(aarch64_family(0x00, 0xd81), "unknown");
    }

    #[test]
    fn parses_first_cpu_in_cpumask() {
        assert_eq!(first_cpu_in_mask("0,5-11"), Some(0));
        assert_eq!(first_cpu_in_mask("1-4"), Some(1));
        assert_eq!(first_cpu_in_mask("7"), Some(7));
        assert_eq!(first_cpu_in_mask("3-3\n"), Some(3));
        assert_eq!(first_cpu_in_mask(""), None);
    }
}
