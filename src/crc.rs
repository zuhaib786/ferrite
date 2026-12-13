const fn make_crc_table() -> [u32; 256] {
    let mut crc: u32 = 1;
    let mut i: usize = 128;
    let mut table = [0u32; 256];
    while i > 0 {
        if (crc & 1) != 0 {
            crc = (crc >> 1) ^ 0x82F6_3B78;
        } else {
            crc = crc >> 1;
        }
        let mut j: usize = 0;
        while j < 256 {
            table[i + j] = crc ^ table[j];
            j += 2 * i;
        }
        i = i >> 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = make_crc_table();
const CRC_INIT: u32 = 0xFFFF_FFFF;
pub const fn crc32c(data: &[u8]) -> u32 {
    let mut crc: u32 = CRC_INIT;
    let mut i = 0;
    while i < data.len() {
        let index = (crc ^ (data[i] as u32)) & 0xFF;
        crc = (crc >> 8) ^ CRC_TABLE[index as usize];
        i += 1;
    }
    crc ^ CRC_INIT
}
