use std::borrow::Cow;

use shmem::proc_channel::{Receiver, Sendable, Sender};

/// Live collector statistics published to a local miniperf over the optional
/// shared-memory control channel. Remote ranks run file-only.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollectorStats {
    pub pid: u32,
    pub events: u64,
    pub dropped: u64,
    pub timestamp: u64,
}

impl Sendable for CollectorStats {
    fn as_raw_bytes(&self) -> Cow<'_, [u8]> {
        let mut bytes = Vec::with_capacity(28);
        bytes.extend_from_slice(&self.pid.to_le_bytes());
        bytes.extend_from_slice(&self.events.to_le_bytes());
        bytes.extend_from_slice(&self.dropped.to_le_bytes());
        bytes.extend_from_slice(&self.timestamp.to_le_bytes());
        Cow::Owned(bytes)
    }

    fn from_raw_bytes(bytes: Vec<u8>) -> Option<Self> {
        let bytes: [u8; 28] = bytes.try_into().ok()?;
        Some(Self {
            pid: u32::from_le_bytes(bytes[0..4].try_into().ok()?),
            events: u64::from_le_bytes(bytes[4..12].try_into().ok()?),
            dropped: u64::from_le_bytes(bytes[12..20].try_into().ok()?),
            timestamp: u64::from_le_bytes(bytes[20..28].try_into().ok()?),
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlCommand {
    Pause = 1,
    Resume = 2,
    Flush = 3,
}

impl Sendable for ControlCommand {
    fn as_raw_bytes(&self) -> Cow<'_, [u8]> {
        let tag = match self {
            Self::Pause => 1u8,
            Self::Resume => 2u8,
            Self::Flush => 3u8,
        };
        Cow::Owned(vec![tag])
    }

    fn from_raw_bytes(bytes: Vec<u8>) -> Option<Self> {
        if bytes.len() != 1 {
            return None;
        }
        match bytes[0] {
            1 => Some(Self::Pause),
            2 => Some(Self::Resume),
            3 => Some(Self::Flush),
            _ => None,
        }
    }
}

const STATS_CHANNEL_BYTES: usize = 64 * 1024;
const COMMAND_CHANNEL_BYTES: usize = 4 * 1024;

/// Collector side of the control plane; present only when
/// `MPERF_CONTROL_SHMEM` names a channel prefix.
pub struct ControlPlane {
    stats: Sender<CollectorStats>,
    commands: Receiver<ControlCommand>,
}

impl ControlPlane {
    pub fn create(pid: u32) -> Option<ControlPlane> {
        let prefix = std::env::var("MPERF_CONTROL_SHMEM").ok()?;
        let stats = Sender::new(&format!("{prefix}-{pid}-stats"), STATS_CHANNEL_BYTES).ok()?;
        let commands = Receiver::new(&format!("{prefix}-{pid}-cmd"), COMMAND_CHANNEL_BYTES).ok()?;
        Some(ControlPlane { stats, commands })
    }

    pub fn publish(&self, stats: CollectorStats) {
        let _ = self.stats.send_sync(&stats);
    }

    pub fn poll_command(&mut self) -> Option<ControlCommand> {
        self.commands.try_recv()
    }

    pub fn close(&self) {
        let _ = self.stats.close();
    }
}

/// miniperf side: attach to a collector's control channels.
pub struct ControlClient {
    stats: Receiver<CollectorStats>,
    commands: Sender<ControlCommand>,
}

impl ControlClient {
    pub fn attach(prefix: &str, pid: u32) -> std::io::Result<ControlClient> {
        Ok(ControlClient {
            stats: Receiver::attach(&format!("{prefix}-{pid}-stats"), STATS_CHANNEL_BYTES)?,
            commands: Sender::attach(&format!("{prefix}-{pid}-cmd"), COMMAND_CHANNEL_BYTES)?,
        })
    }

    pub fn latest_stats(&mut self) -> Option<CollectorStats> {
        let mut latest = None;
        while let Some(stats) = self.stats.try_recv() {
            latest = Some(stats);
        }
        latest
    }

    pub fn send(&self, command: ControlCommand) {
        let _ = self.commands.send_sync(&command);
    }
}
