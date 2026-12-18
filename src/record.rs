use crate::error::Error;

pub const RECORD_HEADER_LEN: usize = 17;
pub const MAX_KEY_LEN: usize = 4 * 1024;
pub const MAX_VALUE_LEN: usize = 64 * 1024;
pub const MAX_RECORD_LEN: usize = RECORD_HEADER_LEN + MAX_KEY_LEN + MAX_VALUE_LEN;

/// Record kinds. A table entry uses the same ones (C3-1).
pub(crate) const PUT: u8 = 1;
pub(crate) const DELETE: u8 = 2;

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Op {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}
#[derive(Debug, Eq, PartialEq, Clone)]
pub struct Record {
    pub sequence: u64,
    pub op: Op,
}
impl Record {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let (kind, key, value): (u8, &[u8], &[u8]) = match &self.op {
            Op::Put { key, value } => (PUT, key, value),
            Op::Delete { key } => (DELETE, key, &[]),
        };
        if key.len() > MAX_KEY_LEN {
            return Err(Error::KeyTooLarge(key.len()));
        }
        if value.len() > MAX_VALUE_LEN {
            return Err(Error::ValueTooLarge(value.len()));
        }
        let mut res = Vec::with_capacity(RECORD_HEADER_LEN + key.len() + value.len());
        res.extend_from_slice(&self.sequence.to_le_bytes());
        res.push(kind);
        res.extend_from_slice(&(key.len() as u32).to_le_bytes());
        res.extend_from_slice(&(value.len() as u32).to_le_bytes());
        res.extend_from_slice(key);
        res.extend_from_slice(value);
        Ok(res)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let (seq, rest) = bytes
            .split_first_chunk::<8>()
            .ok_or(Error::Corruption("truncated record"))?;
        let sequence = u64::from_le_bytes(*seq);
        let (&kind, rest) = rest
            .split_first()
            .ok_or(Error::Corruption("truncated record"))?;
        let (key_len_bytes, rest) = rest
            .split_first_chunk::<4>()
            .ok_or(Error::Corruption("truncated record"))?;
        let key_len = u32::from_le_bytes(*key_len_bytes) as usize;
        let (value_len_bytes, rest) = rest
            .split_first_chunk::<4>()
            .ok_or(Error::Corruption("truncated record"))?;
        let value_len = u32::from_le_bytes(*value_len_bytes) as usize;
        if key_len > MAX_KEY_LEN {
            return Err(Error::Corruption("key len too large"));
        }
        if value_len > MAX_VALUE_LEN {
            return Err(Error::Corruption("value len too large"));
        }
        if rest.len() != key_len + value_len {
            return Err(Error::Corruption(
                "corrupted record. total length does not match",
            ));
        }
        let (key, value) = rest.split_at(key_len);
        let op = match kind {
            PUT => Op::Put {
                key: key.to_vec(),
                value: value.to_vec(),
            },
            DELETE if value.is_empty() => Op::Delete { key: key.to_vec() },
            DELETE => return Err(Error::Corruption("delete operation with non-zero value")),
            _ => return Err(Error::Corruption("unknown operation kind")),
        };
        Ok(Record { sequence, op })
    }
}
