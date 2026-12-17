//! A minimal library header for archive format tests. No executable code.
pub(crate) fn native_library_fixture(target: &str) -> Vec<u8> {
    if target.ends_with("apple-darwin") {
        let cpu: u32 = if target.starts_with("aarch64-") {
            0x0100_000c
        } else {
            0x0100_0007
        };
        let mut b = vec![0; 32];
        b[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        b[4..8].copy_from_slice(&cpu.to_le_bytes());
        b[12..16].copy_from_slice(&6u32.to_le_bytes());
        b
    } else {
        let mut b = vec![0; 64];
        b[..6].copy_from_slice(b"\x7fELF\x02\x01");
        b[16] = 3;
        b[18] = if target.starts_with("aarch64-") {
            0xb7
        } else {
            0x3e
        };
        b
    }
}
