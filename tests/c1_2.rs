//! C1-2: the WAL format. CRC32C, records, fragments and blocks.
//!
//! Spec: `exercises/c1-2.md`. Run with `cargo test --test c1_2`.
//! The API comes from the crate root, and the internals from their modules. Nothing here
//! touches a file: the format is pure functions over bytes, and C1-3 puts them behind `Storage`.

use std::fmt::Debug;

use ferrite::crc::crc32c;
use ferrite::header::HEADER_LEN;
use ferrite::log::fragment::{
    BLOCK_SIZE, FRAGMENT_HEADER_LEN, Fragment, FragmentError, FragmentKind, frame_payload,
    parse_fragment,
};
use ferrite::record::{MAX_RECORD_LEN, Op, RECORD_HEADER_LEN, Record};
use ferrite::{Error, MAX_KEY_LEN, MAX_VALUE_LEN};

// ---------------------------------------------------------------------------
// Helpers

/// xorshift64*: deterministic, so every run sees the same "random" bytes.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A number in `0..n`.
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_u64() as u8).collect()
    }
}

fn put(sequence: u64, key: &[u8], value: &[u8]) -> Record {
    Record {
        sequence,
        op: Op::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        },
    }
}

fn delete(sequence: u64, key: &[u8]) -> Record {
    Record {
        sequence,
        op: Op::Delete { key: key.to_vec() },
    }
}

fn assert_corruption<T: Debug>(result: Result<T, Error>, case: &str) {
    if !matches!(result, Err(Error::Corruption(_))) {
        panic!("{case}: expected Err(Error::Corruption(_)), got {result:?}");
    }
}

/// Record bytes built by hand, so a test can write kinds and lengths `encode` never would.
fn raw_record(kind: u8, key_len: u32, value_len: u32, body: &[u8]) -> Vec<u8> {
    let mut bytes = 42u64.to_le_bytes().to_vec();
    bytes.push(kind);
    bytes.extend_from_slice(&key_len.to_le_bytes());
    bytes.extend_from_slice(&value_len.to_le_bytes());
    bytes.extend_from_slice(body);
    bytes
}

// Fragment kinds as they appear on disk (R5).
const FULL: u8 = 1;
const FIRST: u8 = 2;
const MIDDLE: u8 = 3;
const LAST: u8 = 4;

/// One fragment, built by hand from R5: checksum | length | kind | payload, with the checksum
/// over the length, the kind and the payload.
fn fragment(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; 4];
    bytes.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_le_bytes());
    bytes.push(kind);
    bytes.extend_from_slice(payload);
    let crc = crc32c(&bytes[4..]);
    bytes[..4].copy_from_slice(&crc.to_le_bytes());
    bytes
}

/// A block holding `bytes` at `pos` and zeros before them. `full` pads it with zeros to
/// `BLOCK_SIZE`; otherwise it ends where `bytes` ends, like the last block of a file.
fn block_with(pos: usize, bytes: &[u8], full: bool) -> Vec<u8> {
    let mut block = vec![0; pos];
    block.extend_from_slice(bytes);
    if full {
        assert!(block.len() <= BLOCK_SIZE);
        block.resize(BLOCK_SIZE, 0);
    }
    block
}

/// Checks `frame_record(offset, record)`'s output against R5 and R6 byte by byte, without using
/// `parse_fragment`: the trailer, each fragment's checksum, no fragment crossing a block
/// boundary, every fragment but the last filling its block, and the order of kinds.
/// Returns each fragment's kind and payload length.
fn check_framed(offset: u64, record: &[u8], out: &[u8]) -> Vec<(u8, usize)> {
    let case = format!("frame_record({offset}, {} bytes)", record.len());
    let mut at = (offset % BLOCK_SIZE as u64) as usize; // position in the current block
    let mut i = 0; // position in `out`
    let room = BLOCK_SIZE - at;
    if room < FRAGMENT_HEADER_LEN {
        assert!(
            out.len() >= room && out[..room].iter().all(|&b| b == 0),
            "{case}: {room} bytes are left in the block, so the output must start with {room} zeros"
        );
        i = room;
        at = 0;
    }
    let mut fragments = Vec::new();
    let mut payload = Vec::new();
    while i < out.len() {
        let n = fragments.len();
        assert!(
            BLOCK_SIZE - at >= FRAGMENT_HEADER_LEN,
            "{case}: fragment {n} starts {} bytes before the block's end, too few for its header",
            BLOCK_SIZE - at
        );
        let header = out
            .get(i..i + FRAGMENT_HEADER_LEN)
            .unwrap_or_else(|| panic!("{case}: the output ends inside fragment {n}'s header"));
        let len = u16::from_le_bytes([header[4], header[5]]) as usize;
        let end = i + FRAGMENT_HEADER_LEN + len;
        assert!(
            end <= out.len(),
            "{case}: the output ends inside fragment {n}'s payload"
        );
        assert!(
            at + FRAGMENT_HEADER_LEN + len <= BLOCK_SIZE,
            "{case}: fragment {n} crosses a block boundary"
        );
        let stored = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        assert_eq!(
            stored,
            crc32c(&out[i + 4..end]),
            "{case}: fragment {n}'s checksum isn't the CRC32C of its length, kind and payload"
        );
        fragments.push((header[6], len));
        payload.extend_from_slice(&out[i + FRAGMENT_HEADER_LEN..end]);
        at += FRAGMENT_HEADER_LEN + len;
        i = end;
        if i < out.len() {
            assert_eq!(
                at, BLOCK_SIZE,
                "{case}: fragment {n} isn't the last, so it must fill its block"
            );
            at = 0;
        }
    }
    assert!(
        payload == record,
        "{case}: the fragments' payloads don't add up to the record"
    );
    let kinds: Vec<u8> = fragments.iter().map(|&(kind, _)| kind).collect();
    let in_order = match kinds.as_slice() {
        [FULL] => true,
        [FIRST, middles @ .., LAST] => middles.iter().all(|&k| k == MIDDLE),
        _ => false,
    };
    assert!(
        in_order,
        "{case}: fragment kinds {kinds:?}, expected [1] or [2, 3, ..., 3, 4]"
    );
    fragments
}

/// Frames `record` at the end of `log`, checks the framing, and appends it, as C1-3's writer
/// will.
fn append(log: &mut Vec<u8>, record: &[u8]) {
    let offset = log.len() as u64;
    let out = frame_payload(offset, record);
    check_framed(offset, record, &out);
    log.extend_from_slice(&out);
}

/// A new log image: `HEADER_LEN` bytes standing in for the file header. Fragments start after it.
fn new_log() -> Vec<u8> {
    vec![0xEE; HEADER_LEN]
}

/// Splits a log into blocks, parses every fragment with `parse_fragment`, and joins fragments
/// into records. Panics on any error: these logs were written whole, so nothing in them is torn.
/// C1-3's recovery is this loop plus the hard part, deciding what an error means.
fn read_log(log: &[u8]) -> Vec<Vec<u8>> {
    let mut records = Vec::new();
    let mut partial: Option<Vec<u8>> = None;
    for (index, block) in log.chunks(BLOCK_SIZE).enumerate() {
        let mut pos = if index == 0 { HEADER_LEN } else { 0 };
        while let Some(f) = parse_fragment(block, pos)
            .unwrap_or_else(|e| panic!("block {index}, position {pos}: {e:?}"))
        {
            pos += FRAGMENT_HEADER_LEN + f.payload.len();
            match f.kind {
                FragmentKind::Full => {
                    assert!(partial.is_none(), "block {index}: Full inside a record");
                    records.push(f.payload.to_vec());
                }
                FragmentKind::First => {
                    assert!(partial.is_none(), "block {index}: First inside a record");
                    partial = Some(f.payload.to_vec());
                }
                FragmentKind::Middle => partial
                    .as_mut()
                    .unwrap_or_else(|| panic!("block {index}: Middle without a First"))
                    .extend_from_slice(f.payload),
                FragmentKind::Last => {
                    let mut record = partial
                        .take()
                        .unwrap_or_else(|| panic!("block {index}: Last without a First"));
                    record.extend_from_slice(f.payload);
                    records.push(record);
                }
            }
        }
    }
    assert!(partial.is_none(), "the log ends inside a record");
    records
}

/// Parses at `pos` and checks that a fragment, if one comes back, lies inside the block.
fn check_parse(block: &[u8], pos: usize) {
    if let Ok(Some(f)) = parse_fragment(block, pos) {
        assert!(
            pos + FRAGMENT_HEADER_LEN + f.payload.len() <= block.len(),
            "a fragment at {pos} runs past the end of a {}-byte block",
            block.len()
        );
    }
}

// ---------------------------------------------------------------------------
// R1. CRC32C

#[test]
fn r1_crc32c_check_value() {
    // CRC-32C's standard check value, and the empty input.
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c(b""), 0);
}

#[test]
fn r1_crc32c_rfc3720_vectors() {
    // RFC 3720 (iSCSI), appendix B.4.
    let ascending: Vec<u8> = (0..32).collect();
    let descending: Vec<u8> = (0..32).rev().collect();
    assert_eq!(crc32c(&[0x00; 32]), 0x8A91_36AA);
    assert_eq!(crc32c(&[0xFF; 32]), 0x62A8_AB43);
    assert_eq!(crc32c(&ascending), 0x46DD_794E);
    assert_eq!(crc32c(&descending), 0x113F_DB5C);
}

#[test]
fn r1_crc32c_sees_every_bit() {
    // A CRC changes when any single bit does. An implementation that skips a byte fails here.
    let data: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37)).collect();
    let base = crc32c(&data);
    for bit in 0..data.len() * 8 {
        let mut flipped = data.clone();
        flipped[bit / 8] ^= 1 << (bit % 8);
        assert_ne!(
            crc32c(&flipped),
            base,
            "flipping bit {bit} left the CRC unchanged"
        );
    }
}

// ---------------------------------------------------------------------------
// R2. Records

#[test]
fn r2_put_layout() {
    let bytes = put(0x0102_0304_0506_0708, b"key", b"value")
        .encode()
        .unwrap();
    let mut expected = Vec::new();
    expected.extend_from_slice(&[8, 7, 6, 5, 4, 3, 2, 1]); // sequence, u64 LE
    expected.push(1); // kind: Put
    expected.extend_from_slice(&[3, 0, 0, 0]); // key_len, u32 LE
    expected.extend_from_slice(&[5, 0, 0, 0]); // value_len, u32 LE
    expected.extend_from_slice(b"keyvalue");
    assert_eq!(bytes, expected);
    assert_eq!(RECORD_HEADER_LEN, 17);
}

#[test]
fn r2_delete_layout() {
    let bytes = delete(u64::MAX - 1, b"key").encode().unwrap();
    let mut expected = Vec::new();
    expected.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]); // sequence
    expected.push(2); // kind: Delete
    expected.extend_from_slice(&[3, 0, 0, 0]); // key_len
    expected.extend_from_slice(&[0, 0, 0, 0]); // value_len: a Delete has no value
    expected.extend_from_slice(b"key");
    assert_eq!(bytes, expected);
}

#[test]
fn r2_decode_inverts_encode() {
    let records = [
        put(0, b"", b""),
        put(1, b"key", b"value"),
        put(u64::MAX, &[0xFF; 300], &[0; 1000]),
        put(5, &[b'k'; MAX_KEY_LEN], &[b'v'; MAX_VALUE_LEN]),
        delete(7, b"key"),
        delete(8, b""),
    ];
    for (i, record) in records.iter().enumerate() {
        let bytes = record.encode().unwrap();
        match Record::decode(&bytes) {
            Ok(decoded) => assert!(decoded == *record, "record {i}: decode(encode(r)) isn't r"),
            Err(e) => panic!("record {i}: decode(encode(r)) failed: {e:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// R3. Limits

#[test]
fn r3_limits() {
    assert_eq!(MAX_KEY_LEN, 4 * 1024);
    assert_eq!(MAX_VALUE_LEN, 64 * 1024);
    assert_eq!(
        MAX_RECORD_LEN,
        RECORD_HEADER_LEN + MAX_KEY_LEN + MAX_VALUE_LEN
    );
}

#[test]
fn r3_encode_accepts_the_limits() {
    let bytes = put(1, &[b'k'; MAX_KEY_LEN], &[b'v'; MAX_VALUE_LEN])
        .encode()
        .unwrap();
    assert_eq!(bytes.len(), MAX_RECORD_LEN);
    delete(2, &[b'k'; MAX_KEY_LEN]).encode().unwrap();
}

#[test]
fn r3_encode_rejects_a_long_key() {
    let key = [b'k'; MAX_KEY_LEN + 1];
    for record in [put(1, &key, b"v"), delete(2, &key)] {
        match record.encode() {
            Err(Error::KeyTooLarge(len)) => assert_eq!(len, MAX_KEY_LEN + 1),
            other => panic!("expected Err(Error::KeyTooLarge(_)), got {other:?}"),
        }
    }
}

#[test]
fn r3_encode_rejects_a_long_value() {
    match put(1, b"k", &[b'v'; MAX_VALUE_LEN + 1]).encode() {
        Err(Error::ValueTooLarge(len)) => assert_eq!(len, MAX_VALUE_LEN + 1),
        other => panic!("expected Err(Error::ValueTooLarge(_)), got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// R4. Decoding

#[test]
fn r4_decode_rejects_every_prefix() {
    let bytes = put(9, b"key", b"value").encode().unwrap();
    for len in 0..bytes.len() {
        assert_corruption(
            Record::decode(&bytes[..len]),
            &format!("the first {len} of {} bytes", bytes.len()),
        );
    }
}

#[test]
fn r4_decode_rejects_trailing_bytes() {
    let mut bytes = put(9, b"key", b"value").encode().unwrap();
    bytes.push(0);
    assert_corruption(Record::decode(&bytes), "one byte more than the lengths say");
}

#[test]
fn r4_decode_rejects_unknown_kinds() {
    for kind in [0, 3, 255] {
        assert_corruption(
            Record::decode(&raw_record(kind, 3, 0, b"key")),
            &format!("kind {kind}"),
        );
    }
}

#[test]
fn r4_decode_rejects_a_delete_with_a_value() {
    assert_corruption(
        Record::decode(&raw_record(2, 3, 1, b"keyv")),
        "a Delete with a 1-byte value",
    );
}

#[test]
fn r4_decode_rejects_lengths_over_the_limits() {
    // The lengths match the bytes present; only the limits are broken. encode never writes these.
    let key_len = u32::try_from(MAX_KEY_LEN + 1).unwrap();
    let value_len = u32::try_from(MAX_VALUE_LEN + 1).unwrap();
    assert_corruption(
        Record::decode(&raw_record(1, key_len, 0, &[b'k'; MAX_KEY_LEN + 1])),
        "a key one byte over MAX_KEY_LEN",
    );
    assert_corruption(
        Record::decode(&raw_record(1, 0, value_len, &[b'v'; MAX_VALUE_LEN + 1])),
        "a value one byte over MAX_VALUE_LEN",
    );
}

#[test]
fn r4_decode_survives_huge_lengths() {
    // Lengths near u32::MAX with three bytes behind them. Adding them as u32s overflows, and
    // overflow panics in a debug build; slicing by them panics too.
    let cases = [
        (u32::MAX, 0),
        (0, u32::MAX),
        (u32::MAX, u32::MAX),
        (u32::MAX, 1),
        (1 << 31, 1 << 31),
    ];
    for (key_len, value_len) in cases {
        assert_corruption(
            Record::decode(&raw_record(1, key_len, value_len, b"abc")),
            &format!("key_len {key_len}, value_len {value_len}"),
        );
    }
}

#[test]
fn r4_decode_accepts_only_what_encode_writes() {
    // Valid records with a few bytes changed, cut short or extended, and plain junk. Whatever
    // decode accepts must encode back to exactly the same bytes.
    let mut rng = Rng(0x5EED);
    let valid = [
        put(7, b"key", b"value").encode().unwrap(),
        delete(8, b"k").encode().unwrap(),
        put(9, b"", b"").encode().unwrap(),
    ];
    for _ in 0..20_000 {
        let mut bytes = if rng.below(4) == 0 {
            let len = rng.below(64);
            rng.bytes(len)
        } else {
            valid[rng.below(valid.len())].clone()
        };
        for _ in 0..1 + rng.below(3) {
            if !bytes.is_empty() {
                let i = rng.below(bytes.len());
                bytes[i] = rng.next_u64() as u8;
            }
        }
        match rng.below(4) {
            0 => bytes.truncate(rng.below(bytes.len() + 1)),
            1 => bytes.push(rng.next_u64() as u8),
            _ => {}
        }
        if let Ok(record) = Record::decode(&bytes) {
            let again = record.encode().unwrap();
            assert_eq!(
                again, bytes,
                "decode accepted bytes that encode differently"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// R5. The fragment frame

#[test]
fn r5_frame_layout() {
    assert_eq!(BLOCK_SIZE, 32 * 1024);
    assert_eq!(FRAGMENT_HEADER_LEN, 7);
    // Right after the file header there's room, so one Full fragment. The checksum is
    // CRC32C([14, 0, 1] ++ payload), computed independently of any code in this repo.
    let out = frame_payload(HEADER_LEN as u64, b"hello, ferrite");
    let mut expected = Vec::new();
    expected.extend_from_slice(&[0x21, 0x8A, 0xD1, 0x84]); // checksum 0x84D1_8A21, u32 LE
    expected.extend_from_slice(&[14, 0]); // length, u16 LE
    expected.push(1); // kind: Full
    expected.extend_from_slice(b"hello, ferrite");
    assert_eq!(out, expected);
}

// ---------------------------------------------------------------------------
// R6. Framing a record

#[test]
fn r6_a_large_record_is_split_across_blocks() {
    let record = Rng(1).bytes(MAX_RECORD_LEN);
    let offset = HEADER_LEN as u64;
    let out = frame_payload(offset, &record);
    let first = BLOCK_SIZE - HEADER_LEN - FRAGMENT_HEADER_LEN; // the rest of block 0
    let middle = BLOCK_SIZE - FRAGMENT_HEADER_LEN; // all of block 1
    let last = MAX_RECORD_LEN - first - middle;
    assert_eq!(
        check_framed(offset, &record, &out),
        [(FIRST, first), (MIDDLE, middle), (LAST, last)]
    );
}

#[test]
fn r6_fewer_than_seven_bytes_left_are_a_zero_trailer() {
    for left in 1..FRAGMENT_HEADER_LEN {
        for block in [1, 2, 6] {
            let offset = (block * BLOCK_SIZE - left) as u64;
            let out = frame_payload(offset, b"payload");
            // check_framed checks the zeros; here, that the fragment follows right after them.
            assert_eq!(check_framed(offset, b"payload", &out), [(FULL, 7)]);
            assert_eq!(out.len(), left + FRAGMENT_HEADER_LEN + 7);
        }
    }
}

#[test]
fn r6_seven_or_eight_bytes_left_start_a_first_fragment() {
    // Exactly 7 left: an empty First fills the block (LevelDB's rule). With 8, it carries 1 byte.
    let offset = (BLOCK_SIZE - 7) as u64;
    let out = frame_payload(offset, b"payload");
    assert_eq!(
        check_framed(offset, b"payload", &out),
        [(FIRST, 0), (LAST, 7)]
    );
    let offset = (2 * BLOCK_SIZE - 8) as u64;
    let out = frame_payload(offset, b"payload");
    assert_eq!(
        check_framed(offset, b"payload", &out),
        [(FIRST, 1), (LAST, 6)]
    );
}

#[test]
fn r6_a_record_can_end_exactly_at_a_block_boundary() {
    let offset = HEADER_LEN as u64;
    let fits = vec![7; BLOCK_SIZE - HEADER_LEN - FRAGMENT_HEADER_LEN];
    let out = frame_payload(offset, &fits);
    assert_eq!(check_framed(offset, &fits, &out), [(FULL, fits.len())]);
    assert_eq!(HEADER_LEN + out.len(), BLOCK_SIZE);

    // The next record starts the next block, with no trailer.
    let out = frame_payload(BLOCK_SIZE as u64, b"next");
    assert_eq!(check_framed(BLOCK_SIZE as u64, b"next", &out), [(FULL, 4)]);
    assert_eq!(out.len(), FRAGMENT_HEADER_LEN + 4);

    // One byte more, and the record spills into the next block.
    let spills = vec![7; fits.len() + 1];
    let out = frame_payload(offset, &spills);
    assert_eq!(
        check_framed(offset, &spills, &out),
        [(FIRST, fits.len()), (LAST, 1)]
    );
}

#[test]
fn r6_every_offset_and_size() {
    let sizes = [
        1,
        7,
        8,
        17,
        1000,
        BLOCK_SIZE - 14,
        BLOCK_SIZE - 8,
        BLOCK_SIZE - 7,
        BLOCK_SIZE - 6,
        BLOCK_SIZE,
        BLOCK_SIZE + 1,
        2 * BLOCK_SIZE - 14,
        MAX_RECORD_LEN,
    ];
    let record = Rng(2).bytes(MAX_RECORD_LEN);
    for block in [0, 1, 4] {
        for d in [0, 1, 5, 6, 7, 8, 9, 13, 14, 15, 100] {
            for offset in [block * BLOCK_SIZE + d, (block + 1) * BLOCK_SIZE - d] {
                for size in sizes {
                    let offset = offset as u64;
                    check_framed(
                        offset,
                        &record[..size],
                        &frame_payload(offset, &record[..size]),
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// R7. Parsing a fragment

#[test]
fn r7_parse_reads_a_fragment() {
    // The bytes from r5_frame_layout, right after the file header in block 0.
    let mut golden = vec![0x21, 0x8A, 0xD1, 0x84, 14, 0, 1];
    golden.extend_from_slice(b"hello, ferrite");
    let mut block = new_log();
    block.extend_from_slice(&golden);
    assert_eq!(
        parse_fragment(&block, HEADER_LEN),
        Ok(Some(Fragment {
            kind: FragmentKind::Full,
            payload: b"hello, ferrite",
        }))
    );
    // That's where the data ends.
    assert_eq!(parse_fragment(&block, block.len()), Ok(None));

    // Each kind byte gives its kind.
    let kinds = [
        (FULL, FragmentKind::Full),
        (FIRST, FragmentKind::First),
        (MIDDLE, FragmentKind::Middle),
        (LAST, FragmentKind::Last),
    ];
    for (byte, kind) in kinds {
        let block = block_with(0, &fragment(byte, b"abc"), false);
        assert_eq!(
            parse_fragment(&block, 0),
            Ok(Some(Fragment {
                kind,
                payload: b"abc"
            }))
        );
    }
}

#[test]
fn r7_parse_reads_back_what_frame_wrote() {
    // Records sized so that one ends 0 to 8 bytes before a block boundary, then one that starts
    // there (a trailer, an empty First, a 1-byte First), then one that spans blocks.
    let mut rng = Rng(3);
    let mut log = new_log();
    let mut records = Vec::new();
    for left in 0..=8 {
        while BLOCK_SIZE - log.len() % BLOCK_SIZE <= FRAGMENT_HEADER_LEN + left {
            let filler = rng.bytes(1000);
            append(&mut log, &filler);
            records.push(filler);
        }
        let room = BLOCK_SIZE - log.len() % BLOCK_SIZE;
        let ends_early = rng.bytes(room - FRAGMENT_HEADER_LEN - left);
        append(&mut log, &ends_early);
        records.push(ends_early);
        assert_eq!((BLOCK_SIZE - log.len() % BLOCK_SIZE) % BLOCK_SIZE, left);

        let len = 50 + rng.below(100);
        let starts_late = rng.bytes(len);
        append(&mut log, &starts_late);
        records.push(starts_late);

        let len = 1 + rng.below(3 * BLOCK_SIZE);
        let spans = rng.bytes(len);
        append(&mut log, &spans);
        records.push(spans);
    }
    assert!(read_log(&log) == records, "the records read back differ");
}

#[test]
fn r7_records_survive_the_round_trip() {
    let mut rng = Rng(4);
    let mut records = Vec::new();
    for sequence in 1..=300 {
        let key_len = rng.below(64);
        let key = rng.bytes(key_len);
        let value_len = match rng.below(10) {
            0 => rng.below(MAX_VALUE_LEN + 1),
            _ => rng.below(300),
        };
        let value = rng.bytes(value_len);
        if rng.below(10) == 0 {
            records.push(delete(sequence, &key));
        } else {
            records.push(put(sequence, &key, &value));
        }
    }
    let mut log = new_log();
    for record in &records {
        append(&mut log, &record.encode().unwrap());
    }
    let decoded: Vec<Record> = read_log(&log)
        .iter()
        .map(|bytes| Record::decode(bytes).unwrap())
        .collect();
    assert!(decoded == records, "the records read back differ");
}

#[test]
fn r7_the_end_of_a_block() {
    // A full block: fewer than 7 bytes left is a trailer, and so is nothing left.
    let block = vec![0; BLOCK_SIZE];
    for pos in BLOCK_SIZE - 6..=BLOCK_SIZE {
        assert_eq!(parse_fragment(&block, pos), Ok(None), "position {pos}");
    }
    // The last block of a file: the data ends.
    let block = block_with(100, &fragment(FULL, b"abc"), false);
    assert_eq!(parse_fragment(&block, block.len()), Ok(None));
    assert_eq!(parse_fragment(&[], 0), Ok(None));
}

#[test]
fn r7_a_cut_fragment_is_truncated() {
    // The last block of a file, ending inside a fragment's header or payload: a torn append.
    let whole = fragment(FULL, b"a payload of some length");
    for pos in [0, HEADER_LEN, 100] {
        for cut in 1..whole.len() {
            let block = block_with(pos, &whole[..cut], false);
            assert_eq!(
                parse_fragment(&block, pos),
                Err(FragmentError::Truncated),
                "position {pos}, the first {cut} of {} bytes",
                whole.len()
            );
        }
    }
    // The length checks come first (steps 3 and 4), so a cut fragment is Truncated even if its
    // kind is bad too: nothing else in a header is judged before its bytes are known to be there.
    for kind in [0, 5] {
        let whole = fragment(kind, b"a payload of some length");
        let block = block_with(0, &whole[..FRAGMENT_HEADER_LEN + 3], false);
        assert_eq!(
            parse_fragment(&block, 0),
            Err(FragmentError::Truncated),
            "kind {kind}, cut 3 bytes into its payload"
        );
    }
}

#[test]
fn r7_a_length_past_the_block_is_bad() {
    let pos = BLOCK_SIZE - 100;
    // 7 + 93 bytes reach exactly the end of the block.
    let fits = fragment(FULL, &[1; 93]);
    let block = block_with(pos, &fits, true);
    assert!(matches!(parse_fragment(&block, pos), Ok(Some(_))));

    // One more byte would cross the block boundary, which the writer never does. Wherever the
    // data ends, that's BadLength: the length is checked before anything is read by it.
    let mut too_long = fits.clone();
    too_long[4..6].copy_from_slice(&94u16.to_le_bytes());
    for block in [
        block_with(pos, &too_long, true),
        block_with(pos, &too_long, false),
        block_with(pos, &too_long[..50], false),
    ] {
        assert_eq!(
            parse_fragment(&block, pos),
            Err(FragmentError::BadLength),
            "a {}-byte block",
            block.len()
        );
    }

    // A length that fits the block but not the data is a torn append.
    assert_eq!(
        parse_fragment(&block_with(pos, &fits[..50], false), pos),
        Err(FragmentError::Truncated)
    );

    // The largest length a header can hold.
    let mut max = fragment(FULL, b"abc");
    max[4..6].copy_from_slice(&u16::MAX.to_le_bytes());
    assert_eq!(
        parse_fragment(&block_with(0, &max, false), 0),
        Err(FragmentError::BadLength)
    );
}

#[test]
fn r7_a_flipped_bit_is_caught() {
    let whole = fragment(FULL, b"a payload of some length");
    let pos = 1000;
    for byte in 0..whole.len() {
        for bit in 0..8 {
            let mut damaged = whole.clone();
            damaged[byte] ^= 1 << bit;
            let block = block_with(pos, &damaged, true);
            let result = parse_fragment(&block, pos);
            if (4..FRAGMENT_HEADER_LEN).contains(&byte) {
                // A flipped length or kind can fail more than one way; it only has to fail.
                assert!(result.is_err(), "byte {byte}, bit {bit}: got {result:?}");
            } else {
                assert_eq!(
                    result,
                    Err(FragmentError::BadChecksum),
                    "byte {byte}, bit {bit}"
                );
            }
        }
    }
}

#[test]
fn r7_the_checksum_covers_the_length() {
    // LevelDB checksums the kind and the payload only. Here, that checksum is wrong.
    let mut leveldb_style = fragment(FULL, b"payload");
    let crc = crc32c(&leveldb_style[6..]);
    leveldb_style[..4].copy_from_slice(&crc.to_le_bytes());
    assert_eq!(
        parse_fragment(&block_with(0, &leveldb_style, false), 0),
        Err(FragmentError::BadChecksum)
    );
}

#[test]
fn r7_an_unknown_kind_is_bad() {
    // The checksums are right; only the kinds are wrong. 0 is reserved.
    for kind in [0, 5, 255] {
        let block = block_with(0, &fragment(kind, b"abc"), false);
        assert_eq!(
            parse_fragment(&block, 0),
            Err(FragmentError::BadKind),
            "kind {kind}"
        );
    }
}

#[test]
fn r7_zeros_are_never_a_fragment() {
    // What a file can hold after a crash if its length reached the disk before its data did.
    let full = vec![0; BLOCK_SIZE];
    for pos in [0, HEADER_LEN, 1000, BLOCK_SIZE - 7] {
        let result = parse_fragment(&full, pos);
        assert!(result.is_err(), "position {pos}: got {result:?}");
    }
    let short = vec![0; 100];
    for pos in 0..short.len() {
        let result = parse_fragment(&short, pos);
        assert!(result.is_err(), "position {pos}: got {result:?}");
    }
}

#[test]
fn r7_parse_never_panics() {
    let mut rng = Rng(5);

    // Junk in short blocks, at every position.
    for _ in 0..300 {
        let len = rng.below(200);
        let block = rng.bytes(len);
        for pos in 0..=len {
            check_parse(&block, pos);
        }
    }

    // Headers near the end of a block, with lengths from 2 under to 2 over what fits, random
    // kinds, and right or wrong checksums. Each is parsed in the full block and in a short one.
    let mut full = rng.bytes(BLOCK_SIZE);
    for _ in 0..3000 {
        let pos = BLOCK_SIZE - FRAGMENT_HEADER_LEN - rng.below(300);
        let fits = BLOCK_SIZE - pos - FRAGMENT_HEADER_LEN;
        let len = (fits + rng.below(5)).saturating_sub(2);
        let kind = rng.below(6) as u8;
        full[pos + 4..pos + 6].copy_from_slice(&u16::try_from(len).unwrap().to_le_bytes());
        full[pos + 6] = kind;
        let right_checksum = rng.below(2) == 0 && len <= fits;
        if right_checksum {
            let crc = crc32c(&full[pos + 4..pos + FRAGMENT_HEADER_LEN + len]);
            full[pos..pos + 4].copy_from_slice(&crc.to_le_bytes());
        }

        let result = parse_fragment(&full, pos);
        if len > fits {
            assert_eq!(
                result,
                Err(FragmentError::BadLength),
                "length {len}, {fits} fit"
            );
        } else if right_checksum && (1..=4).contains(&kind) {
            let payload_len = result.map(|f| f.map(|f| f.payload.len()));
            assert_eq!(
                payload_len,
                Ok(Some(len)),
                "a valid fragment, {len} of {fits} bytes"
            );
        }
        check_parse(&full, pos);

        let end = pos + rng.below(BLOCK_SIZE - pos);
        check_parse(&full[..end], pos);
    }
}
