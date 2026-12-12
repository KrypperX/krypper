//! Shared fixed status and acknowledgement protocol for the in-sandbox runner.

use std::io;

pub const STATUS_FD: i32 = 204;
pub const ACK_FD: i32 = 205;
pub const NETWORK_HANDOFF_FD: i32 = 208;
pub const ACK_FRAME: &[u8; 8] = b"KRYACK1\n";
pub const STATUS_FRAME_LEN: usize = 28;
pub const BROKER_READY_FRAME_LEN: usize = 20;
pub const MIN_LANDLOCK_ABI: i32 = 3;
pub const MAX_LANDLOCK_ABI: i32 = 12;
const STATUS_MAGIC: &[u8; 8] = b"KRYLLND2";
const STATUS_PROTOCOL_VERSION: u16 = 2;
const BROKER_READY_MAGIC: &[u8; 8] = b"KRYBRKR1";
const BROKER_READY_PROTOCOL_VERSION: u16 = 1;
const BROKER_FILESYSTEM_CONFINED: u8 = 1 << 0;
const BROKER_SECCOMP_APPLIED: u8 = 1 << 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunnerStatus {
    Applied {
        abi: i32,
    },
    BoundedWorkspaceApplied {
        abi: i32,
    },
    ManagedConnectApplied {
        payload_landlock_abi: i32,
        broker_landlock_abi: i32,
        broker_filesystem_confined: bool,
        broker_seccomp_applied: bool,
        proxy_port: u16,
    },
    Unavailable {
        abi: Option<i32>,
    },
    Failed {
        errno: i32,
    },
}

/// Evidence returned by the host-side managed CONNECT broker after its setup is complete.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BrokerReady {
    pub landlock_abi: i32,
    pub filesystem_confined: bool,
    pub seccomp_applied: bool,
    pub proxy_port: u16,
}

pub fn encode_broker_ready(ready: BrokerReady) -> [u8; BROKER_READY_FRAME_LEN] {
    let mut frame = [0u8; BROKER_READY_FRAME_LEN];
    frame[..8].copy_from_slice(BROKER_READY_MAGIC);
    frame[8..10].copy_from_slice(&BROKER_READY_PROTOCOL_VERSION.to_be_bytes());
    frame[10] = (u8::from(ready.filesystem_confined) * BROKER_FILESYSTEM_CONFINED)
        | (u8::from(ready.seccomp_applied) * BROKER_SECCOMP_APPLIED);
    frame[12..16].copy_from_slice(&(ready.landlock_abi as u32).to_be_bytes());
    frame[16..18].copy_from_slice(&ready.proxy_port.to_be_bytes());
    frame
}

pub fn decode_broker_ready(frame: &[u8]) -> io::Result<BrokerReady> {
    if frame.len() != BROKER_READY_FRAME_LEN
        || &frame[..8] != BROKER_READY_MAGIC
        || u16::from_be_bytes([frame[8], frame[9]]) != BROKER_READY_PROTOCOL_VERSION
        || frame[11] != 0
        || frame[18..20] != [0, 0]
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "managed broker readiness frame is malformed or unsupported",
        ));
    }
    let flags = frame[10];
    let landlock_abi = u32::from_be_bytes(frame[12..16].try_into().expect("fixed ABI field"));
    let proxy_port = u16::from_be_bytes(frame[16..18].try_into().expect("fixed port field"));
    if flags != (BROKER_FILESYSTEM_CONFINED | BROKER_SECCOMP_APPLIED)
        || !(MIN_LANDLOCK_ABI as u32..=MAX_LANDLOCK_ABI as u32).contains(&landlock_abi)
        || proxy_port == 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "managed broker readiness does not prove required confinement",
        ));
    }
    Ok(BrokerReady {
        landlock_abi: landlock_abi as i32,
        filesystem_confined: flags & BROKER_FILESYSTEM_CONFINED != 0,
        seccomp_applied: flags & BROKER_SECCOMP_APPLIED != 0,
        proxy_port,
    })
}

pub fn encode_status(status: RunnerStatus) -> [u8; STATUS_FRAME_LEN] {
    let (kind, abi, data, broker_abi, broker_flags) = match status {
        RunnerStatus::Applied { abi } => (1, abi as u32, 0, 0, 0),
        RunnerStatus::BoundedWorkspaceApplied { abi } => (5, abi as u32, 0, 0, 0),
        RunnerStatus::ManagedConnectApplied {
            payload_landlock_abi,
            broker_landlock_abi,
            broker_filesystem_confined,
            broker_seccomp_applied,
            proxy_port,
        } => (
            4,
            payload_landlock_abi as u32,
            i32::from(proxy_port),
            broker_landlock_abi as u32,
            (u8::from(broker_filesystem_confined) * BROKER_FILESYSTEM_CONFINED)
                | (u8::from(broker_seccomp_applied) * BROKER_SECCOMP_APPLIED),
        ),
        RunnerStatus::Unavailable { abi } => (2, abi.unwrap_or(0) as u32, 0, 0, 0),
        RunnerStatus::Failed { errno } => (3, 0, errno, 0, 0),
    };
    let mut frame = [0u8; STATUS_FRAME_LEN];
    frame[..8].copy_from_slice(STATUS_MAGIC);
    frame[8..10].copy_from_slice(&STATUS_PROTOCOL_VERSION.to_be_bytes());
    frame[10] = kind;
    frame[12..16].copy_from_slice(&abi.to_be_bytes());
    frame[16..20].copy_from_slice(&data.to_be_bytes());
    frame[20..24].copy_from_slice(&broker_abi.to_be_bytes());
    frame[24] = broker_flags;
    frame
}

pub fn decode_status(frame: &[u8]) -> io::Result<RunnerStatus> {
    if frame.len() != STATUS_FRAME_LEN
        || &frame[..8] != STATUS_MAGIC
        || u16::from_be_bytes([frame[8], frame[9]]) != STATUS_PROTOCOL_VERSION
        || frame[11] != 0
        || frame[25..28] != [0, 0, 0]
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "runner status frame is malformed or unsupported",
        ));
    }
    let abi_raw = u32::from_be_bytes(frame[12..16].try_into().expect("fixed ABI field"));
    let data = i32::from_be_bytes(frame[16..20].try_into().expect("fixed data field"));
    let broker_abi_raw =
        u32::from_be_bytes(frame[20..24].try_into().expect("fixed broker ABI field"));
    let broker_flags = frame[24];
    match frame[10] {
        1 | 5
            if (MIN_LANDLOCK_ABI as u32..=MAX_LANDLOCK_ABI as u32).contains(&abi_raw)
                && data == 0
                && broker_abi_raw == 0
                && broker_flags == 0 =>
        {
            let abi = abi_raw as i32;
            Ok(if frame[10] == 5 {
                RunnerStatus::BoundedWorkspaceApplied { abi }
            } else {
                RunnerStatus::Applied { abi }
            })
        }
        4 if (MIN_LANDLOCK_ABI as u32..=MAX_LANDLOCK_ABI as u32).contains(&abi_raw)
            && (MIN_LANDLOCK_ABI as u32..=MAX_LANDLOCK_ABI as u32).contains(&broker_abi_raw)
            && broker_flags == (BROKER_FILESYSTEM_CONFINED | BROKER_SECCOMP_APPLIED)
            && (1..=u16::MAX as i32).contains(&data) =>
        {
            Ok(RunnerStatus::ManagedConnectApplied {
                payload_landlock_abi: abi_raw as i32,
                broker_landlock_abi: broker_abi_raw as i32,
                broker_filesystem_confined: true,
                broker_seccomp_applied: true,
                proxy_port: data as u16,
            })
        }
        2 if data == 0 && broker_abi_raw == 0 && broker_flags == 0 => {
            Ok(RunnerStatus::Unavailable {
                abi: i32::try_from(abi_raw).ok().filter(|abi| *abi > 0),
            })
        }
        3 if abi_raw == 0 && data > 0 && broker_abi_raw == 0 && broker_flags == 0 => {
            Ok(RunnerStatus::Failed { errno: data })
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "runner status frame contains an invalid status",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        decode_broker_ready, decode_status, encode_broker_ready, encode_status, BrokerReady,
        RunnerStatus,
    };

    #[test]
    fn broker_ready_codec_requires_versioned_confinement_evidence() {
        let ready = BrokerReady {
            landlock_abi: 3,
            filesystem_confined: true,
            seccomp_applied: true,
            proxy_port: 43123,
        };
        assert_eq!(
            decode_broker_ready(&encode_broker_ready(ready)).unwrap(),
            ready
        );

        let mut unsupported_version = encode_broker_ready(ready);
        unsupported_version[9] = 2;
        assert!(decode_broker_ready(&unsupported_version).is_err());

        let mut missing_filesystem_confinement = encode_broker_ready(ready);
        missing_filesystem_confinement[10] &= !1;
        assert!(decode_broker_ready(&missing_filesystem_confinement).is_err());

        let mut missing_seccomp = encode_broker_ready(ready);
        missing_seccomp[10] &= !2;
        assert!(decode_broker_ready(&missing_seccomp).is_err());

        let mut unsupported_abi = encode_broker_ready(ready);
        unsupported_abi[15] = 2;
        assert!(decode_broker_ready(&unsupported_abi).is_err());

        let mut zero_port = encode_broker_ready(ready);
        zero_port[16..18].copy_from_slice(&0u16.to_be_bytes());
        assert!(decode_broker_ready(&zero_port).is_err());

        let mut reserved = encode_broker_ready(ready);
        reserved[11] = 1;
        assert!(decode_broker_ready(&reserved).is_err());
        let mut unknown_flags = encode_broker_ready(ready);
        unknown_flags[10] |= 4;
        assert!(decode_broker_ready(&unknown_flags).is_err());
        assert!(decode_broker_ready(&encode_broker_ready(ready)[..19]).is_err());
    }

    #[test]
    fn status_codec_accepts_only_known_versioned_states() {
        assert_eq!(
            decode_status(&encode_status(RunnerStatus::BoundedWorkspaceApplied {
                abi: 12
            }))
            .unwrap(),
            RunnerStatus::BoundedWorkspaceApplied { abi: 12 }
        );
        assert!(
            decode_status(&encode_status(RunnerStatus::BoundedWorkspaceApplied {
                abi: 2
            }))
            .is_err()
        );
        assert_eq!(
            decode_status(&encode_status(RunnerStatus::Applied { abi: 12 })).unwrap(),
            RunnerStatus::Applied { abi: 12 }
        );
        assert_eq!(
            decode_status(&encode_status(RunnerStatus::Unavailable { abi: None })).unwrap(),
            RunnerStatus::Unavailable { abi: None }
        );
        assert_eq!(
            decode_status(&encode_status(RunnerStatus::ManagedConnectApplied {
                payload_landlock_abi: 12,
                broker_landlock_abi: 3,
                broker_filesystem_confined: true,
                broker_seccomp_applied: true,
                proxy_port: 43123,
            }))
            .unwrap(),
            RunnerStatus::ManagedConnectApplied {
                payload_landlock_abi: 12,
                broker_landlock_abi: 3,
                broker_filesystem_confined: true,
                broker_seccomp_applied: true,
                proxy_port: 43123,
            }
        );
        assert_eq!(
            decode_status(&encode_status(RunnerStatus::Failed { errno: libc::EPERM })).unwrap(),
            RunnerStatus::Failed { errno: libc::EPERM }
        );
        assert!(decode_status(&encode_status(RunnerStatus::Applied { abi: 2 })).is_err());
        assert!(
            decode_status(&encode_status(RunnerStatus::ManagedConnectApplied {
                payload_landlock_abi: 12,
                broker_landlock_abi: 3,
                broker_filesystem_confined: false,
                broker_seccomp_applied: true,
                proxy_port: 0,
            }))
            .is_err()
        );
        assert!(decode_status(&encode_status(RunnerStatus::Failed { errno: 0 })).is_err());

        let mut missing_broker_seccomp = encode_status(RunnerStatus::ManagedConnectApplied {
            payload_landlock_abi: 12,
            broker_landlock_abi: 3,
            broker_filesystem_confined: true,
            broker_seccomp_applied: true,
            proxy_port: 43123,
        });
        missing_broker_seccomp[24] &= !2;
        assert!(decode_status(&missing_broker_seccomp).is_err());

        let mut unsupported_broker_abi = encode_status(RunnerStatus::ManagedConnectApplied {
            payload_landlock_abi: 12,
            broker_landlock_abi: 3,
            broker_filesystem_confined: true,
            broker_seccomp_applied: true,
            proxy_port: 43123,
        });
        unsupported_broker_abi[23] = 2;
        assert!(decode_status(&unsupported_broker_abi).is_err());

        let mut unknown = encode_status(RunnerStatus::Applied { abi: 12 });
        unknown[9] = 3;
        assert!(decode_status(&unknown).is_err());
    }
}
