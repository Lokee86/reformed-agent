//! Exclusive profile configuration lock and atomic monotonic generation counter.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use hermes_config::pinned_dir::PinnedDir;
use hermes_core::AgentError;

use super::{
    create_exclusive_stage_file, inspect_pinned_file, io_to_agent_err, lock_regular_file_in_dir,
    open_pinned_anchor, read_pinned_text_bounded, stage_temp_prefix, sweep_stale_stage_temps,
    StagedTempGuard, STAGE_NONCE,
};

pub(crate) const MCP_CONFIG_LOCK_FILENAME: &str = ".mcp_servers.lock";
pub(crate) const MCP_CONFIG_GEN_FILENAME: &str = ".mcp_servers.gen";
pub(crate) const MAX_LOCK_GEN_BYTES: u64 = 32;

/// Exclusive lock over `<config_dir>/.mcp_servers.lock` guarding an
/// atomically replaced generation counter in `<config_dir>/.mcp_servers.gen`.
pub(crate) struct McpConfigLockGuard {
    _lock: File,
    dir: PinnedDir,
    dir_path: PathBuf,
}

pub(crate) fn parse_lock_generation(raw: &str) -> Result<u64, AgentError> {
    if raw.len() as u64 > MAX_LOCK_GEN_BYTES {
        return Err(AgentError::Io(
            "MCP config lock file contains invalid generation counter".into(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    trimmed.parse::<u64>().map_err(|_| {
        AgentError::Io("MCP config lock file contains invalid generation counter".into())
    })
}

pub(crate) fn next_lock_generation(current: u64) -> Result<u64, AgentError> {
    current
        .checked_add(1)
        .ok_or_else(|| AgentError::Io("MCP config generation counter overflow".into()))
}

impl McpConfigLockGuard {
    pub(crate) fn read_generation(&mut self) -> Result<u64, AgentError> {
        let gen_path = self.dir_path.join(MCP_CONFIG_GEN_FILENAME);
        let Some(raw) = read_pinned_text_bounded(
            &self.dir,
            &gen_path,
            MCP_CONFIG_GEN_FILENAME,
            MAX_LOCK_GEN_BYTES,
        )?
        else {
            return Ok(0);
        };
        parse_lock_generation(&raw)
    }

    pub(crate) fn write_generation_value_with(
        &self,
        next: u64,
        write_fn: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
    ) -> Result<u64, AgentError> {
        let gen_path = self.dir_path.join(MCP_CONFIG_GEN_FILENAME);
        inspect_pinned_file(
            &self.dir,
            &gen_path,
            MCP_CONFIG_GEN_FILENAME,
            MAX_LOCK_GEN_BYTES,
        )?;
        sweep_stale_stage_temps(&self.dir, &self.dir_path, MCP_CONFIG_GEN_FILENAME)?;
        let nonce = STAGE_NONCE.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            "{}{}.{}",
            stage_temp_prefix(MCP_CONFIG_GEN_FILENAME),
            std::process::id(),
            nonce
        );
        let tmp_path = self.dir_path.join(tmp_name);
        let mut guard = StagedTempGuard::new(tmp_path.clone(), None);
        let mut file = create_exclusive_stage_file(&tmp_path).map_err(io_to_agent_err)?;
        write_fn(&mut file, format!("{next}\n").as_bytes()).map_err(io_to_agent_err)?;
        file.flush().map_err(io_to_agent_err)?;
        file.sync_all().map_err(io_to_agent_err)?;
        drop(file);
        fs::rename(&tmp_path, &gen_path).map_err(io_to_agent_err)?;
        guard.disarm();
        #[cfg(unix)]
        let _ = File::open(&self.dir_path).and_then(|dir| dir.sync_all());
        Ok(next)
    }

    pub(crate) fn bump_generation(&mut self) -> Result<u64, AgentError> {
        let next = next_lock_generation(self.read_generation()?)?;
        self.write_generation_value_with(next, File::write_all)
    }
}

fn acquire_config_lock(config_dir: &Path) -> Result<McpConfigLockGuard, AgentError> {
    let resolved = fs::canonicalize(config_dir).map_err(io_to_agent_err)?;
    let dir = open_pinned_anchor(&resolved)?;
    let lock = lock_regular_file_in_dir(&dir, &resolved, MCP_CONFIG_LOCK_FILENAME)?;
    Ok(McpConfigLockGuard {
        _lock: lock,
        dir,
        dir_path: resolved,
    })
}

/// Runs `op` while holding the exclusive configuration lock over the resolved
/// and pinned profile root, without touching the auth staging directory.
pub(crate) fn with_mcp_config_lock_in<R>(
    config_dir: &Path,
    op: impl FnOnce(&mut McpConfigLockGuard) -> Result<R, AgentError>,
) -> Result<R, AgentError> {
    let mut lock = acquire_config_lock(config_dir)?;
    op(&mut lock)
}
