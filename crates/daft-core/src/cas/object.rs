use super::error::CasError;
use super::id::ObjectId;
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectType {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl ObjectType {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
            Self::Tag => "tag",
        }
    }

    pub fn parse(s: &str) -> Result<Self, CasError> {
        match s {
            "blob" => Ok(Self::Blob),
            "tree" => Ok(Self::Tree),
            "commit" => Ok(Self::Commit),
            "tag" => Ok(Self::Tag),
            other => Err(CasError::UnknownObjectType(other.to_string())),
        }
    }
}

impl fmt::Display for ObjectType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Strictly parse an ASCII canonical object size string (digits only, no '+' sign,
/// and no leading zeroes except `"0"`).
pub(crate) fn parse_canonical_size(size_str: &str) -> Result<usize, CasError> {
    if size_str.is_empty() || !size_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CasError::InvalidHeader(format!(
            "header size '{}' must contain only ASCII digits",
            size_str
        )));
    }
    if size_str.len() > 1 && size_str.starts_with('0') {
        return Err(CasError::InvalidHeader(format!(
            "header size '{}' cannot have leading zeroes",
            size_str
        )));
    }
    size_str
        .parse::<usize>()
        .map_err(|e| CasError::InvalidHeader(format!("header size is not a valid integer: {e}")))
}

/// Parse a NUL-terminated framing header (`<type> <size>\0`) into `(ObjectType, declared_size)`.
pub(crate) fn parse_header_bytes(header_with_null: &[u8]) -> Result<(ObjectType, usize), CasError> {
    if header_with_null.last() != Some(&0) {
        return Err(CasError::InvalidHeader(
            "missing null byte terminator in envelope header".into(),
        ));
    }
    let header = &header_with_null[..header_with_null.len() - 1];
    let space_pos = header.iter().position(|&b| b == b' ').ok_or_else(|| {
        CasError::InvalidHeader("missing space delimiter in envelope header".into())
    })?;

    let type_str = std::str::from_utf8(&header[..space_pos])
        .map_err(|e| CasError::InvalidHeader(format!("header type contains invalid UTF-8: {e}")))?;
    let object_type = ObjectType::parse(type_str)?;

    let size_str = std::str::from_utf8(&header[space_pos + 1..])
        .map_err(|e| CasError::InvalidHeader(format!("header size contains invalid UTF-8: {e}")))?;
    let declared_size = parse_canonical_size(size_str)?;

    Ok((object_type, declared_size))
}

/// In-memory representation of an uncompressed CAS object with envelope metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawObject {
    pub object_type: ObjectType,
    pub data: Vec<u8>,
}

impl RawObject {
    pub fn new(object_type: ObjectType, data: Vec<u8>) -> Self {
        Self { object_type, data }
    }

    pub fn blob(data: Vec<u8>) -> Self {
        Self::new(ObjectType::Blob, data)
    }

    pub fn tree(data: Vec<u8>) -> Self {
        Self::new(ObjectType::Tree, data)
    }

    pub fn commit(data: Vec<u8>) -> Self {
        Self::new(ObjectType::Commit, data)
    }

    pub fn tag(data: Vec<u8>) -> Self {
        Self::new(ObjectType::Tag, data)
    }

    /// Produce the uncompressed framed byte envelope: `<type> <size>\0<payload>`
    pub fn framed_bytes(&self) -> Vec<u8> {
        let header = format!("{} {}\0", self.object_type.as_str(), self.data.len());
        let mut framed = Vec::with_capacity(header.len() + self.data.len());
        framed.extend_from_slice(header.as_bytes());
        framed.extend_from_slice(&self.data);
        framed
    }

    /// Compute the cryptographic SHA-256 ObjectId by streaming header + payload directly
    /// into the SHA-256 hasher with zero payload allocation or copying.
    pub fn compute_id(&self) -> ObjectId {
        let mut header_buf = [0u8; 32];
        let mut cursor = std::io::Cursor::new(&mut header_buf[..]);
        let _ = write!(
            &mut cursor,
            "{} {}\0",
            self.object_type.as_str(),
            self.data.len()
        );
        let header_len = cursor.position() as usize;

        let mut hasher = Sha256::new();
        hasher.update(&header_buf[..header_len]);
        hasher.update(&self.data);
        ObjectId::from_bytes(hasher.finalize().into())
    }

    /// Parse an uncompressed framed byte slice into a RawObject.
    pub fn parse_framed(bytes: &[u8]) -> Result<Self, CasError> {
        let null_pos = bytes.iter().position(|&b| b == 0).ok_or_else(|| {
            CasError::InvalidHeader("missing null byte terminator in envelope header".into())
        })?;

        let (object_type, declared_size) = parse_header_bytes(&bytes[..=null_pos])?;

        let payload = &bytes[null_pos + 1..];
        if payload.len() != declared_size {
            return Err(CasError::SizeMismatch {
                declared: declared_size,
                actual: payload.len(),
            });
        }

        Ok(Self {
            object_type,
            data: payload.to_vec(),
        })
    }
}
