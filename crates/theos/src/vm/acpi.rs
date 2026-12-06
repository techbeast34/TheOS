//! Host ACPI table identity, so the guest's tables can carry the same
//! OEM strings as the real firmware (stealth profile).

/// OEMID (bytes 10..16) and OEM table id (bytes 16..24) of an ACPI table
/// header such as the host's FACP. Returned verbatim, trailing spaces
/// included: QEMU wants exactly 6 and 8 characters. Non-UTF-8 bytes become
/// U+FFFD; a short table yields empty strings.
pub fn host_acpi_ids(facp: &[u8]) -> (String, String) {
    let field = |a: usize, b: usize| facp.get(a..b).map(|s| String::from_utf8_lossy(s).into_owned()).unwrap_or_default();
    (field(10, 16), field(16, 24))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hand-built 36-byte ACPI header (AMI's generic defaults).
    fn header() -> Vec<u8> {
        let mut h = vec![0u8; 36];
        h[0..4].copy_from_slice(b"FACP");
        h[4..8].copy_from_slice(&276u32.to_le_bytes());
        h[8] = 6;
        h[10..16].copy_from_slice(b"ALASKA");
        h[16..24].copy_from_slice(b"A M I   ");
        h
    }

    #[test]
    fn ids_are_returned_verbatim() {
        assert_eq!(host_acpi_ids(&header()), ("ALASKA".to_string(), "A M I   ".to_string()));
    }

    #[test]
    fn short_table_gives_empty() {
        assert_eq!(host_acpi_ids(&[0u8; 12]), (String::new(), String::new()));
    }
}
