use random_access_storage::RandomAccessError;
use std::os::windows::prelude::{AsRawHandle, RawHandle};

use winapi::{
    shared::minwindef::{DWORD, LPVOID},
    um::{
        ioapiset::DeviceIoControl,
        winioctl::{FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA},
    },
};

use tokio::fs;

pub async fn get_length_and_block_size(file: &fs::File) -> Result<(u64, u64), RandomAccessError> {
    let meta = file.metadata().await?;
    Ok((meta.len(), 0))
}

/// Set file to sparse
pub async fn set_sparse(file: &mut fs::File) -> Result<(), RandomAccessError> {
    unsafe {
        device_io_control(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            &None::<Option<()>>,
            std::ptr::null_mut::<()>(),
            0,
        )?;
    };

    Ok(())
}

/// Windows-specific trimming of a file to a sparse file
pub async fn trim(
    file: &mut fs::File,
    offset: u64,
    length: u64,
    _block_size: u64,
) -> Result<(), RandomAccessError> {
    unsafe {
        device_io_control(
            file.as_raw_handle(),
            FSCTL_SET_ZERO_DATA,
            &FileZeroDataInformation {
                offset,
                beyond_final_zero: offset + length,
            },
            std::ptr::null_mut::<()>(),
            0,
        )?;
    };
    Ok(())
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FileZeroDataInformation {
    offset: u64,
    beyond_final_zero: u64,
}

unsafe fn device_io_control<Q: Sized, R: Sized>(
    handle: RawHandle,
    control_code: DWORD,
    query: &Q,
    result: *mut R,
    capacity: usize,
) -> Result<usize, RandomAccessError> {
    let mut returned_bytes: DWORD = 0;

    // SAFETY: the caller guarantees `handle` is an open file handle and `result` points to at
    // least `capacity` writable bytes; `query` is a live reference of `size_of::<Q>()` bytes, and
    // the call is synchronous (no OVERLAPPED), so nothing outlives it.
    let ret = unsafe {
        DeviceIoControl(
            handle as _,
            control_code,
            query as *const _ as LPVOID,
            std::mem::size_of::<Q>() as DWORD,
            result as LPVOID,
            capacity as DWORD,
            &mut returned_bytes,
            std::ptr::null_mut(),
        )
    };

    if ret == 0 {
        return Err(RandomAccessError::IO {
            context: Some("DeviceIoControl failed on windows".to_string()),
            return_code: Some(ret),
            source: std::io::Error::last_os_error(),
        });
    }

    Ok(returned_bytes as usize)
}
