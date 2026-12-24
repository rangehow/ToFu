//! The workspace transfer stream uses the same descriptor-based walker and
//! directory publication as the mounted-Home copy.
use super::*;
use std::io::Read;

const MAGIC: &[u8] = b"TOFU-WORKSPACE\0\x01";
const COMPLETE: &[u8] = b"TOFU-WORKSPACE-COMPLETE\0\x01";

// Linux POSIX filename and symbolic-link limits. The stream uses byte names,
// so an SSH transport preserves files whose names are not UTF-8.
const NAME_BYTES: usize = 255;
const LINK_BYTES: usize = 4095;

pub fn transport_tree_version(root: &Path) -> io::Result<TreeVersion> {
    measure(&open_absolute(root)?, None)
}

pub fn export_tree(root: &Path, expected: &TreeVersion, mut output: impl Write) -> io::Result<()> {
    let directory = open_absolute(root)?;
    output.write_all(MAGIC)?;
    let mut counts = Measure::default();
    let hash = directory_digest(&directory, None, &mut counts, &mut Some(&mut output))?;
    let sent = TreeVersion {
        sha256: format!("{hash:x}"),
        bytes: counts.bytes,
        files: counts.files,
        directories: counts.directories,
        symlinks: counts.symlinks,
    };
    if sent != *expected || measure(&directory, None)? != *expected {
        return Err(drift());
    }
    output.write_all(COMPLETE)?;
    output.flush()
}

pub fn import_tree(
    root: &Path,
    expected: &TreeVersion,
    mut input: impl Read,
) -> io::Result<TreeVersion> {
    let parent = root.parent().ok_or_else(bad_stream)?;
    let name = root.file_name().ok_or_else(bad_stream)?;
    // Verify the stream, including its terminal source proof, before making
    // any bytes visible at the final path.
    install(
        parent,
        name,
        expected,
        || {
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "The workspace transfer is already present at the target.",
            ))
        },
        |stage| {
            expect_bytes(&mut input, MAGIC)?;
            let mut remaining = Measure {
                bytes: expected.bytes,
                files: expected.files,
                directories: expected.directories,
                symlinks: expected.symlinks,
            };
            receive_directory(stage, &mut input, &mut remaining)?;
            if remaining.bytes != 0
                || remaining.files != 0
                || remaining.directories != 0
                || remaining.symlinks != 0
            {
                return Err(drift());
            }
            expect_bytes(&mut input, COMPLETE)?;
            if input.read(&mut [0])? != 0 {
                return Err(bad_stream());
            }
            Ok(())
        },
    )
}

pub(super) fn write_name(output: &mut dyn Write, name: &[u8]) -> io::Result<()> {
    if name.len() > NAME_BYTES {
        return Err(bad_stream());
    }
    output.write_all(&[name.len() as u8])?;
    output.write_all(name)
}

pub(super) fn write_mode(output: &mut dyn Write, kind: u8, mode: u32) -> io::Result<()> {
    output.write_all(&[kind])?;
    output.write_all(&((mode & 0o777) as u16).to_be_bytes())
}

pub(super) fn write_link(output: &mut dyn Write, link: &[u8]) -> io::Result<()> {
    if link.len() > LINK_BYTES {
        return Err(bad_stream());
    }
    output.write_all(b"l")?;
    output.write_all(&(link.len() as u16).to_be_bytes())?;
    output.write_all(link)
}

fn expect_bytes(input: &mut impl Read, expected: &[u8]) -> io::Result<()> {
    let mut actual = vec![0; expected.len()];
    input.read_exact(&mut actual)?;
    if actual != expected {
        return Err(bad_stream());
    }
    Ok(())
}

fn receive_directory(
    directory: &OwnedFd,
    input: &mut impl Read,
    remaining: &mut Measure,
) -> io::Result<()> {
    loop {
        let length = read_bytes::<1>(input)?[0] as usize;
        if length == 0 {
            return Ok(());
        }
        let mut name = vec![0; length];
        input.read_exact(&mut name)?;
        if name.contains(&b'/') || matches!(name.as_slice(), b"." | b"..") {
            return Err(bad_stream());
        }
        let name = CString::new(name).map_err(|_| bad_stream())?;
        match read_bytes::<1>(input)?[0] {
            b'd' => {
                subtract(&mut remaining.directories, 1)?;
                let mode = read_mode(input)?;
                mkdirat(directory, &name, Mode::RUSR | Mode::WUSR | Mode::XUSR)?;
                let child = openat(directory, &name, DIRECTORY, Mode::empty())?;
                receive_directory(&child, input, remaining)?;
                fchmod(&child, mode)?;
                File::from(child).sync_all()?;
            }
            b'f' => {
                subtract(&mut remaining.files, 1)?;
                let mode = read_mode(input)?;
                let size = u64::from_be_bytes(read_bytes(input)?);
                subtract(&mut remaining.bytes, size)?;
                let file = openat(
                    directory,
                    &name,
                    OFlags::WRONLY
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    Mode::RUSR | Mode::WUSR,
                )?;
                let mut file = File::from(file);
                if io::copy(&mut input.take(size), &mut file)? != size {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                fchmod(&file, mode)?;
                file.sync_all()?;
            }
            b'l' => {
                subtract(&mut remaining.symlinks, 1)?;
                let length = u16::from_be_bytes(read_bytes(input)?) as usize;
                if length > LINK_BYTES {
                    return Err(bad_stream());
                }
                let mut link = vec![0; length];
                input.read_exact(&mut link)?;
                let link = CString::new(link).map_err(|_| bad_stream())?;
                verify_relative_link(&link)?;
                symlinkat(&link, directory, &name)?;
            }
            _ => return Err(bad_stream()),
        }
    }
}

fn read_bytes<const LENGTH: usize>(input: &mut impl Read) -> io::Result<[u8; LENGTH]> {
    let mut bytes = [0; LENGTH];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn read_mode(input: &mut impl Read) -> io::Result<Mode> {
    let mode = u16::from_be_bytes(read_bytes(input)?);
    if mode > 0o777 {
        return Err(bad_stream());
    }
    Ok(Mode::from_bits_truncate(u32::from(mode)))
}

fn subtract(remaining: &mut u64, count: u64) -> io::Result<()> {
    *remaining = remaining.checked_sub(count).ok_or_else(bad_stream)?;
    Ok(())
}

fn bad_stream() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid workspace transfer stream.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn source_proof_and_safe_paths_are_required_before_publication() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("source");
        let target = scratch.path().join("target");
        fs::create_dir_all(source.join("empty")).unwrap();
        fs::write(source.join("binary"), [0, 0x80, 255]).unwrap();
        fs::set_permissions(source.join("binary"), Permissions::from_mode(0o750)).unwrap();
        symlink("binary", source.join("relative")).unwrap();
        let version = tree_version(&source).unwrap();
        let mut stream = Vec::new();
        export_tree(&source, &version, &mut stream).unwrap();
        assert!(import_tree(&target, &version, &stream[..stream.len() - 1]).is_err());
        assert!(!target.exists());
        assert_eq!(
            import_tree(&target, &version, &stream[..]).unwrap(),
            version
        );
        assert_eq!(tree_version(&target).unwrap(), version);
        assert_eq!(tree_version(&source).unwrap(), version);

        let mut unsafe_name = MAGIC.to_vec();
        write_name(&mut unsafe_name, b"../outside").unwrap();
        assert!(import_tree(&scratch.path().join("unsafe"), &version, &unsafe_name[..]).is_err());
        assert!(!scratch.path().join("unsafe").exists());
    }
}
