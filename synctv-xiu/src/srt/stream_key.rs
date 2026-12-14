use std::{error::Error, fmt};

/// Why a stream path is not `<app>/<stream>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKeyError {
    /// The path has no `/` between its two parts.
    InvalidFormat,
    /// A part is empty, a dot path, or longer than 255 bytes.
    InvalidSegment,
    /// A part carries a control character, whitespace, or a delimiter.
    InvalidCharacter,
}

impl fmt::Display for StreamKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFormat => {
                f.write_str("invalid stream path format, expected <app>/<stream>")
            }
            Self::InvalidSegment => f.write_str("invalid stream segment"),
            Self::InvalidCharacter => f.write_str("illegal character in stream key"),
        }
    }
}

impl Error for StreamKeyError {}

/// The identifier of a stream in a protocol that names it `<app>/<stream>`.
/// Neither part may carry a delimiter or a path that leaves its directory.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct StreamKey {
    app: String,
    stream: String,
}

impl StreamKey {
    pub fn new(app: &str, stream: &str) -> Result<Self, StreamKeyError> {
        Self::check_segment(app)?;
        Self::check_segment(stream)?;
        Ok(Self {
            app: app.to_string(),
            stream: stream.to_string(),
        })
    }

    pub fn from_path(path: &str) -> Result<Self, StreamKeyError> {
        let (app, stream) = path
            .trim_matches('/')
            .split_once('/')
            .ok_or(StreamKeyError::InvalidFormat)?;
        Self::new(app, stream)
    }

    fn check_segment(seg: &str) -> Result<(), StreamKeyError> {
        if seg.is_empty() || seg.len() > 255 || seg == "." || seg == ".." {
            return Err(StreamKeyError::InvalidSegment);
        }
        if seg.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '%')
        }) {
            return Err(StreamKeyError::InvalidCharacter);
        }
        Ok(())
    }

    #[inline]
    pub fn app(&self) -> &str {
        &self.app
    }

    #[inline]
    pub fn stream(&self) -> &str {
        &self.stream
    }
}

impl fmt::Display for StreamKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.app, self.stream)
    }
}
