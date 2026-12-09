use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tempfile::NamedTempFile;

use super::error::CasError;
use super::id::ObjectId;
use super::object::{parse_header_bytes, ObjectType, RawObject};

/// Maximum uncompressed object payload size (256 MiB) to defend against decompression zip bombs.
pub const MAX_OBJECT_SIZE: usize = 256 * 1024 * 1024;

/// Maximum byte length of the uncompressed `<type> <size>\0` framing header.
const MAX_HEADER_LEN: usize = 64;

/// The Content-Addressable Storage (CAS) engine.
/// Thread-safe, multi-process safe, with atomic writes and lock-free reads.
#[derive(Debug, Clone)]
pub struct ObjectStore {
    root: PathBuf,
    tmp_dir: PathBuf,
}

impl ObjectStore {
    /// Initialize or open an object store at `.dft/objects`.
    /// Creates root and tmp directories if they do not already exist.
    pub fn init(objects_dir: impl AsRef<Path>) -> Result<Self, CasError> {
        let root = objects_dir.as_ref().to_path_buf();
        let tmp_dir = root.join("tmp");

        if !tmp_dir.is_dir() {
            fs::create_dir_all(&tmp_dir).map_err(|e| CasError::Io {
                path: tmp_dir.clone(),
                source: e,
            })?;
        }

        Ok(Self { root, tmp_dir })
    }

    /// Open an existing object store without creating directories (safe on read-only filesystems).
    pub fn open_readonly(objects_dir: impl AsRef<Path>) -> Self {
        let root = objects_dir.as_ref().to_path_buf();
        let tmp_dir = root.join("tmp");
        Self { root, tmp_dir }
    }

    /// Access the root objects path.
    pub fn root_path(&self) -> &Path {
        &self.root
    }

    /// Access the staging temporary directory path.
    pub fn tmp_path(&self) -> &Path {
        &self.tmp_dir
    }

    /// Calculate the canonical on-disk path for an ObjectId: `.dft/objects/xx/yyyy...`
    pub fn object_path(&self, id: &ObjectId) -> PathBuf {
        let (prefix, remainder) = id.fanout_parts();
        self.root.join(prefix).join(remainder)
    }

    /// Check if an object exists in the store without decompressing it.
    /// Fast lock-free existence check.
    pub fn has_object(&self, id: &ObjectId) -> bool {
        self.object_path(id).exists()
    }

    /// Write an uncompressed RawObject into the CAS store.
    ///
    /// Protocol:
    /// 1. Calculate SHA-256 ObjectId by streaming header + payload (zero payload copy).
    /// 2. If object file already exists, return Ok(id) immediately (idempotent write).
    /// 3. Create a unique temporary file inside `.dft/objects/tmp/` (ensures same filesystem).
    /// 4. Stream header + payload directly into zlib deflate into the temporary file.
    /// 5. Call fsync (`sync_all`) and harden permissions (`0o444` on Unix) BEFORE persisting.
    /// 6. Ensure target directory `.dft/objects/xx/` exists.
    /// 7. Atomically link/rename via `persist_noclobber` and fsync the fanout directory.
    pub fn write_raw(&self, obj: &RawObject) -> Result<ObjectId, CasError> {
        let id = obj.compute_id();
        let target_path = self.object_path(&id);

        // Idempotency: if object already exists, avoid duplicate compression and I/O.
        if target_path.exists() {
            return Ok(id);
        }

        // Ensure staging directory exists (supports stores opened via `open_readonly`)
        if !self.tmp_dir.is_dir() {
            fs::create_dir_all(&self.tmp_dir).map_err(|e| CasError::Io {
                path: self.tmp_dir.clone(),
                source: e,
            })?;
        }

        // Step 1: Create unique temporary file on the same filesystem
        let mut temp_file = NamedTempFile::new_in(&self.tmp_dir).map_err(|e| CasError::Io {
            path: self.tmp_dir.clone(),
            source: e,
        })?;

        // Step 2: Stream header + payload directly into zlib encoder (no intermediate envelope copy)
        {
            let mut encoder = ZlibEncoder::new(&mut temp_file, Compression::default());
            let mut header_buf = [0u8; 32];
            let mut cursor = io::Cursor::new(&mut header_buf[..]);
            let _ = write!(
                &mut cursor,
                "{} {}\0",
                obj.object_type.as_str(),
                obj.data.len()
            );
            let header_len = cursor.position() as usize;
            encoder
                .write_all(&header_buf[..header_len])
                .map_err(CasError::Compression)?;
            encoder
                .write_all(&obj.data)
                .map_err(CasError::Compression)?;
            encoder.finish().map_err(CasError::Compression)?;
        }

        // Step 3: Flush OS buffer to disk
        temp_file.as_file().sync_all().map_err(|e| CasError::Io {
            path: temp_file.path().to_path_buf(),
            source: e,
        })?;

        // Step 4: Hardening — set read-only permissions (0o444 on Unix) BEFORE publishing
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = temp_file
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o444));
        }

        // Step 5: Ensure target fanout directory exists
        if let Some(parent) = target_path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent).map_err(|e| CasError::Io {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
            }
        }

        // Step 6: Atomically publish without clobbering existing objects
        match temp_file.persist_noclobber(&target_path) {
            Ok(_) => {
                // Best-effort fsync of fanout parent directory
                if let Some(parent) = target_path.parent() {
                    let _ = File::open(parent).and_then(|d| d.sync_all());
                }
            }
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                // Another writer created the identical content-addressed object concurrently.
            }
            Err(e) => {
                return Err(CasError::PersistFailed {
                    target: target_path,
                    error: e.to_string(),
                });
            }
        }

        Ok(id)
    }

    fn open_object_file(&self, id: &ObjectId) -> Result<(PathBuf, File), CasError> {
        let path = self.object_path(id);
        let file = File::open(&path).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                CasError::ObjectNotFound(*id)
            } else {
                CasError::Io {
                    path: path.clone(),
                    source: e,
                }
            }
        })?;
        Ok((path, file))
    }

    fn read_header_from_reader<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, CasError> {
        let mut header_buf = Vec::with_capacity(32);
        let bytes_read = reader
            .by_ref()
            .take(MAX_HEADER_LEN as u64)
            .read_until(0, &mut header_buf)
            .map_err(CasError::Decompression)?;

        if bytes_read == 0 || header_buf.last() != Some(&0) {
            return Err(CasError::InvalidHeader(
                "missing null byte terminator or header exceeds 64 bytes".into(),
            ));
        }
        Ok(header_buf)
    }

    /// Read only the `<type> <size>\0` framing header of an object without decompressing
    /// the full object payload.
    pub fn read_header(&self, id: &ObjectId) -> Result<(ObjectType, usize), CasError> {
        let (_path, file) = self.open_object_file(id)?;
        let mut reader = BufReader::new(ZlibDecoder::new(file));
        let header_buf = Self::read_header_from_reader(&mut reader)?;
        parse_header_bytes(&header_buf)
    }

    /// Read, decompress (bounded against zip bombs), and SHA-256 verify an object by its ObjectId.
    /// Reads are lock-free and stream-hash during decompression with zero extra payload copies.
    pub fn read_raw(&self, id: &ObjectId) -> Result<RawObject, CasError> {
        let (_path, file) = self.open_object_file(id)?;
        let mut reader = BufReader::new(ZlibDecoder::new(file));

        let header_buf = Self::read_header_from_reader(&mut reader)?;
        let (object_type, declared_size) = parse_header_bytes(&header_buf)?;

        if declared_size > MAX_OBJECT_SIZE {
            return Err(CasError::CorruptObject(
                *id,
                format!(
                    "declared object size {} exceeds maximum allowed size {}",
                    declared_size, MAX_OBJECT_SIZE
                ),
            ));
        }

        let mut hasher = Sha256::new();
        hasher.update(&header_buf);

        // Cap initial capacity so a corrupt/truncated header declaring a huge size cannot OOM
        let mut data = Vec::with_capacity(declared_size.min(1024 * 1024));
        let mut limited = reader.take((declared_size as u64).saturating_add(1));
        let mut chunk = [0u8; 8192];

        loop {
            let n = limited.read(&mut chunk).map_err(CasError::Decompression)?;
            if n == 0 {
                break;
            }
            if data.len() + n > declared_size {
                return Err(CasError::SizeMismatch {
                    declared: declared_size,
                    actual: data.len() + n,
                });
            }
            hasher.update(&chunk[..n]);
            data.extend_from_slice(&chunk[..n]);
        }

        if data.len() != declared_size {
            return Err(CasError::SizeMismatch {
                declared: declared_size,
                actual: data.len(),
            });
        }

        let computed = ObjectId::from_bytes(hasher.finalize().into());
        if computed != *id {
            return Err(CasError::HashMismatch { id: *id, computed });
        }

        Ok(RawObject { object_type, data })
    }

    /// Read an object and verify its SHA-256 hash against the requested ObjectId.
    /// Guarantees data integrity against bit rot or disk tampering.
    pub fn read_raw_verified(&self, id: &ObjectId) -> Result<RawObject, CasError> {
        self.read_raw(id)
    }

    /// Read an object safely using streaming buffered decompression.
    /// Kept for backward compatibility; delegates to `read_raw` without unsafe `mmap`.
    pub fn read_raw_mmap(&self, id: &ObjectId) -> Result<RawObject, CasError> {
        self.read_raw(id)
    }

    /// Convenience helper: Write a byte slice as a blob object.
    pub fn write_blob(&self, data: &[u8]) -> Result<ObjectId, CasError> {
        let raw = RawObject::blob(data.to_vec());
        self.write_raw(&raw)
    }

    /// Convenience helper: Read raw payload bytes of a blob object.
    pub fn read_blob(&self, id: &ObjectId) -> Result<Vec<u8>, CasError> {
        let raw = self.read_raw(id)?;
        if raw.object_type != ObjectType::Blob {
            return Err(CasError::CorruptObject(
                *id,
                format!("expected blob object, found {}", raw.object_type),
            ));
        }
        Ok(raw.data)
    }

    /// Iterate over all loose ObjectIds currently in the CAS store.
    pub fn list_objects(&self) -> Result<Vec<ObjectId>, CasError> {
        let mut objects = Vec::new();
        if !self.root.exists() {
            return Ok(objects);
        }

        for entry in fs::read_dir(&self.root).map_err(|e| CasError::Io {
            path: self.root.clone(),
            source: e,
        })? {
            let entry = entry.map_err(|e| CasError::Io {
                path: self.root.clone(),
                source: e,
            })?;
            let ft = entry.file_type().map_err(|e| CasError::Io {
                path: entry.path(),
                source: e,
            })?;
            if !ft.is_dir() {
                continue;
            }

            let file_name = entry.file_name();
            let Some(prefix) = file_name.to_str() else {
                continue;
            };

            // Only inspect 2-character lowercase hex subdirectories (skip 'tmp', 'pack', 'info')
            if prefix.len() == 2
                && prefix
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                let sub_dir = entry.path();
                for sub_entry in fs::read_dir(&sub_dir).map_err(|e| CasError::Io {
                    path: sub_dir.clone(),
                    source: e,
                })? {
                    let sub_entry = sub_entry.map_err(|e| CasError::Io {
                        path: sub_dir.clone(),
                        source: e,
                    })?;
                    let sub_ft = sub_entry.file_type().map_err(|e| CasError::Io {
                        path: sub_entry.path(),
                        source: e,
                    })?;
                    if !sub_ft.is_file() {
                        continue;
                    }
                    let sub_name = sub_entry.file_name();
                    let Some(remainder) = sub_name.to_str() else {
                        continue;
                    };
                    if remainder.len() == 62
                        && remainder
                            .bytes()
                            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    {
                        let full_hex = format!("{}{}", prefix, remainder);
                        if let Ok(oid) = ObjectId::from_hex(&full_hex) {
                            objects.push(oid);
                        }
                    }
                }
            }
        }
        Ok(objects)
    }

    /// Clean up any orphaned temporary files in `.dft/objects/tmp/` older than `max_age`.
    pub fn clean_stale_tmp(&self, max_age: std::time::Duration) -> Result<usize, CasError> {
        let mut cleaned = 0;
        if !self.tmp_dir.exists() {
            return Ok(0);
        }

        let now = SystemTime::now();
        for entry in fs::read_dir(&self.tmp_dir).map_err(|e| CasError::Io {
            path: self.tmp_dir.clone(),
            source: e,
        })? {
            let entry = entry.map_err(|e| CasError::Io {
                path: self.tmp_dir.clone(),
                source: e,
            })?;
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if let Ok(age) = now.duration_since(modified) {
                        if age > max_age && fs::remove_file(entry.path()).is_ok() {
                            cleaned += 1;
                        }
                    }
                }
            }
        }
        Ok(cleaned)
    }
}
