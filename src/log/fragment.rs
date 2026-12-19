use crate::crc::crc32c;

pub const BLOCK_SIZE: usize = 32 * 1024;
pub const FRAGMENT_HEADER_LEN: usize = 7;
const FULL: u8 = 1;
const FIRST: u8 = 2;
const MIDDLE: u8 = 3;
const LAST: u8 = 4;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum FragmentKind {
    Full,
    First,
    Middle,
    Last,
}
impl FragmentKind {
    fn to_byte(self) -> u8 {
        match self {
            Self::Full => FULL,
            Self::First => FIRST,
            Self::Middle => MIDDLE,
            Self::Last => LAST,
        }
    }
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Fragment<'a> {
    pub kind: FragmentKind,
    pub payload: &'a [u8],
}
impl Fragment<'_> {
    /// Appends this fragment to `out`: checksum, length, kind, payload.
    fn write_to(&self, out: &mut Vec<u8>) {
        let start = out.len();
        let len = u16::try_from(self.payload.len()).expect("a fragment fits in its block");
        out.extend_from_slice(&[0; 4]); // the checksum, filled in below
        out.extend_from_slice(&len.to_le_bytes());
        out.push(self.kind.to_byte());
        out.extend_from_slice(self.payload);
        let crc = crc32c(&out[start + 4..]);
        out[start..start + 4].copy_from_slice(&crc.to_le_bytes());
    }
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum FragmentError {
    Truncated,
    BadLength,
    BadChecksum,
    BadKind,
}

pub fn frame_payload(offset: u64, record: &[u8]) -> Vec<u8> {
    // Where `offset` falls in its block, and how many bytes that block has left.
    let mut at = (offset % BLOCK_SIZE as u64) as usize;
    let room = BLOCK_SIZE - at;
    // At most 6 bytes of trailer, plus a header for each fragment.
    let max_fragments = record.len() / (BLOCK_SIZE - FRAGMENT_HEADER_LEN) + 2;
    let mut res = Vec::with_capacity(
        FRAGMENT_HEADER_LEN - 1 + record.len() + max_fragments * FRAGMENT_HEADER_LEN,
    );
    if room < FRAGMENT_HEADER_LEN {
        // No room for a header: zero-fill the trailer and start at the next block.
        res.resize(room, 0);
        at = 0;
    }
    let mut rest = record;
    let mut first = true;
    loop {
        // Each fragment carries as much of the rest as its block has room for. With exactly
        // 7 bytes left that's nothing, which makes the empty `First` of R6 rule 3.
        let n = rest.len().min(BLOCK_SIZE - at - FRAGMENT_HEADER_LEN);
        let last = n == rest.len();
        let kind = match (first, last) {
            (true, true) => FragmentKind::Full,
            (true, false) => FragmentKind::First,
            (false, false) => FragmentKind::Middle,
            (false, true) => FragmentKind::Last,
        };
        let (payload, after) = rest.split_at(n);
        Fragment { kind, payload }.write_to(&mut res);
        if last {
            // The output ends where the record ends, even mid-block (R6 rule 4).
            return res;
        }
        // Not the last, so this fragment filled its block: the next starts the next block.
        rest = after;
        first = false;
        at = 0;
    }
}

pub fn parse_fragment(block: &[u8], pos: usize) -> Result<Option<Fragment<'_>>, FragmentError> {
    let Some((header, rest)) = block[pos..].split_first_chunk::<FRAGMENT_HEADER_LEN>() else {
        if block.len() == BLOCK_SIZE || pos == block.len() {
            return Ok(None);
        }
        return Err(FragmentError::Truncated);
    };

    // crc32c_sum |Length| Kind |Payload
    let (crc_sum, rest_header) = header
        .split_first_chunk::<4>()
        .ok_or(FragmentError::Truncated)?;
    let crc_sum = u32::from_le_bytes(*crc_sum);
    let (len_bytes, rest_header) = rest_header
        .split_first_chunk::<2>()
        .ok_or(FragmentError::Truncated)?; // err case should never hit
    let length = u16::from_le_bytes(*len_bytes);
    if pos + FRAGMENT_HEADER_LEN + length as usize > BLOCK_SIZE {
        return Err(FragmentError::BadLength);
    }
    if rest.len() < length as usize {
        return Err(FragmentError::Truncated);
    }
    let (kind, _) = rest_header.split_first().ok_or(FragmentError::Truncated)?;
    let fragment_kind = match *kind {
        FULL => FragmentKind::Full,
        FIRST => FragmentKind::First,
        MIDDLE => FragmentKind::Middle,
        LAST => FragmentKind::Last,
        _ => {
            return Err(FragmentError::BadKind);
        }
    };
    if crc32c(&block[pos + 4..pos + FRAGMENT_HEADER_LEN + length as usize]) != crc_sum {
        return Err(FragmentError::BadChecksum);
    }
    let payload = &rest[0..length as usize];
    Ok(Some(Fragment {
        kind: fragment_kind,
        payload,
    }))
}
