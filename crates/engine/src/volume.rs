//! Name the volume that holds a file. macOS can give an external drive another
//! device number each time it connects, so that number never identifies it.
use std::{ffi::CString, fs, io, os::unix::ffi::OsStrExt, os::unix::fs::MetadataExt, path::Path};

#[repr(C, packed(4))]
struct Reply {
    size: u32,
    uuid: [u8; 16],
}

fn uuid(path: &Path) -> io::Result<String> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    let mut wanted: libc::attrlist = unsafe { std::mem::zeroed() };
    wanted.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    wanted.volattr = libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID;
    let mut reply = Reply {
        size: 0,
        uuid: [0; 16],
    };
    let size = std::mem::size_of::<Reply>();
    // SAFETY: every pointer is valid for the call, and `size` bounds the reply.
    let result = unsafe {
        libc::getattrlist(
            name.as_ptr(),
            (&raw mut wanted).cast(),
            (&raw mut reply).cast(),
            size,
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let (length, uuid) = (reply.size, reply.uuid);
    if length as usize != size || uuid == [0; 16] {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(uuid.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The volume's UUID. A file system without one falls back to its device
/// number, which lasts until it is unmounted.
pub fn id(path: &Path) -> io::Result<String> {
    let device = fs::metadata(path)?.dev();
    Ok(uuid(path).unwrap_or_else(|_| format!("{device:x}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_volume_has_one_name_for_all_its_files() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let file = folder.path().join("file");
        fs::write(&file, "")?;
        assert_eq!(id(&file)?, id(folder.path())?);
        assert_eq!(id(&file)?.len(), 32);
        // The device file system has no UUID.
        assert_ne!(id(Path::new("/dev"))?, id(&file)?);
        assert!(id(&folder.path().join("missing")).is_err());
        Ok(())
    }
}
