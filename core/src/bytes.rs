//! Byte counts, for reading rather than for arithmetic.
//!
//! A sync line that says "4194304" asks the operator to do division before
//! they can tell a large transfer from a small one, and the whole point of
//! that line is to be read at a glance.
//!
//! A provider has its own size formatting and this is deliberately not that
//! one: it sits behind the provider seam, where the core and the CLI may not
//! reach. Naming which provider, even in this comment, is what the seam guard
//! caught on the first draft of this file -- correctly, since the core is not
//! supposed to know that such a thing exists.

/// Render a byte count the way a person reads a size column.
///
/// BINARY UNITS, because every other size reaper prints -- the session disk,
/// the storage floor, the free space a placement was refused for -- is in
/// GiB, and two conventions in one tool's output is a bug an operator pays
/// for. One decimal above a kibibyte, none below: "999 B" is exact and
/// "1.0 KiB" is honest about being rounded.
pub fn format(n: u64) -> String {
    const UNITS: [(&str, u64); 4] = [
        ("TiB", 1 << 40),
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
    ];
    for (unit, per) in UNITS {
        if n >= per {
            // Integer arithmetic throughout: a f64 cast of a byte count past
            // 2^53 loses the low bits, and a sync of a large tree is exactly
            // where this line is worth reading.
            let whole = n / per;
            let tenths = (n % per) * 10 / per;
            return format!("{whole}.{tenths} {unit}");
        }
    }
    format!("{n} B")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_is_rendered_in_the_same_units_the_rest_of_reaper_prints() {
        assert_eq!(format(0), "0 B", "nothing moved, said plainly");
        assert_eq!(format(999), "999 B");
        assert_eq!(format(1024), "1.0 KiB");
        assert_eq!(format(1_048_576), "1.0 MiB");
        assert_eq!(format(1_572_864), "1.5 MiB");
        assert_eq!(format(1 << 30), "1.0 GiB");
        assert_eq!(format(1 << 40), "1.0 TiB");
    }

    #[test]
    fn the_boundary_belongs_to_the_larger_unit() {
        // 1023 B is not "1.0 KiB": a rounding that crosses a unit boundary
        // reads as a different magnitude than the figure it came from.
        assert_eq!(format(1023), "1023 B");
        assert_eq!(format((1 << 20) - 1), "1023.9 KiB");
    }

    #[test]
    fn a_very_large_count_keeps_its_whole_part() {
        // 2^53 + 2^40 bytes is 8193 TiB exactly. The name of this test used to
        // claim it demonstrated that an f64 cast loses low bits; it does not --
        // that value is exactly representable in f64, and a figure rounded to
        // one decimal would hide the difference anyway. The integer path is
        // still the right one and the reason is in the code; a test that
        // asserted a property it could not show would be a justification
        // wearing a test's clothes, which is what the comment above `all_ok`
        // in the witness-marks wiring turned out to be.
        assert_eq!(format((1u64 << 53) + (1 << 40)), "8193.0 TiB");
    }
}
