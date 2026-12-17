//! Pure POSIX 9-bit permission helpers (`rwxrwxrwx` / octal `000`–`777`).
//!
//! No filesystem or UI dependencies. Special bits (setuid, setgid, sticky) are
//! intentionally stripped so UI chmod operations stay within standard 9-bit
//! owner/group/other permissions.

/// Bitmask covering standard 9-bit POSIX permissions (`rwxrwxrwx`).
pub const PERMISSION_BITS_MASK: u32 = 0o777;

/// Strip file-type and special bits, retaining only standard 9-bit `rwx` bits.
pub const fn normalize_permission_bits(mode: u32) -> u32 {
    mode & PERMISSION_BITS_MASK
}

/// Parse a 3-digit (`755`) or leading-zero 4-digit (`0755`) octal permission
/// string into a 9-bit POSIX mode (`0o000..=0o777`).
pub fn parse_octal_permissions(input: &str) -> Result<u32, &'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Enter a 3-digit octal mode (e.g. 755 or 0644).");
    }
    let digits = match trimmed.len() {
        3 => trimmed,
        4 => match trimmed.strip_prefix('0') {
            Some(rest) => rest,
            None => {
                return Err(
                    "Special bits (setuid/setgid/sticky) are not supported; use 000–777 or 0000–0777.",
                );
            }
        },
        _ => return Err("Enter a 3-digit octal mode (e.g. 755 or 0644)."),
    };
    if !digits.bytes().all(|byte| matches!(byte, b'0'..=b'7')) {
        return Err("Permissions must use octal digits 0–7 only.");
    }
    u32::from_str_radix(digits, 8)
        .map(normalize_permission_bits)
        .map_err(|_| "Enter a valid octal mode (000–777).")
}

/// Format a 9-bit POSIX mode as a 3-digit octal string (e.g. `"755"`, `"644"`).
pub fn format_octal_permissions(mode: u32) -> String {
    format!("{:03o}", normalize_permission_bits(mode))
}

/// Format a 9-bit POSIX mode as a 9-character symbolic string (e.g. `"rwxr-xr-x"`).
pub fn format_symbolic_permissions(mode: u32) -> String {
    let bits = normalize_permission_bits(mode);
    let mut out = String::with_capacity(9);
    for shift in [6, 3, 0] {
        let triad = (bits >> shift) & 0o7;
        out.push(if triad & 0o4 != 0 { 'r' } else { '-' });
        out.push(if triad & 0o2 != 0 { 'w' } else { '-' });
        out.push(if triad & 0o1 != 0 { 'x' } else { '-' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        format_octal_permissions, format_symbolic_permissions, normalize_permission_bits,
        parse_octal_permissions,
    };

    #[test]
    fn parse_octal_accepts_three_digit_and_leading_zero_four_digit() {
        assert_eq!(parse_octal_permissions("755"), Ok(0o755));
        assert_eq!(parse_octal_permissions("0755"), Ok(0o755));
        assert_eq!(parse_octal_permissions(" 0644 "), Ok(0o644));
        assert_eq!(parse_octal_permissions("000"), Ok(0o000));
        assert_eq!(parse_octal_permissions("0000"), Ok(0o000));
        assert_eq!(parse_octal_permissions("777"), Ok(0o777));
    }

    #[test]
    fn parse_octal_rejects_special_bits_invalid_digits_and_lengths() {
        assert!(parse_octal_permissions("").is_err());
        assert!(parse_octal_permissions("75").is_err());
        assert!(parse_octal_permissions("00755").is_err());
        assert!(parse_octal_permissions("4755").is_err());
        assert!(parse_octal_permissions("1777").is_err());
        assert!(parse_octal_permissions("789").is_err());
        assert!(parse_octal_permissions("rwx").is_err());
        assert!(parse_octal_permissions("-755").is_err());
    }

    #[test]
    fn format_and_normalize_handle_file_type_and_special_bits() {
        assert_eq!(normalize_permission_bits(0o100_755), 0o755);
        assert_eq!(normalize_permission_bits(0o4755), 0o755);
        assert_eq!(format_octal_permissions(0o100_644), "644");
        assert_eq!(format_octal_permissions(0o007), "007");
        assert_eq!(format_symbolic_permissions(0o755), "rwxr-xr-x");
        assert_eq!(format_symbolic_permissions(0o644), "rw-r--r--");
        assert_eq!(format_symbolic_permissions(0o000), "---------");
        assert_eq!(format_symbolic_permissions(0o104_750), "rwxr-x---");
    }
}
