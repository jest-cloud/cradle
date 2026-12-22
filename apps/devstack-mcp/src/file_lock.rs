//! Short-lived desktop operations must release their advisory lock even if a
//! concurrent process launch briefly duplicates the handle before exec.
use std::fs::File;

pub struct FileLock(File);

impl FileLock {
    pub fn try_acquire(file: File) -> std::io::Result<Self> {
        file.try_lock()?;
        Ok(Self(file))
    }

    pub fn acquire(file: File) -> std::io::Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // A plain close releases the lock only after the last duplicate closes.
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_handle_cannot_extend_operation() -> std::io::Result<()> {
        let path = tempfile::NamedTempFile::new()?;
        let first = FileLock::try_acquire(path.reopen()?)?;
        let inherited = first.0.try_clone()?;
        assert!(matches!(
            path.reopen()?.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(first);
        let second = FileLock::try_acquire(path.reopen()?)?;
        drop(inherited);
        assert!(matches!(
            path.reopen()?.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(second);
        FileLock::try_acquire(path.reopen()?)?;
        Ok(())
    }
}
