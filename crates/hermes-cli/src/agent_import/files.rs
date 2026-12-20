use super::*;

/// Opens the file `path` for reading as `File::open` does, but never blocks
/// on a FIFO or device: anything but a regular file is refused before it is
/// opened, as opening some devices can block or act on them, and again once
/// open, as the entry can change in between; on Unix it is opened
/// non-blocking, so a FIFO swapped in meanwhile cannot block the read.
pub(crate) fn open_regular(path: &Path) -> std::io::Result<std::fs::File> {
    let not_regular =
        || std::io::Error::new(std::io::ErrorKind::InvalidInput, "it is not a regular file");
    if !std::fs::metadata(path)?.is_file() {
        return Err(not_regular());
    }
    #[cfg(all(test, unix))]
    tests::BETWEEN_OPEN_REGULAR.with(|hook| {
        if let Some(hook) = &*hook.borrow() {
            hook(path);
        }
    });
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = options.open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(not_regular())
    }
}

/// `std::fs::read` through [`open_regular`].
pub(crate) fn read_regular(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut open_regular(path)?, &mut bytes)?;
    Ok(bytes)
}

/// `std::fs::read_to_string` through [`open_regular`].
pub(crate) fn read_regular_to_string(path: &Path) -> std::io::Result<String> {
    let mut text = String::new();
    std::io::Read::read_to_string(&mut open_regular(path)?, &mut text)?;
    Ok(text)
}
