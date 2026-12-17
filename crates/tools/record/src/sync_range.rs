//! Thin safe wrapper around Linux `sync_file_range(2)` via `libc`.

#![allow(unsafe_code)]

use std::io;
use std::os::fd::AsRawFd;

pub(crate) const WAIT_BEFORE: libc::c_uint = libc::SYNC_FILE_RANGE_WAIT_BEFORE;
pub(crate) const WRITE: libc::c_uint = libc::SYNC_FILE_RANGE_WRITE;
pub(crate) const WAIT_AFTER: libc::c_uint = libc::SYNC_FILE_RANGE_WAIT_AFTER;

pub(crate) fn sync_file_range(
    fd: &impl AsRawFd,
    offset: u64,
    nbytes: u64,
    flags: libc::c_uint,
) -> io::Result<()> {
    let offset = offset
        .try_into()
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let nbytes = nbytes
        .try_into()
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `fd` is an open file descriptor borrowed for the call duration, and
    // `sync_file_range(2)` takes no pointers—only scalar offset, length, and flag integers.
    let rc = unsafe { libc::sync_file_range(fd.as_raw_fd(), offset, nbytes, flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn sync_file_range_starts_and_waits_and_refuses_a_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync_file_range_call");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&[7_u8; 3 * 4096]).unwrap();
        sync_file_range(&file, 0, 4096, WRITE).unwrap();
        sync_file_range(&file, 0, 0, WAIT_BEFORE | WRITE | WAIT_AFTER).unwrap();
        sync_file_range(&file, 4096, 4096, 0).unwrap();
        sync_file_range(&file, 1 << 40, 4096, WRITE).unwrap();
        drop(file);

        let (reader, _writer) = std::io::pipe().unwrap();
        let err = sync_file_range(&reader, 0, 0, WRITE).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ESPIPE));
    }
}
