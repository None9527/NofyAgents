//! A declared scratch file coordinates one worker's atomic publication with cancellation.
//! An empty journal can be fenced, a held lock belongs to a publisher, and only a
//! complete terminal JSON record can acknowledge a publication.
use fs2::FileExt;
use nofy_tool::runtime::ToolError;
use std::{
    fs::File,
    io::{Read, Seek, Write},
};

pub(super) const ENV: &str = "NOFY_ATOMIC_RECEIPT_FILE";
const CANCELLED: &[u8] = b"cancelled\n";
const STARTED: &[u8] = b"started\n";

pub(super) enum Evidence {
    Fenced,
    Terminal(Vec<u8>),
    Busy,
    Unknown,
}

pub(super) fn not_started() -> ToolError {
    ToolError::custom(
        "process_not_started",
        "Cancelled before submitting the process",
    )
}

pub(super) fn fence(file: &mut File, max_output: usize) -> Evidence {
    if let Err(error) = FileExt::try_lock_exclusive(file) {
        return if error.kind() == std::io::ErrorKind::WouldBlock {
            Evidence::Busy
        } else {
            Evidence::Unknown
        };
    }
    let mut read = || -> std::io::Result<Evidence> {
        file.rewind()?;
        let mut data = Vec::new();
        let limit = STARTED.len() + max_output + 1;
        file.take(limit as u64 + 1).read_to_end(&mut data)?;
        if data.is_empty() {
            file.write_all(CANCELLED)?;
            file.sync_data()?;
            return Ok(Evidence::Fenced);
        }
        if data == CANCELLED {
            return Ok(Evidence::Fenced);
        }
        if data.len() <= limit
            && let Some(body) = data
                .strip_prefix(STARTED)
                .and_then(|b| b.strip_suffix(b"\n"))
            && !body.is_empty()
        {
            return Ok(Evidence::Terminal(body.to_vec()));
        }
        Ok(Evidence::Unknown)
    };
    let result = (read)().unwrap_or(Evidence::Unknown);
    if FileExt::unlock(file).is_err() {
        return Evidence::Unknown;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_never_infers_publication_from_an_incomplete_or_overlong_record() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipt");
        let mut host = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let mut publisher = File::options().read(true).write(true).open(&path).unwrap();
        FileExt::lock_exclusive(&publisher).unwrap();
        publisher.write_all(b"started\n").unwrap();
        assert!(matches!(fence(&mut host, 32), Evidence::Busy));
        FileExt::unlock(&publisher).unwrap();
        assert!(matches!(fence(&mut host, 32), Evidence::Unknown));
        publisher.write_all(b"{\"ok\":true}").unwrap();
        assert!(matches!(fence(&mut host, 32), Evidence::Unknown));
        publisher.write_all(b"\n").unwrap();
        assert!(matches!(fence(&mut host, 5), Evidence::Unknown));
        assert!(matches!(fence(&mut host, 32), Evidence::Terminal(ref v) if v==b"{\"ok\":true}"));
        assert!(matches!(fence(&mut host, 32), Evidence::Terminal(_)));
    }
}
