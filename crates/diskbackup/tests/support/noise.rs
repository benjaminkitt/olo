/// Reproducible bytes that stay about the same size when DiskBackup compresses them.
pub fn noise(n: usize, mut seed: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(n.next_multiple_of(8));
    while bytes.len() < n {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        bytes.extend_from_slice(&seed.to_le_bytes());
    }
    bytes.truncate(n);
    bytes
}
