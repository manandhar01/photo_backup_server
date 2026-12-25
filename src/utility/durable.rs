//! Writing files so that they survive a power cut.

use std::{
    fs::{self, File},
    io::{self, Write},
    path::Path,
};

/// Ends the name of a file still being written.
pub const PART: &str = ".part";

/// Writes `path` in one step: after a crash it holds these bytes or what it held before.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut part = path.as_os_str().to_owned();
    // Two requests may write the same file at once.
    part.push(format!(".{}{PART}", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = File::create(&part)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&part, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

/// Makes files moved into or out of `dir` stay that way. Some network filesystems can't do
/// this for a folder; there it is left to them.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    match File::open(dir)?.sync_all() {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_a_file_and_leaves_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note");
        write(&path, b"one").unwrap();
        write(&path, b"two").unwrap();
        sync_dir(dir.path()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
