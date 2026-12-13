use std::fmt;
use std::io;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Header(HeaderError),
    Corruption(&'static str),
    KeyTooLarge(usize),
    ValueTooLarge(usize),
    Poisoned,
    OutcomeUnknown(io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderError {
    Truncated,
    BadMagic,
    UnsupportedVersion(u16),
}

impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "HeaderError, unexpected EOF"),
            Self::BadMagic => write!(f, "HeaderError, bad magic"),
            Self::UnsupportedVersion(v) => write!(f, "HeaderError, unsupported version: {}", v),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Header(e) => e.fmt(f),
            Self::Corruption(s) => write!(f, "corruption error: {}", s),
            Self::ValueTooLarge(val) => write!(f, "record value too large: {}", val),
            Self::KeyTooLarge(val) => write!(f, "record key too large: {}", val),
            Self::Poisoned => write!(f, "file poisoned"),
            Self::OutcomeUnknown(e) => write!(f, "outcome unknown: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
impl From<HeaderError> for Error {
    fn from(e: HeaderError) -> Self {
        Error::Header(e)
    }
}
