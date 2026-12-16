//! Captured command output shared by foreground commands and process groups.
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
pub(super) const MAX_OUT: u64 = 30_000;

/// Stage output on disk only once a foreground command needs an outputPath.
#[derive(Default)]
pub(super) enum Output {
    Inline(Vec<u8>),
    Spill(tempfile::TempDir, File),
    File(File),
    #[default]
    Discard,
}

impl Output {
    pub(super) fn record(&mut self, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write as _;
        match self {
            Self::Discard => Ok(()),
            Self::File(file) | Self::Spill(_, file) => file.write_all(bytes),
            Self::Inline(buf) if buf.len() + bytes.len() <= MAX_OUT as usize => {
                buf.extend_from_slice(bytes);
                Ok(())
            }
            Self::Inline(buf) => {
                let tmp = private_tempdir("hya-bash-")?;
                let mut file = OpenOptions::new()
                    .append(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(tmp.path().join("output"))?;
                file.write_all(buf)?;
                file.write_all(bytes)?;
                *self = Self::Spill(tmp, file);
                Ok(())
            }
        }
    }
}

/// A temporary directory only its owner can enter, whatever the umask.
pub(super) fn private_tempdir(prefix: &str) -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
}

#[test]
fn spills_only_past_the_inline_boundary_and_keeps_the_prefix() -> io::Result<()> {
    let mut output = Output::Inline(Vec::new());
    let mut expected = vec![0xff; MAX_OUT as usize];
    output.record(&expected[..1])?;
    output.record(&expected[1..])?;
    assert!(matches!(&output, Output::Inline(bytes) if bytes == &expected));
    output.record(b"\0")?;
    output.record(b"end")?;
    expected.extend_from_slice(b"\0end");
    let Output::Spill(dir, file) = output else {
        return Err(io::Error::other("expected a spill file"));
    };
    drop(file);
    assert_eq!(std::fs::read(dir.path().join("output"))?, expected);
    Ok(())
}
