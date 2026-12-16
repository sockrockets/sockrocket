//! Cross-process configuration transactions and durable atomic replacement.
use super::*;

pub(super) struct MutationGuard {
    _guard: sockrocket_core::config::storage::MutationGuard,
}
impl MutationGuard {
    pub fn acquire() -> Result<Self> {
        let guard = sockrocket_core::config::storage::MutationGuard::acquire(&conf_path())?;
        anyhow::ensure!(
            !sockrocket_dir().join(".update-transaction").exists(),
            "软件更新中，暂不能修改配置，请稍后重试"
        );
        Ok(Self { _guard: guard })
    }
}

pub(super) fn atomic_write(text: &str) -> Result<()> {
    sockrocket_core::config::storage::atomic_write_private(&conf_path(), text, true)
}

pub(super) fn private_dir(dir: &std::path::Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(e) = builder.create(dir)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    let metadata = fs::symlink_metadata(dir)?;
    anyhow::ensure!(metadata.is_dir(), "Invalid cache directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
            "Invalid cache directory permissions"
        );
    }
    Ok(())
}
