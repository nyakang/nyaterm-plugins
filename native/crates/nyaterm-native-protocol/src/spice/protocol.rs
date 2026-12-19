use std::fmt;

use crate::relay::RelayEndpoint;
use crate::secret::SecretString;
use crate::spice::settings::{MAX_SPICE_MONITORS, SpiceEndpoint, SpiceSettings};
use serde::{Deserialize, Serialize};

use crate::spice::display::{SpiceDisplayId, SpiceMonitor, SpiceMonitorRequest, validate_monitors};
use crate::{RemotePoint, RemotePointerButton, RemoteWheelAxis};

pub const SPICE_PROTOCOL_VERSION: u16 = 1;
pub const MAX_SPICE_INPUT_BATCH: usize = 256;
pub const MAX_SPICE_CLIPBOARD_BYTES: usize = 512 * 1024;
pub const MAX_SPICE_TRANSFER_FILES: usize = 128;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpiceCredentialLifetime {
    #[default]
    Saved,
    /// A downloaded ticket has no refresh provider and cannot be auto-restored.
    Temporary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpiceSessionConfig {
    pub session_id: String,
    pub endpoint: SpiceEndpoint,
    pub username: SecretString,
    pub password: SecretString,
    pub settings: SpiceSettings,
    pub credential_lifetime: SpiceCredentialLifetime,
    /// Separate destinations are required when plaintext and TLS ports differ.
    /// With an HTTP CONNECT proxy, relays terminate at that proxy; the helper
    /// preserves CONNECT authentication and end-to-end SPICE TLS identity.
    pub tcp_relay: Option<RelayEndpoint>,
    pub tls_relay: Option<RelayEndpoint>,
}

impl SpiceSessionConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self
            .settings
            .disabled_channels
            .contains(&crate::spice::settings::SpiceChannel::Main)
        {
            return Err("SPICE main channel cannot be disabled");
        }
        if self.session_id.is_empty()
            || self.session_id.len() > 128
            || self.session_id.chars().any(char::is_control)
        {
            return Err("invalid SPICE session identity");
        }
        self.settings
            .security
            .validate(&self.endpoint)
            .map_err(|_| "invalid SPICE endpoint or security policy")?;
        if self.password.len() > 64 * 1024
            || self.username.len() > 4096
            || self.password.contains('\0')
            || self.username.contains('\0')
        {
            return Err("invalid SPICE authentication fields");
        }
        for relay in [&self.tcp_relay, &self.tls_relay].into_iter().flatten() {
            relay.validate()?;
        }
        Ok(())
    }

    pub fn can_reconnect(&self) -> bool {
        self.credential_lifetime == SpiceCredentialLifetime::Saved
            && self.settings.reconnect_attempts > 0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpiceMouseMode {
    #[default]
    Relative,
    Absolute,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpiceInput {
    Key {
        scan_code: u16,
        pressed: bool,
    },
    KeyLocks {
        caps_lock: bool,
        num_lock: bool,
        scroll_lock: bool,
    },
    Absolute {
        display: SpiceDisplayId,
        position: RemotePoint,
    },
    Relative {
        dx: i32,
        dy: i32,
    },
    Button {
        button: RemotePointerButton,
        pressed: bool,
    },
    Wheel {
        axis: RemoteWheelAxis,
        steps: i16,
    },
    ReleaseAll,
}

impl SpiceInput {
    pub fn validate(&self) -> bool {
        match self {
            Self::Key { scan_code, .. } => *scan_code != 0 && *scan_code <= 0x1ff,
            Self::Absolute { display, position } => {
                display.agent_id().is_some() && position.x < 16_384 && position.y < 16_384
            }
            Self::Relative { dx, dy } => dx.unsigned_abs() <= 32_767 && dy.unsigned_abs() <= 32_767,
            Self::Wheel { steps, .. } => steps.unsigned_abs() <= 120,
            _ => true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpiceCapabilities {
    /// Helper capability, independent of the guest agent. IPC 1 peers that
    /// predate selective presentation omit/ignore this field.
    #[serde(default)]
    pub selective_presentation: bool,
    pub agent_connected: bool,
    pub clipboard: bool,
    pub monitor_config: bool,
    pub file_transfer: bool,
    pub audio_playback: bool,
    pub mouse_mode: SpiceMouseMode,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpicePresentationTarget {
    pub monitor: SpiceMonitor,
    pub epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpiceSessionState {
    Connecting,
    Connected,
    Migrating,
    Disconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpiceErrorKind {
    Configuration,
    RuntimeMissing,
    Connection,
    Authentication,
    Certificate,
    TicketExpired,
    Protocol,
    ResourceLimit,
    AgentUnavailable,
    Clipboard,
    FileTransfer,
    Audio,
    HelperCrash,
    Timeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpiceTransferState {
    Running,
    Completed,
    Cancelled,
    Failed,
}

/// One session per process; frame and cursor packets use the display channel
/// number in their existing binary identity slot. Pixels never enter JSON.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpiceControl {
    Hello {
        version: u16,
    },
    HelloAck {
        version: u16,
    },
    Connect {
        config: Box<SpiceSessionConfig>,
    },
    Disconnect,
    Ping {
        sequence: u64,
    },
    Pong {
        sequence: u64,
    },
    Input {
        events: Vec<SpiceInput>,
    },
    Clipboard {
        text: SecretString,
    },
    Resize {
        monitors: Vec<SpiceMonitorRequest>,
    },
    SetVisible {
        visible: bool,
    },
    /// Sent only after selective_presentation was advertised. A new generation
    /// replaces an unfinished snapshot; None stops surface output.
    SetPresentationTarget {
        generation: u64,
        display: Option<SpiceDisplayId>,
    },
    /// Ordered after every pixel needed to cover the target. None means no
    /// usable surface exists; a later topology change permits another request.
    PresentationTargetReady {
        generation: u64,
        target: Option<SpicePresentationTarget>,
    },
    SetMuted {
        muted: bool,
    },
    Refresh,
    SendFiles {
        transfer_id: u64,
        paths: Vec<SecretString>,
    },
    CancelTransfer {
        transfer_id: u64,
    },
    State {
        state: SpiceSessionState,
    },
    Capabilities {
        capabilities: SpiceCapabilities,
    },
    Monitors {
        monitors: Vec<SpiceMonitor>,
    },
    SurfaceReset {
        channel: u32,
        epoch: u64,
        width: u32,
        height: u32,
    },
    SurfaceRemoved {
        channel: u32,
    },
    ClipboardOffer {
        text: SecretString,
    },
    TransferProgress {
        transfer_id: u64,
        completed: u64,
        total: u64,
        state: SpiceTransferState,
    },
    Error {
        error: SpiceErrorKind,
        fatal: bool,
    },
}

impl fmt::Debug for SpiceControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Commands, typed input, file paths, clipboard and credentials are
        // deliberately absent, even if a caller logs the whole message.
        f.debug_struct("SpiceControl")
            .field("variant", &std::mem::discriminant(self))
            .finish_non_exhaustive()
    }
}

impl SpiceControl {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::SetPresentationTarget {
                generation,
                display,
            } if *generation == 0 || display.is_some_and(|id| id.agent_id().is_none()) => {
                Err("invalid SPICE presentation target")
            }
            Self::PresentationTargetReady { generation, target } => {
                if *generation == 0 {
                    return Err("invalid SPICE target generation");
                }
                if let Some(target) = target {
                    target.monitor.validate()?;
                    if target.epoch == 0 || target.monitor.surface != 0 {
                        return Err("invalid SPICE target surface");
                    }
                }
                Ok(())
            }
            Self::Connect { config } => config.validate(),
            Self::Input { events } => {
                if events.len() > MAX_SPICE_INPUT_BATCH || events.iter().any(|e| !e.validate()) {
                    Err("invalid SPICE input batch")
                } else {
                    Ok(())
                }
            }
            Self::Clipboard { text } | Self::ClipboardOffer { text } => {
                if text.len() > MAX_SPICE_CLIPBOARD_BYTES || text.contains('\0') {
                    Err("invalid SPICE clipboard payload")
                } else {
                    Ok(())
                }
            }
            Self::Resize { monitors } => {
                if monitors.len() > MAX_SPICE_MONITORS {
                    return Err("too many SPICE monitor requests");
                }
                let mut ids = std::collections::HashSet::new();
                for monitor in monitors {
                    monitor.validate()?;
                    if !ids.insert(monitor.id.agent_id()) {
                        return Err("duplicate SPICE monitor request");
                    }
                }
                Ok(())
            }
            Self::Monitors { monitors } => validate_monitors(monitors),
            Self::SurfaceReset {
                channel,
                width,
                height,
                ..
            } => {
                if *channel > 255 {
                    return Err("invalid SPICE channel");
                }
                crate::validate_framebuffer_dimensions(
                    *width,
                    *height,
                    crate::spice::display::SPICE_FRAMEBUFFER_LIMITS,
                )
                .map(|_| ())
                .map_err(|_| "invalid SPICE framebuffer size")
            }
            Self::SurfaceRemoved { channel } if *channel > 255 => Err("invalid SPICE channel"),
            Self::SendFiles { paths, .. } => {
                if paths.is_empty()
                    || paths.len() > MAX_SPICE_TRANSFER_FILES
                    || paths
                        .iter()
                        .any(|p| p.is_empty() || p.len() > 32_768 || p.contains('\0'))
                {
                    Err("invalid SPICE file transfer request")
                } else {
                    Ok(())
                }
            }
            Self::TransferProgress {
                completed, total, ..
            } if completed > total => Err("invalid SPICE transfer progress"),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod presentation_tests {
    use crate::spice::display::{SpiceDisplayId, SpiceMonitor};
    use crate::spice::protocol::{
        SPICE_PROTOCOL_VERSION, SpiceCapabilities, SpiceControl, SpicePresentationTarget,
    };

    #[test]
    fn selective_presentation_is_an_optional_ipc_one_capability() {
        let old = r#"{"agent_connected":false,"clipboard":false,"monitor_config":false,"file_transfer":false,"audio_playback":false,"mouse_mode":"Relative"}"#;
        let capabilities: SpiceCapabilities = serde_json::from_str(old).unwrap();
        assert!(!capabilities.selective_presentation);
        assert_eq!(SPICE_PROTOCOL_VERSION, 1);
        // An IPC 1 application ignores the extra helper capability field.
        #[derive(serde::Deserialize)]
        struct LegacyCapabilities {
            agent_connected: bool,
            audio_playback: bool,
        }
        let bytes = serde_json::to_vec(&SpiceCapabilities {
            selective_presentation: true,
            ..Default::default()
        })
        .unwrap();
        let legacy: LegacyCapabilities = serde_json::from_slice(&bytes).unwrap();
        assert!(!legacy.agent_connected && !legacy.audio_playback);
    }

    #[test]
    fn target_barrier_round_trips_and_rejects_zero_generations_and_epochs() {
        let display = SpiceDisplayId {
            channel: 0,
            monitor: 1,
        };
        let target = SpicePresentationTarget {
            epoch: 2,
            monitor: SpiceMonitor {
                id: display,
                surface: 0,
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
        };
        for control in [
            SpiceControl::SetPresentationTarget {
                generation: 7,
                display: Some(display),
            },
            SpiceControl::SetPresentationTarget {
                generation: 8,
                display: None,
            },
            SpiceControl::PresentationTargetReady {
                generation: 7,
                target: Some(target.clone()),
            },
            SpiceControl::PresentationTargetReady {
                generation: 8,
                target: None,
            },
        ] {
            control.validate().unwrap();
            let bytes = serde_json::to_vec(&control).unwrap();
            assert_eq!(
                serde_json::from_slice::<SpiceControl>(&bytes).unwrap(),
                control
            );
        }
        assert!(
            SpiceControl::SetPresentationTarget {
                generation: 0,
                display: Some(display)
            }
            .validate()
            .is_err()
        );
        assert!(
            SpiceControl::PresentationTargetReady {
                generation: 1,
                target: Some(SpicePresentationTarget { epoch: 0, ..target })
            }
            .validate()
            .is_err()
        );
    }
}
