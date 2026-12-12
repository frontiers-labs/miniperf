//! Pure Linux `perf_event` arithmetic, sysfs bitfield scattering, and sample
//! record offset parsing.
//!
//! Kept in `miniperf-pmu-data` so the logic can be unit-tested and formally
//! verified with Kani independently of kernel syscalls or recording storage.

/// Sign-extends a hardware PMU counter reading of `width` bits to `i64`.
///
/// Widths `0` and `>= 64` return the raw bits interpreted as `i64`.
pub fn sign_extend_counter(value: u64, width: u16) -> i64 {
    if width == 0 || width >= 64 {
        value as i64
    } else {
        let shift = 64 - u32::from(width);
        ((value << shift) as i64) >> shift
    }
}

/// Combines the perf mmap page `offset` with a sign-extended hardware counter
/// reading of `width` bits.
pub fn metadata_counter_value(offset: i64, raw: u64, width: u16) -> u64 {
    offset.wrapping_add(sign_extend_counter(raw, width)) as u64
}

/// Converts a raw counter delta `cycles` using Linux perf's
/// `(time_shift, time_mult, time_offset)` parameters.
///
/// Uses `u128` for the intermediate product so `shift >= 33` cannot overflow
/// `u64` during `remainder * mult`.
pub fn perf_time_delta(cycles: u64, shift: u16, mult: u32, offset: u64) -> u64 {
    if shift >= 64 {
        return offset;
    }
    let scaled = (u128::from(cycles) * u128::from(mult)) >> u32::from(shift);
    offset.wrapping_add(scaled as u64)
}

/// Reconstructs a full counter timestamp from a short hardware clock reading
/// using the mmap page's `time_cycles` anchor and `time_mask`.
pub fn normalize_short_time(cycles: u64, time_cycles: u64, time_mask: u64) -> u64 {
    time_cycles.wrapping_add(cycles.wrapping_sub(time_cycles) & time_mask)
}

/// Parses a comma-separated sysfs bit specification (e.g. `0-7,32-35` or `16`)
/// into ordered destination bit positions in `0..64`.
///
/// Returns `None` if any token is malformed, any bit is `>= 64`, a range has
/// `low > high`, a bit position repeats, or no bit positions are present.
pub fn parse_format_bit_positions(bits: &str) -> Option<Vec<u32>> {
    let mut positions = Vec::new();
    let mut seen_mask = 0_u64;
    for part in bits.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        let range = match part.split_once('-') {
            Some((low, high)) => {
                let low = low.trim().parse::<u32>().ok()?;
                let high = high.trim().parse::<u32>().ok()?;
                if low > high || high >= 64 {
                    return None;
                }
                low..=high
            }
            None => {
                let bit = part.parse::<u32>().ok()?;
                if bit >= 64 {
                    return None;
                }
                bit..=bit
            }
        };
        for bit in range {
            let mask = 1_u64 << bit;
            if seen_mask & mask != 0 {
                return None;
            }
            seen_mask |= mask;
            positions.push(bit);
        }
    }
    if positions.is_empty() {
        return None;
    }
    Some(positions)
}

/// Parses a sysfs PMU `format/<name>` entry (e.g. `config:0-7,32-35`) into
/// `(register_index, bit_positions)` where register `0`/`1`/`2` correspond to
/// `config`/`config1`/`config2`.
pub fn parse_sysfs_format(spec: &str) -> Option<(u8, Vec<u32>)> {
    let (register, bits) = spec.trim().split_once(':')?;
    let register = match register.trim() {
        "config" => 0,
        "config1" => 1,
        "config2" => 2,
        _ => return None,
    };
    let positions = parse_format_bit_positions(bits)?;
    Some((register, positions))
}

/// Writes the bits of `value` into the destination bit positions listed in
/// `bits`, clearing any prior bits at those destinations and leaving all other
/// bits of `current` untouched.
///
/// Bit indices `>= 64` and source positions `>= 64` are ignored safely without
/// shifting past `u64` width.
pub fn scatter_bits(current: u64, bits: &[u32], value: u64) -> u64 {
    let mut result = current;
    for &dest in bits {
        if dest < 64 {
            result &= !(1_u64 << dest);
        }
    }
    for (source, &dest) in bits.iter().enumerate() {
        if source < 64 && dest < 64 && (value & (1_u64 << source)) != 0 {
            result |= 1_u64 << dest;
        }
    }
    result
}

/// Reads a native-endian `u64` from `bytes` at `offset` without requiring
/// alignment, returning `None` if `offset..offset + 8` is out of bounds.
pub fn read_u64_ne(bytes: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(8)?;
    let slice: [u8; 8] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u64::from_ne_bytes(slice))
}

/// Validates and returns `(start, end)` byte offsets for the `EventValue` array
/// following a `SampleFormat` header of size `header_size`.
pub fn sample_values_range(
    record_len: usize,
    header_size: usize,
    nr_values: u64,
    value_size: usize,
) -> Option<(usize, usize)> {
    let count = usize::try_from(nr_values).ok()?;
    let byte_len = count.checked_mul(value_size)?;
    let end = header_size.checked_add(byte_len)?;
    if end > record_len {
        return None;
    }
    Some((header_size, end))
}

/// Validates and returns `(entries_start, entries_end, nr_entries)` for the
/// `PERF_SAMPLE_CALLCHAIN` section following the `EventValue` array.
pub fn sample_callchain_range(
    record: &[u8],
    header_size: usize,
    nr_values: u64,
    value_size: usize,
) -> Option<(usize, usize, usize)> {
    let (_, base) = sample_values_range(record.len(), header_size, nr_values, value_size)?;
    let nr = usize::try_from(read_u64_ne(record, base)?).ok()?;
    let entries_start = base.checked_add(8)?;
    let entries_len = nr.checked_mul(8)?;
    let entries_end = entries_start.checked_add(entries_len)?;
    if entries_end > record.len() {
        return None;
    }
    Some((entries_start, entries_end, nr))
}

/// Validates and returns `(entries_start, entries_end, nr_entries)` for the
/// `PERF_SAMPLE_BRANCH_STACK` section starting at `base`.
pub fn sample_branch_stack_range(
    record: &[u8],
    base: usize,
    entry_size: usize,
) -> Option<(usize, usize, usize)> {
    let nr = usize::try_from(read_u64_ne(record, base)?).ok()?;
    let entries_start = base.checked_add(8)?;
    let entries_len = nr.checked_mul(entry_size)?;
    let entries_end = entries_start.checked_add(entries_len)?;
    if entries_end > record.len() {
        return None;
    }
    Some((entries_start, entries_end, nr))
}

/// Computes the per-group sampling frequency to request given `groups` active
/// sampling groups and an optional kernel `perf_event_max_sample_rate` cap.
pub fn group_sample_freq(requested: u64, groups: usize, max_rate: Option<u64>) -> u64 {
    let Some(max_rate) = max_rate else {
        return requested;
    };
    let groups = groups.max(1) as u64;
    let budget = (max_rate.saturating_mul(4) / 5 / groups).max(1);
    requested.min(budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_share_the_host_sample_rate_ceiling() {
        assert_eq!(group_sample_freq(1000, 2, Some(1000)), 400);
        assert_eq!(group_sample_freq(1000, 1, Some(100_000)), 1000);
        assert_eq!(group_sample_freq(1000, 3, None), 1000);
    }

    #[test]
    fn perf_time_delta_handles_large_shifts_without_u64_overflow() {
        // shift = 33, remainder = (1 << 33) - 1, mult = u32::MAX overflows u64
        let cycles = (1_u64 << 33) - 1;
        let mult = u32::MAX;
        let expected = ((u128::from(cycles) * u128::from(mult)) >> 33) as u64;
        assert_eq!(perf_time_delta(cycles, 33, mult, 0), expected);
        assert_eq!(perf_time_delta(cycles, 64, mult, 42), 42);
    }

    #[test]
    fn sign_extend_counter_extends_48_bit_negative_value() {
        let raw = (1_u64 << 48) - 1;
        assert_eq!(sign_extend_counter(raw, 48), -1);
        assert_eq!(sign_extend_counter(1_u64 << 47, 48), -(1_i64 << 47));
        assert_eq!(
            sign_extend_counter((1_u64 << 47) - 1, 48),
            (1_i64 << 47) - 1
        );
    }

    #[test]
    fn discontiguous_sysfs_format_preserves_middle_bits() {
        let (reg, bits) = parse_sysfs_format("config:0-7,32-35").unwrap();
        assert_eq!(reg, 0);
        assert_eq!(bits, vec![0, 1, 2, 3, 4, 5, 6, 7, 32, 33, 34, 35]);

        // Set middle bits 8..=31 to all ones; scattering an event code must not disturb them.
        let initial = 0x00ff_ff00_u64 | (0x5_u64 << 32) | 0xaa;
        let updated = scatter_bits(initial, &bits, 0x3_c4);
        assert_eq!(updated & 0xff, 0xc4);
        assert_eq!((updated >> 8) & 0x00ff_ffff, 0x0000_ffff);
        assert_eq!((updated >> 32) & 0xf, 0x3);
    }

    #[test]
    fn parse_format_rejects_out_of_range_and_duplicate_bits() {
        assert!(parse_sysfs_format("config:0-64").is_none());
        assert!(parse_sysfs_format("config:64").is_none());
        assert!(parse_sysfs_format("config:7-3").is_none());
        assert!(parse_sysfs_format("config:0-3,3-5").is_none());
        assert!(parse_sysfs_format("config3:0-7").is_none());
    }

    #[test]
    fn sample_ranges_reject_overflow_and_truncation() {
        let buf = [0_u8; 64];
        assert!(sample_values_range(buf.len(), 32, u64::MAX, 16).is_none());
        assert!(sample_values_range(buf.len(), 32, 3, 16).is_none());
        assert_eq!(sample_values_range(buf.len(), 32, 2, 16), Some((32, 64)));
        assert!(sample_callchain_range(&buf, 32, 2, 16).is_none());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_perf_time_delta_no_panic_and_shift_bounds() {
        let cycles: u64 = kani::any();
        let shift: u16 = kani::any();
        let mult: u32 = kani::any();
        let offset: u64 = kani::any();

        // Must never panic or overflow for arbitrary inputs, including shift >= 33 and >= 64.
        let result = perf_time_delta(cycles, shift, mult, offset);
        if shift >= 64 || cycles == 0 || mult == 0 {
            assert_eq!(result, offset);
        }
        // Unit scaling: mult == 1 << shift => delta == offset + cycles.
        if shift < 32 && mult == (1_u32 << shift) {
            assert_eq!(result, offset.wrapping_add(cycles));
        }
    }

    #[kani::proof]
    fn verify_perf_time_delta_high_shift_exact() {
        // Specifically exercises shift >= 33 where u64 remainder * mult overflows.
        let shift: u16 = kani::any();
        kani::assume((33..=63).contains(&shift));
        let offset: u64 = kani::any();
        let cycles: u64 = (1_u64 << shift) - 1;
        let mult: u32 = u32::MAX;

        let result = perf_time_delta(cycles, shift, mult, offset);
        // ((2^s - 1) * (2^32 - 1)) >> s == 2^32 - 2 for all s >= 33.
        assert_eq!(result, offset.wrapping_add(u64::from(u32::MAX) - 1));
    }

    #[kani::proof]
    fn verify_sign_extend_counter_bit_preservation() {
        let value: u64 = kani::any();
        let width: u16 = kani::any();

        let extended = sign_extend_counter(value, width);
        if width == 0 || width >= 64 {
            assert_eq!(extended, value as i64);
        } else {
            let low_mask = (1_u64 << width) - 1;
            assert_eq!((extended as u64) & low_mask, value & low_mask);
            let sign_bit = (value >> (width - 1)) & 1;
            let upper = (extended as u64) >> width;
            if sign_bit == 1 {
                assert_eq!(upper, u64::MAX >> width);
            } else {
                assert_eq!(upper, 0);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(14)]
    fn verify_scatter_bits_discontiguous_and_bounds_safe() {
        // AMD discontiguous event encoding: config:0-7,32-35
        let bits: [u32; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 32, 33, 34, 35];
        let current: u64 = kani::any();
        let value: u64 = kani::any();

        let updated = scatter_bits(current, &bits, value);
        let field_mask: u64 = 0xff | (0xf_u64 << 32);
        // Untouched bits are preserved verbatim.
        assert_eq!(updated & !field_mask, current & !field_mask);
        // Low 8 bits land in 0..=7 and next 4 bits land in 32..=35.
        assert_eq!(updated & 0xff, value & 0xff);
        assert_eq!((updated >> 32) & 0xf, (value >> 8) & 0xf);

        // Out-of-range destination bits (>= 64) are ignored safely without UB.
        let bad_bits: [u32; 3] = [kani::any(), kani::any(), kani::any()];
        let _ = scatter_bits(current, &bad_bits, value);
    }

    #[kani::proof]
    fn verify_sample_offset_parsers_stay_in_bounds() {
        let record: [u8; 64] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= record.len());
        let slice = &record[..len];

        let header_size: usize = kani::any();
        let nr_values: u64 = kani::any();
        let value_size: usize = kani::any();

        if let Some((start, end)) =
            sample_values_range(slice.len(), header_size, nr_values, value_size)
        {
            assert!(start <= end);
            assert!(end <= slice.len());
        }

        if let Some((start, end, nr)) =
            sample_callchain_range(slice, header_size, nr_values, value_size)
        {
            assert!(start <= end);
            assert!(end <= slice.len());
            assert_eq!(end - start, nr * 8);
        }

        let branch_base: usize = kani::any();
        let entry_size: usize = kani::any();
        if let Some((start, end, nr)) = sample_branch_stack_range(slice, branch_base, entry_size) {
            assert!(start <= end);
            assert!(end <= slice.len());
            assert_eq!(end - start, nr * entry_size);
        }
    }
}
