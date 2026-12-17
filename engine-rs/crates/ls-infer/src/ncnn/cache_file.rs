//! Per-user, disposable on-disk snapshots of locally generated Vulkan pipelines.

use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

pub(super) const LIMIT: usize = 16 * 1024 * 1024;
const SEALED_LIMIT: usize = LIMIT + 16 * 1024;
const DIRECTORY_LIMIT: u64 = 64 * 1024 * 1024;
const DISK_FLOOR: u64 = 128 * 1024 * 1024;
static CACHE_WRITES: Mutex<()> = Mutex::new(());
const ENTROPY: &[u8] = b"LabSentinel Vulkan pipeline cache v1";

pub(super) fn fingerprint(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

struct ProtectedBuffer(CRYPT_INTEGER_BLOB);

impl Drop for ProtectedBuffer {
    fn drop(&mut self) {
        if !self.0.pbData.is_null() {
            unsafe { LocalFree(self.0.pbData.cast()) };
        }
    }
}

fn transform(input: &[u8], restoring: bool) -> io::Result<Vec<u8>> {
    let blob = |bytes: &[u8]| CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let data = blob(input);
    let entropy = blob(ENTROPY);
    let mut out = ProtectedBuffer(CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    });
    // Input slices outlive these synchronous calls. DPAPI's allocated output is
    // copied before Windows frees it through ProtectedBuffer.
    let ok = unsafe {
        if restoring {
            CryptUnprotectData(
                &data,
                null_mut(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out.0,
            )
        } else {
            CryptProtectData(
                &data,
                null(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out.0,
            )
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let size = out.0.cbData as usize;
    let limit = if restoring { LIMIT + 32 } else { SEALED_LIMIT };
    if out.0.pbData.is_null() || !(1..=limit).contains(&size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pipeline cache blob size",
        ));
    }
    Ok(unsafe { std::slice::from_raw_parts(out.0.pbData, size) }.to_vec())
}

pub(super) fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pipeline cache must be a regular file",
        ));
    }
    let mut sealed = Vec::new();
    file.take((SEALED_LIMIT + 1) as u64)
        .read_to_end(&mut sealed)?;
    if !(1..=SEALED_LIMIT).contains(&sealed.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pipeline cache file size",
        ));
    }
    let clear = transform(&sealed, true)?;
    let Some((digest, data)) = clear.split_at_checked(32) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pipeline cache digest is missing",
        ));
    };
    if data.is_empty() || digest != fingerprint(data) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pipeline cache checksum mismatch",
        ));
    }
    Ok(Some(data.to_vec()))
}

fn ensure_cache_room(dir: &Path, keep: &Path, incoming: u64, maximum: u64) -> io::Result<()> {
    if incoming > maximum {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut bytes = 0u64;
    let mut older = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(crate::is_vulkan_pipeline_cache_name)
        {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        bytes = bytes.saturating_add(meta.len());
        if path != keep {
            older.push((meta.modified().ok(), path, meta.len()));
        }
    }
    if bytes.saturating_add(incoming) <= maximum {
        return Ok(());
    }
    older.sort_unstable();
    for (_, path, size) in older {
        if fs::remove_file(path).is_ok() {
            bytes = bytes.saturating_sub(size);
        }
        if bytes.saturating_add(incoming) <= maximum {
            return Ok(());
        }
    }
    Err(io::ErrorKind::StorageFull.into())
}

fn check_free_space(dir: &Path, incoming: u64) -> io::Result<()> {
    let wide: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0u64;
    // The UTF-16 path and output pointer remain valid during the call.
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, null_mut(), null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if incoming > available.saturating_sub(DISK_FLOOR) {
        return Err(io::ErrorKind::StorageFull.into());
    }
    Ok(())
}

pub(super) fn write(path: &Path, data: &[u8], digest: [u8; 32]) -> io::Result<()> {
    if !(1..=LIMIT).contains(&data.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pipeline cache payload size",
        ));
    }
    let _guard = CACHE_WRITES.lock().map_err(|_| io::ErrorKind::Other)?;
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(crate::is_vulkan_pipeline_cache_name)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pipeline cache must be a regular file",
            ));
        }
    }
    let mut clear = Vec::with_capacity(32 + data.len());
    clear.extend_from_slice(&digest);
    clear.extend_from_slice(data);
    let sealed = transform(&clear, false)?;
    check_free_space(dir, sealed.len() as u64)?;
    ensure_cache_room(dir, path, sealed.len() as u64, DIRECTORY_LIMIT)?;
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary.write_all(&sealed)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_cache_round_trips_and_rejects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir
            .path()
            .join(format!("ncnn-{}-pipelines-0.dpapi", "a".repeat(64)));
        assert!(read(&file).unwrap().is_none());
        let data = b"locally compiled pipeline";
        write(&file, data, fingerprint(data)).unwrap();
        assert_eq!(read(&file).unwrap().unwrap(), data);
        let mut sealed = fs::read(&file).unwrap();
        let midpoint = sealed.len() / 2;
        sealed[midpoint] ^= 1;
        fs::write(&file, sealed).unwrap();
        assert!(read(&file).is_err());
        write(&file, data, [0; 32]).unwrap();
        assert!(read(&file).is_err());
        write(&file, data, fingerprint(data)).unwrap();
        assert_eq!(read(&file).unwrap().unwrap(), data);
    }

    #[test]
    fn capacity_preserves_live_cache_and_native_assets() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let owned = |gpu: u32| dir.join(format!("ncnn-{}-pipelines-{gpu}.dpapi", "a".repeat(64)));
        let live = owned(0);
        let stale = owned(1);
        let dll = dir.join("ncnn.dll");
        let unknown = dir.join("ncnn-custom.dpapi");
        for path in [&live, &stale, &dll, &unknown] {
            fs::write(path, [0; 6]).unwrap();
        }
        ensure_cache_room(dir, &live, 5, 12).unwrap();
        assert!(!stale.exists());
        assert!(live.is_file() && dll.is_file() && unknown.is_file());
        assert_eq!(
            ensure_cache_room(dir, &live, 7, 12).unwrap_err().kind(),
            io::ErrorKind::StorageFull
        );
        assert_eq!(fs::read(live).unwrap(), [0; 6]);
        println!("cache: kept 6-byte existing target while staging, evicted other disposable cache; DLL untouched");
    }
}
