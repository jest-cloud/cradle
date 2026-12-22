use anyhow::Result;
#[cfg(target_os = "macos")]
pub fn footprint(pid: u32) -> Result<u64> {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: the version matches the output struct. Only read after success.
    let result = unsafe {
        libc::proc_pid_rusage(pid as i32, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast())
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { info.assume_init() }.ri_phys_footprint)
}

#[cfg(not(target_os = "macos"))]
pub fn footprint(_pid: u32) -> Result<u64> {
    anyhow::bail!("This prototype measures physical footprint on macOS only")
}
