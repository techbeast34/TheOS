//! Host ACPI table identity, so the guest's tables can carry the same
//! OEM strings as the real firmware (stealth profile).

/// OEMID (bytes 10..16) and OEM table id (bytes 16..24) of an ACPI table
/// header such as the host's FACP. Trailing spaces are kept; trailing NULs are
/// dropped, because an argv string cannot carry them (this board's table id is
/// "A M I \0\0": the NULs cut QEMU's -machine option short) and QEMU pads a
/// short id back out with NULs. Non-UTF-8 bytes become U+FFFD; a short table
/// yields empty strings.
pub fn host_acpi_ids(facp: &[u8]) -> (String, String) {
    let field = |a: usize, b: usize| {
        facp.get(a..b)
            .map(|s| {
                let n = s.iter().rposition(|&c| c != 0).map_or(0, |i| i + 1);
                String::from_utf8_lossy(&s[..n]).into_owned()
            })
            .unwrap_or_default()
    };
    (field(10, 16), field(16, 24))
}

/// Split the raw SMBIOS structure table into one blob per structure (formatted
/// area plus its string section ending in a double NUL), the way QEMU's
/// `-smbios file=` wants them. The end-of-table marker (type 127) is dropped.
/// Stops at the first malformed structure; never panics.
pub fn split_dmi(blob: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![];
    let mut off = 0usize;
    while off + 4 <= blob.len() {
        let (ty, len) = (blob[off], blob[off + 1] as usize);
        if ty == 127 || len < 4 || off + len > blob.len() {
            break;
        }
        // String section: ends at the first double NUL at or after the formatted area.
        let mut end = off + len;
        loop {
            if end + 2 > blob.len() {
                return out;
            }
            if blob[end] == 0 && blob[end + 1] == 0 {
                end += 2;
                break;
            }
            end += 1;
        }
        out.push(blob[off..end].to_vec());
        off = end;
    }
    out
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
    fn trailing_nuls_are_dropped() {
        // This board's FACP: OEM table id "A M I " padded with two NULs.
        let mut h = header();
        h[16..24].copy_from_slice(b"A M I \0\0");
        assert_eq!(host_acpi_ids(&h).1, "A M I ");
        h[16..24].copy_from_slice(&[0; 8]);
        assert_eq!(host_acpi_ids(&h).1, "");
    }

    #[test]
    fn short_table_gives_empty() {
        assert_eq!(host_acpi_ids(&[0u8; 12]), (String::new(), String::new()));
    }

    fn structure(ty: u8, strings: &[&str]) -> Vec<u8> {
        let mut v = vec![ty, 6, 0, 0, 1, 2];
        if strings.is_empty() {
            v.extend([0, 0]);
        } else {
            for s in strings {
                v.extend(s.as_bytes());
                v.push(0);
            }
            v.push(0);
        }
        v
    }

    #[test]
    fn split_dmi_structures() {
        let parts = [structure(0, &[]), structure(1, &["Acme", "Box"]), structure(4, &["CPU0"]), structure(4, &["CPU1"]), structure(127, &[])];
        let blob: Vec<u8> = parts.iter().flatten().copied().collect();
        let got = split_dmi(&blob);
        assert_eq!(got.len(), 4);
        for i in 0..4 {
            assert_eq!(got[i], parts[i]);
        }
    }

    #[test]
    fn split_dmi_malformed_does_not_panic() {
        assert!(split_dmi(&[]).is_empty());
        assert!(split_dmi(&[1, 0, 0, 0, 0, 0]).is_empty()); // length < 4
        assert!(split_dmi(&[1, 200, 0, 0]).is_empty()); // length past the end
        let mut b = structure(0, &[]);
        b.extend([4, 6, 0, 0, 1, 2, b'x']); // unterminated strings
        assert_eq!(split_dmi(&b).len(), 1);
    }
}
