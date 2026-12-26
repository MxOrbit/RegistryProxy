use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

use axum::http::HeaderValue;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::open_file;

const MAGIC: &[u8; 4] = b"RPMF";
const VERSION: u8 = 1;
const PREFIX_LEN: usize = 9;
const MAX_HEADER: usize = 8 * 1024;

#[derive(Deserialize, Serialize)]
struct Header {
    content_type: String,
    size_bytes: u64,
}

pub(super) enum Record {
    Valid {
        len: u64,
        offset: u64,
        content_type: HeaderValue,
    },
    Unknown,
    Corrupt,
}

fn version(file: &File) -> io::Result<Option<u8>> {
    let mut prefix = [0; 5];
    match file.read_exact_at(&mut prefix, 0) {
        Ok(()) => Ok((&prefix[..4] == MAGIC).then_some(prefix[4])),
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(err) => Err(err),
    }
}

fn content_type(value: &str) -> Option<HeaderValue> {
    if value.trim().is_empty() {
        return None;
    }
    HeaderValue::from_str(value).ok()
}

pub(super) fn read(file: &File, size: u64) -> io::Result<Record> {
    match version(file)? {
        None => return Ok(Record::Corrupt),
        Some(VERSION) => {}
        Some(_) => return Ok(Record::Unknown),
    }
    if size < PREFIX_LEN as u64 {
        return Ok(Record::Corrupt);
    }
    let mut length = [0; 4];
    file.read_exact_at(&mut length, 5)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_HEADER {
        return Ok(Record::Corrupt);
    }
    let offset = (PREFIX_LEN + length) as u64;
    if offset > size {
        return Ok(Record::Corrupt);
    }
    let mut json = vec![0; length];
    file.read_exact_at(&mut json, PREFIX_LEN as u64)?;
    let Ok(header) = serde_json::from_slice::<Header>(&json) else {
        return Ok(Record::Corrupt);
    };
    if offset.checked_add(header.size_bytes) != Some(size) {
        return Ok(Record::Corrupt);
    }
    let Some(content_type) = content_type(&header.content_type) else {
        return Ok(Record::Corrupt);
    };
    Ok(Record::Valid {
        len: header.size_bytes,
        offset,
        content_type,
    })
}

pub(super) fn replaceable(path: &Path) -> io::Result<Option<u64>> {
    let Some((file, metadata)) = open_file(path)? else {
        return Ok(Some(0));
    };
    match read(&file, metadata.len())? {
        Record::Corrupt => Ok(Some(metadata.len())),
        Record::Valid { .. } | Record::Unknown => Ok(None),
    }
}

pub(super) fn can_remove(path: &Path) -> bool {
    let Ok(Some((file, _))) = open_file(path) else {
        return false;
    };
    matches!(version(&file), Ok(None | Some(VERSION)))
}

pub(super) struct Pending {
    pub(super) path: PathBuf,
    pub(super) len: u64,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_file(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), "failed to remove temporary manifest: {err}");
        }
    }
}

pub(super) fn stage(tmp: &Path, media_type: String, body: &[u8]) -> io::Result<Pending> {
    if media_type.len() > MAX_HEADER || content_type(&media_type).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid content type",
        ));
    }
    let header = Header {
        content_type: media_type,
        size_bytes: body.len() as u64,
    };
    let json = serde_json::to_vec(&header)?;
    if json.len() > MAX_HEADER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "manifest header too large",
        ));
    }
    let path = tmp.join(format!("rp-{}", Uuid::new_v4()));
    let mut file = File::create_new(&path)?;
    let pending = Pending {
        path,
        len: (PREFIX_LEN + json.len()) as u64 + header.size_bytes,
    };
    file.write_all(MAGIC)?;
    file.write_all(&[VERSION])?;
    file.write_all(&(json.len() as u32).to_be_bytes())?;
    file.write_all(&json)?;
    file.write_all(body)?;
    file.sync_all()?;
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(json: &[u8], body: &[u8]) -> Vec<u8> {
        let mut bytes = b"RPMF\x01".to_vec();
        bytes.extend_from_slice(&(json.len() as u32).to_be_bytes());
        bytes.extend_from_slice(json);
        bytes.extend_from_slice(body);
        bytes
    }

    #[test]
    fn rejects_corrupt_records_and_bounds_header_reads() {
        let path = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let mut header = br#"{"content_type":"application/json","size_bytes":2}"#.to_vec();
        header.resize(MAX_HEADER, b' ');
        fs::write(&path, record(&header, b"{}")).unwrap();
        let (file, metadata) = open_file(&path).unwrap().unwrap();
        assert!(matches!(
            read(&file, metadata.len()).unwrap(),
            Record::Valid {
                len: 2,
                offset: 8201,
                ..
            }
        ));
        header.push(b' ');
        for bytes in [
            b"NOPE\x01".to_vec(),
            b"RPMF\x01\0".to_vec(),
            b"RPMF\x01\xff\xff\xff\xff".to_vec(),
            b"RPMF\x01\0\0\0\x08{}".to_vec(),
            record(&header, b"{}"),
            record(b"\xff", b""),
            record(br#"{"size_bytes":0}"#, b""),
            record(br#"{"content_type":"bad\r\nheader","size_bytes":0}"#, b""),
            record(
                br#"{"content_type":"a/b","size_bytes":18446744073709551615}"#,
                b"",
            ),
            record(br#"{"content_type":"a/b","size_bytes":3}"#, b"{}"),
            record(br#"{"content_type":"a/b","size_bytes":1}"#, b"{}"),
        ] {
            fs::write(&path, &bytes).unwrap();
            assert_eq!(replaceable(&path).unwrap(), Some(bytes.len() as u64));
        }
        fs::remove_file(path).unwrap();
    }
}
