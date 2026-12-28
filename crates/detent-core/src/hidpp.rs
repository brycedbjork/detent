use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{DeviceConfig, WheelMode};
use crate::events::ThumbButton;

/// Logitech USB Vendor ID.
pub const LOGITECH_VID: u16 = 0x046D;
/// Logi Bolt USB Receiver Product ID.
pub const BOLT_RECEIVER_PID: u16 = 0xC548;
/// Common Logitech Unifying / Nano Receiver Product IDs.
pub const UNIFYING_RECEIVER_PIDS: &[u16] = &[0xC52B, 0xC532, 0xC534, 0xC539];
/// Logitech HID++ vendor-specific usage page.
pub const HIDPP_USAGE_PAGE: u16 = 0xFF00;

/// HID++ 2.0 report IDs.
pub const REPORT_ID_SHORT: u8 = 0x10;
pub const REPORT_ID_LONG: u8 = 0x11;
pub const SHORT_REPORT_LEN: usize = 7;
pub const LONG_REPORT_LEN: usize = 20;

/// Software ID nibble placed in the lower 4 bits of the function/ASE byte to correlate replies.
pub const SW_ID: u8 = 0x0A;

/// Well-known HID++ 2.0 feature IDs needed for Logitech mice.
pub const FEATURE_ROOT: u16 = 0x0000;
pub const FEATURE_FEATURE_SET: u16 = 0x0001;
pub const FEATURE_DEVICE_NAME: u16 = 0x0005;
pub const FEATURE_BATTERY_STATUS: u16 = 0x1000;
pub const FEATURE_UNIFIED_BATTERY: u16 = 0x1004;
pub const FEATURE_SMARTSHIFT: u16 = 0x2110;
pub const FEATURE_SMARTSHIFT_ENHANCED: u16 = 0x2111;
pub const FEATURE_HIRES_WHEEL: u16 = 0x2121;
pub const FEATURE_THUMB_WHEEL: u16 = 0x2150;
pub const FEATURE_REPROG_CONTROLS_V4: u16 = 0x1B04;
/// Logitech MX Master 3 / 3S / 4 dedicated gesture button CID (`195`).
pub const CID_GESTURE_BUTTON: u16 = 0x00C3;
/// The separate pressure-sensitive thumb pad on MX Master 4. The whole pad reports this one CID.
pub const CID_HAPTIC_PANEL: u16 = 0x01A0;

/// The diverted thumb button held in a report. The gesture button wins if both are down.
pub fn held_thumb_button(cids: &[u16; 4], cfg: &DeviceConfig) -> Option<ThumbButton> {
    if cfg.divert_gesture_button && cids.contains(&CID_GESTURE_BUTTON) {
        Some(ThumbButton::Gesture)
    } else if cfg.divert_haptic_panel && cids.contains(&CID_HAPTIC_PANEL) {
        Some(ThumbButton::HapticPanel)
    } else {
        None
    }
}

#[derive(Debug, Error)]
pub enum HidError {
    #[error("HID transport I/O error: {0}")]
    Io(String),
    #[error("HID++ request timed out after {0}ms")]
    Timeout(u32),
    #[error("HID++ device error code 0x{0:02x}")]
    DeviceError(u8),
    #[error("malformed HID++ response")]
    Malformed,
    #[error("feature 0x{0:04x} not supported on this device")]
    UnsupportedFeature(u16),
}

/// OS-agnostic transport abstraction for exchanging raw HID++ reports.
pub trait HidTransport: Send + Sync {
    fn send(&self, report: &[u8]) -> Result<(), HidError>;
    fn send_and_recv(&self, report: &[u8], timeout_ms: u32) -> Result<Vec<u8>, HidError>;
}

/// HID++ `0x0005` Device Type classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceType {
    Keyboard,
    RemoteControl,
    Numpad,
    Mouse,
    Touchpad,
    Trackball,
    Presenter,
    Receiver,
    Unknown(u8),
}

impl From<u8> for DeviceType {
    fn from(code: u8) -> Self {
        match code {
            0 => Self::Keyboard,
            1 => Self::RemoteControl,
            2 => Self::Numpad,
            3 => Self::Mouse,
            4 => Self::Touchpad,
            5 => Self::Trackball,
            6 => Self::Presenter,
            7 => Self::Receiver,
            other => Self::Unknown(other),
        }
    }
}

/// Feature indices resolved via `0x0000` Root on a specific device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureTable {
    pub device_name: Option<u8>,
    pub unified_battery: Option<u8>,
    pub battery_status: Option<u8>,
    pub smartshift_enhanced: Option<u8>,
    pub smartshift: Option<u8>,
    pub hires_wheel: Option<u8>,
    pub thumb_wheel: Option<u8>,
    pub reprog_controls: Option<u8>,
}

/// Metadata discovered by probing a HID++ 2.0 device slot or Bolt receiver pairing table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbedDevice {
    /// Receiver slot index (`1..=6` on Bolt/Unifying, `0xFF` on direct Bluetooth/USB).
    pub device_index: u8,
    /// Wireless Product ID from receiver pairing table when available (e.g. `0xB034` for MX Master 3S).
    pub wpid: Option<u16>,
    /// Whether the wireless device answered a live HID++ 2.0 ping (false if currently asleep).
    pub awake: bool,
    pub protocol_major: u8,
    pub protocol_minor: u8,
    pub name: String,
    pub device_type: DeviceType,
    pub battery_percent: Option<u8>,
    pub features: FeatureTable,
}

impl ProbedDevice {
    /// Returns true if this probed device is a mouse matching the user's `[device]` config.
    /// Keyboards on the same Bolt receiver (e.g. MX Mechanical Mini) are always skipped.
    pub fn matches_target(&self, cfg: &DeviceConfig) -> bool {
        if matches!(
            self.device_type,
            DeviceType::Keyboard | DeviceType::Numpad | DeviceType::Receiver
        ) {
            return false;
        }
        let lower = self.name.to_ascii_lowercase();
        if lower.contains("keyboard") || lower.contains("mchncl") || lower.contains("mx keys") {
            return false;
        }
        if let Some(filter) = cfg.match_product.as_deref()
            && !filter.trim().is_empty()
        {
            return lower.contains(&filter.to_ascii_lowercase());
        }
        matches!(self.device_type, DeviceType::Mouse | DeviceType::Trackball)
            || self.features.hires_wheel.is_some()
            || self.features.thumb_wheel.is_some()
    }
}

/// Asynchronous HID++ 2.0 notifications parsed from incoming HID reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HidppEvent {
    /// Receiver reports a paired wireless device just woke or reconnected (`sub_id = 0x41`).
    DeviceConnected { device_index: u8 },
    /// Receiver reports a paired wireless device went offline/asleep.
    DeviceDisconnected { device_index: u8 },
    /// Diverted optical thumb wheel report (`0x2150`, fn `0x00`).
    ThumbWheel {
        device_index: u8,
        /// Signed optical rotation ticks (big-endian `i16`).
        delta: i16,
        /// Finger resting on capacitive thumb wheel, if supported.
        touch: bool,
        /// Single tap event, if supported.
        single_tap: bool,
    },
    /// Diverted programmable button state change (`0x1B04`, fn `0x00`).
    /// Contains up to 4 currently held control IDs (`0` = empty slot).
    DivertedButtons { device_index: u8, cids: [u16; 4] },
}

/// Pure HID++ 2.0 packet builder and session controller.
pub struct HidppClient;

impl HidppClient {
    /// Build a 7-byte short HID++ 2.0 request packet.
    pub fn build_short(
        device_index: u8,
        feature_index: u8,
        function_id: u8,
        params: [u8; 3],
    ) -> [u8; SHORT_REPORT_LEN] {
        [
            REPORT_ID_SHORT,
            device_index,
            feature_index,
            ((function_id & 0x0F) << 4) | (SW_ID & 0x0F),
            params[0],
            params[1],
            params[2],
        ]
    }

    /// Build a 20-byte long HID++ 2.0 request packet.
    pub fn build_long(
        device_index: u8,
        feature_index: u8,
        function_id: u8,
        params: &[u8],
    ) -> [u8; LONG_REPORT_LEN] {
        let mut buf = [0u8; LONG_REPORT_LEN];
        buf[0] = REPORT_ID_LONG;
        buf[1] = device_index;
        buf[2] = feature_index;
        buf[3] = ((function_id & 0x0F) << 4) | (SW_ID & 0x0F);
        let n = params.len().min(LONG_REPORT_LEN - 4);
        buf[4..4 + n].copy_from_slice(&params[..n]);
        buf
    }

    fn request(
        transport: &dyn HidTransport,
        device_index: u8,
        feature_index: u8,
        function_id: u8,
        params: &[u8],
        timeout_ms: u32,
    ) -> Result<Vec<u8>, HidError> {
        let pkt = Self::build_long(device_index, feature_index, function_id, params);
        let resp = transport.send_and_recv(&pkt, timeout_ms)?;
        if resp.len() < 7 {
            return Err(HidError::Malformed);
        }
        // HID++ 2.0 error report: feature_index == 0xFF
        if resp[2] == 0xFF {
            return Err(HidError::DeviceError(resp[5]));
        }
        // HID++ 1.0 error report: feature_index == 0x8F
        if resp[2] == 0x8F {
            return Err(HidError::DeviceError(resp[5]));
        }
        Ok(resp)
    }

    /// Look up a 16-bit feature ID's runtime index on `device_index` via Root (`0x0000`, fn `0x00`).
    pub fn get_feature_index(
        transport: &dyn HidTransport,
        device_index: u8,
        feature_id: u16,
    ) -> Result<Option<u8>, HidError> {
        let hi = (feature_id >> 8) as u8;
        let lo = (feature_id & 0xFF) as u8;
        let resp = Self::request(transport, device_index, 0x00, 0x00, &[hi, lo, 0x00], 250)?;
        let idx = resp[4];
        Ok((idx != 0).then_some(idx))
    }

    /// Decode a Logi Bolt `0x83 0xB5` pairing info reply (`param = 0x50 + slot`)
    /// returning `(DeviceType, wpid)`.
    pub fn parse_bolt_pairing_info(resp: &[u8]) -> Option<(DeviceType, u16)> {
        if resp.len() < 8 || resp[2] != 0x83 || resp[3] != 0xB5 || (resp[4] & 0xF0) != 0x50 {
            return None;
        }
        let dtype = match resp[5] & 0x0F {
            1 => DeviceType::Keyboard,
            2 => DeviceType::Mouse,
            3 => DeviceType::Numpad,
            4 => DeviceType::Presenter,
            7 => DeviceType::Trackball,
            8 => DeviceType::Touchpad,
            other => DeviceType::Unknown(other),
        };
        let wpid = u16::from_le_bytes([resp[6], resp[7]]);
        Some((dtype, wpid))
    }

    /// Decode a Logi Bolt `0x83 0xB5` device name reply (`param = 0x60 + slot, 0x01`).
    pub fn parse_bolt_device_name(resp: &[u8]) -> Option<String> {
        if resp.len() < 8 || resp[2] != 0x83 || resp[3] != 0xB5 || (resp[4] & 0xF0) != 0x60 {
            return None;
        }
        let nlen = (resp[6] as usize).min(resp.len().saturating_sub(7));
        if nlen == 0 {
            return None;
        }
        let name = String::from_utf8_lossy(&resp[7..7 + nlen])
            .trim_end_matches('\0')
            .trim()
            .to_string();
        (!name.is_empty()).then_some(name)
    }

    /// Query a Logi Bolt receiver's flash pairing table for `slot` (`1..=6`).
    /// Works even while the paired mouse or keyboard is asleep.
    pub fn probe_bolt_slot(
        transport: &dyn HidTransport,
        slot: u8,
    ) -> Result<Option<(DeviceType, u16, String)>, HidError> {
        if !(1..=6).contains(&slot) {
            return Ok(None);
        }
        let pair_req = [REPORT_ID_SHORT, 0xFF, 0x83, 0xB5, 0x50 + slot, 0x00, 0x00];
        let pair_resp = match transport.send_and_recv(&pair_req, 120) {
            Ok(r) if r.len() >= 8 && r[2] == 0x83 => r,
            _ => return Ok(None),
        };
        let Some((dtype, wpid)) = Self::parse_bolt_pairing_info(&pair_resp) else {
            return Ok(None);
        };

        let name_req = [REPORT_ID_SHORT, 0xFF, 0x83, 0xB5, 0x60 + slot, 0x01, 0x00];
        let name = transport
            .send_and_recv(&name_req, 120)
            .ok()
            .and_then(|r| Self::parse_bolt_device_name(&r))
            .unwrap_or_else(|| format!("Logi Bolt Device #{slot}"));

        Ok(Some((dtype, wpid, name)))
    }

    /// Probe a receiver slot (`1..=6`) or direct Bluetooth device (`0xFF`).
    /// Combines Bolt receiver flash info (works while asleep) with live HID++ 2.0 feature discovery.
    pub fn probe_slot(
        transport: &dyn HidTransport,
        device_index: u8,
    ) -> Result<Option<ProbedDevice>, HidError> {
        let bolt_meta = if (1..=6).contains(&device_index) {
            Self::probe_bolt_slot(transport, device_index)
                .ok()
                .flatten()
        } else {
            None
        };

        // Root::ping (feature 0x00, fn 0x01) with marker byte 0x5A
        let ping = match Self::request(
            transport,
            device_index,
            0x00,
            0x01,
            &[0x00, 0x00, 0x5A],
            180,
        ) {
            Ok(r) => Some(r),
            Err(HidError::Timeout(_)) | Err(HidError::DeviceError(_)) => None,
            Err(e) => return Err(e),
        };

        let Some(ping) = ping else {
            if let Some((dtype, wpid, name)) = bolt_meta {
                return Ok(Some(ProbedDevice {
                    device_index,
                    wpid: Some(wpid),
                    awake: false,
                    protocol_major: 4,
                    protocol_minor: 5,
                    name,
                    device_type: dtype,
                    battery_percent: None,
                    features: FeatureTable::default(),
                }));
            }
            return Ok(None);
        };

        let protocol_major = ping[4];
        let protocol_minor = ping[5];

        let features = FeatureTable {
            device_name: Self::get_feature_index(transport, device_index, FEATURE_DEVICE_NAME)
                .ok()
                .flatten(),
            unified_battery: Self::get_feature_index(
                transport,
                device_index,
                FEATURE_UNIFIED_BATTERY,
            )
            .ok()
            .flatten(),
            battery_status: Self::get_feature_index(
                transport,
                device_index,
                FEATURE_BATTERY_STATUS,
            )
            .ok()
            .flatten(),
            smartshift_enhanced: Self::get_feature_index(
                transport,
                device_index,
                FEATURE_SMARTSHIFT_ENHANCED,
            )
            .ok()
            .flatten(),
            smartshift: Self::get_feature_index(transport, device_index, FEATURE_SMARTSHIFT)
                .ok()
                .flatten(),
            hires_wheel: Self::get_feature_index(transport, device_index, FEATURE_HIRES_WHEEL)
                .ok()
                .flatten(),
            thumb_wheel: Self::get_feature_index(transport, device_index, FEATURE_THUMB_WHEEL)
                .ok()
                .flatten(),
            reprog_controls: Self::get_feature_index(
                transport,
                device_index,
                FEATURE_REPROG_CONTROLS_V4,
            )
            .ok()
            .flatten(),
        };

        let (name, device_type) = if let Some(name_idx) = features.device_name {
            let name = Self::read_device_name(transport, device_index, name_idx)
                .ok()
                .or_else(|| bolt_meta.as_ref().map(|(_, _, n)| n.clone()))
                .unwrap_or_else(|| format!("Logitech Device #{device_index}"));
            let dtype = Self::request(transport, device_index, name_idx, 0x02, &[], 200)
                .map(|r| DeviceType::from(r[4]))
                .ok()
                .or_else(|| bolt_meta.as_ref().map(|(t, _, _)| *t))
                .unwrap_or(DeviceType::Unknown(0xFF));
            (name, dtype)
        } else if let Some((dtype, _, name)) = &bolt_meta {
            (name.clone(), *dtype)
        } else {
            (
                format!("Logitech HID++ #{device_index}"),
                DeviceType::Unknown(0xFF),
            )
        };

        let battery_percent = Self::read_battery(transport, device_index, &features);

        Ok(Some(ProbedDevice {
            device_index,
            wpid: bolt_meta.map(|(_, w, _)| w),
            awake: true,
            protocol_major,
            protocol_minor,
            name,
            device_type,
            battery_percent,
            features,
        }))
    }

    fn read_device_name(
        transport: &dyn HidTransport,
        device_index: u8,
        name_idx: u8,
    ) -> Result<String, HidError> {
        let len_resp = Self::request(transport, device_index, name_idx, 0x00, &[], 200)?;
        let total_len = (len_resp[4] as usize).min(64);
        let mut bytes = Vec::with_capacity(total_len);
        let mut offset = 0usize;
        while offset < total_len {
            let chunk = Self::request(
                transport,
                device_index,
                name_idx,
                0x01,
                &[offset as u8],
                200,
            )?;
            let avail = chunk.len().saturating_sub(4);
            let take = avail.min(total_len - offset);
            bytes.extend_from_slice(&chunk[4..4 + take]);
            offset += take;
            if take == 0 {
                break;
            }
        }
        Ok(String::from_utf8_lossy(&bytes)
            .trim_end_matches('\0')
            .trim()
            .to_string())
    }

    fn read_battery(
        transport: &dyn HidTransport,
        device_index: u8,
        features: &FeatureTable,
    ) -> Option<u8> {
        if let Some(idx) = features.unified_battery
            && let Ok(resp) = Self::request(transport, device_index, idx, 0x01, &[], 200)
        {
            let pct = resp[4];
            if pct <= 100 {
                return Some(pct);
            }
        }
        if let Some(idx) = features.battery_status
            && let Ok(resp) = Self::request(transport, device_index, idx, 0x00, &[], 200)
        {
            let pct = resp[4];
            if pct <= 100 {
                return Some(pct);
            }
        }
        None
    }

    /// Apply SmartShift (`0x2111`/`0x2110`), HiResWheel (`0x2121`), and ThumbWheel (`0x2150`)
    /// settings to a matched mouse. Safe to re-run on wake/reconnect.
    pub fn apply_config(
        transport: &dyn HidTransport,
        device: &ProbedDevice,
        cfg: &DeviceConfig,
    ) -> Result<(), HidError> {
        Self::configure(transport, device, cfg, |_, error| Err(error))
    }

    /// A rejected optional setting must not take unrelated controls offline.
    /// Daemons can report device errors and continue. Transport errors remain fatal.
    pub fn configure(
        transport: &dyn HidTransport,
        device: &ProbedDevice,
        cfg: &DeviceConfig,
        mut rejected: impl FnMut(&'static str, HidError) -> Result<(), HidError>,
    ) -> Result<(), HidError> {
        let mut apply = |name, result| match result {
            Err(error @ HidError::DeviceError(_)) => rejected(name, error),
            other => other,
        };

        apply(
            "wheel mode",
            Self::apply_clutch(
                transport,
                device,
                cfg.wheel_mode,
                cfg.smartshift_threshold,
                cfg.torque,
            ),
        )?;
        let slot = device.device_index;
        if let Some(idx) = device.features.hires_wheel {
            let mode = if cfg.hi_res_wheel { 0x02 } else { 0 };
            apply(
                "high-resolution wheel",
                Self::request(transport, slot, idx, 2, &[mode], 250).map(|_| ()),
            )?;
        }
        if let Some(idx) = device.features.thumb_wheel {
            apply(
                "thumb wheel",
                Self::request(
                    transport,
                    slot,
                    idx,
                    2,
                    &[u8::from(cfg.divert_thumb), 0],
                    250,
                )
                .map(|_| ()),
            )?;
        }
        if let Some(idx) = device.features.reprog_controls {
            let master4 = device.name.to_ascii_lowercase().contains("mx master 4");
            let gesture = Self::set_diversion(
                transport,
                slot,
                idx,
                CID_GESTURE_BUTTON,
                cfg.divert_gesture_button,
            );
            // Some older devices expose ReprogControls without a gesture button.
            if master4 {
                apply("gesture button", gesture)?;
                apply(
                    "haptic thumb panel",
                    Self::set_diversion(
                        transport,
                        slot,
                        idx,
                        CID_HAPTIC_PANEL,
                        cfg.divert_haptic_panel,
                    ),
                )?;
            }
        }
        Ok(())
    }

    /// Read the temporary diversion flag from ReprogControlsV4.
    pub fn diversion_enabled(
        transport: &dyn HidTransport,
        device: &ProbedDevice,
        cid: u16,
    ) -> Result<bool, HidError> {
        let idx = device
            .features
            .reprog_controls
            .ok_or(HidError::UnsupportedFeature(FEATURE_REPROG_CONTROLS_V4))?;
        let reply = Self::request(
            transport,
            device.device_index,
            idx,
            2,
            &cid.to_be_bytes(),
            250,
        )?;
        if reply[4..6] != cid.to_be_bytes() {
            return Err(HidError::Malformed);
        }
        Ok(reply[6] & 1 != 0)
    }

    fn set_diversion(
        transport: &dyn HidTransport,
        slot: u8,
        idx: u8,
        cid: u16,
        divert: bool,
    ) -> Result<(), HidError> {
        let [hi, lo] = cid.to_be_bytes();
        // ReprogControlsV4 setCidReporting: update temporary diversion only.
        let flags = 0x02 | u8::from(divert);
        Self::request(transport, slot, idx, 3, &[hi, lo, flags, 0, 0], 250)?;
        Ok(())
    }

    /// Update only the MagSpeed solenoid clutch mode (`free_spin`, `ratchet`, `smart_shift`).
    pub fn apply_clutch(
        transport: &dyn HidTransport,
        device: &ProbedDevice,
        mode: WheelMode,
        threshold: u8,
        torque: u8,
    ) -> Result<(), HidError> {
        let (wheel_mode_byte, auto_disengage) = match mode {
            WheelMode::FreeSpin => (0x01, 0xFF),
            WheelMode::Ratchet => (0x02, 0xFF),
            WheelMode::SmartShift => (0x02, threshold.clamp(1, 50)),
        };

        if let Some(idx) = device.features.smartshift_enhanced {
            // Enhanced has THREE fields. Byte 3 is torque, not another
            // threshold. A duplicate 0xff here makes Master 4 reject free-spin.
            let capabilities = Self::request(transport, device.device_index, idx, 0, &[], 250)?;
            let torque = if capabilities[4] & 1 != 0 {
                torque.clamp(1, 100)
            } else {
                0
            };
            Self::request(
                transport,
                device.device_index,
                idx,
                2,
                &[wheel_mode_byte, auto_disengage, torque],
                250,
            )?;
            return Ok(());
        }

        if let Some(idx) = device.features.smartshift {
            // 0x2110 fn 0x01: setRatchetControlMode(wheelMode, autoDisengage, autoDisengageDefault)
            Self::request(
                transport,
                device.device_index,
                idx,
                0x01,
                &[wheel_mode_byte, auto_disengage, auto_disengage],
                250,
            )?;
            return Ok(());
        }

        Ok(())
    }

    /// Revert diverted hardware state cleanly on daemon shutdown so native OS scroll always works.
    pub fn release_device(transport: &dyn HidTransport, device: &ProbedDevice) {
        if let Some(idx) = device.features.reprog_controls {
            let _ = Self::set_diversion(
                transport,
                device.device_index,
                idx,
                CID_GESTURE_BUTTON,
                false,
            );
            if device.name.to_ascii_lowercase().contains("mx master 4") {
                let _ = Self::set_diversion(
                    transport,
                    device.device_index,
                    idx,
                    CID_HAPTIC_PANEL,
                    false,
                );
            }
        }
        if let Some(idx) = device.features.thumb_wheel {
            let _ = Self::request(
                transport,
                device.device_index,
                idx,
                0x02,
                &[0x00, 0x00],
                150,
            );
        }
        if let Some(idx) = device.features.hires_wheel {
            let _ = Self::request(transport, device.device_index, idx, 0x02, &[0x00], 150);
        }
    }

    /// Decode an incoming asynchronous HID++ notification packet.
    pub fn parse_notification(
        report: &[u8],
        thumb_feature_idx: Option<u8>,
        reprog_feature_idx: Option<u8>,
    ) -> Option<HidppEvent> {
        if report.len() < SHORT_REPORT_LEN {
            return None;
        }
        let report_id = report[0];
        if report_id != REPORT_ID_SHORT && report_id != REPORT_ID_LONG {
            return None;
        }
        let device_index = report[1];
        let sub_id = report[2];

        // Unifying / Bolt receiver device connection notification (0x41)
        if sub_id == 0x41 {
            // Bit 6 of byte 4 indicates link disconnected (1 = disconnected, 0 = connected)
            let disconnected = (report[4] & 0x40) != 0;
            return Some(if disconnected {
                HidppEvent::DeviceDisconnected { device_index }
            } else {
                HidppEvent::DeviceConnected { device_index }
            });
        }

        // Diverted ThumbWheel (0x2150) rotation notification (fn 0x00) — accepts both 7-byte short & 20-byte long
        if let Some(idx) = thumb_feature_idx
            && sub_id == idx
            && report[3] == 0x00
            && report.len() >= 6
        {
            let delta = i16::from_be_bytes([report[4], report[5]]);
            let flags = if report.len() >= 9 { report[8] } else { 0 };
            let touch = (flags & 0x02) != 0;
            let single_tap = (flags & 0x08) != 0;
            return Some(HidppEvent::ThumbWheel {
                device_index,
                delta,
                touch,
                single_tap,
            });
        }

        // Diverted ReprogControlsV4 (0x1B04) button event (fn 0x00): up to 4 big-endian u16 CIDs
        if let Some(idx) = reprog_feature_idx
            && sub_id == idx
            && report[3] == 0x00
            && report.len() >= 6
        {
            let mut cids = [0u16; 4];
            for (i, slot) in cids.iter_mut().enumerate() {
                let off = 4 + i * 2;
                if off + 1 < report.len() {
                    *slot = u16::from_be_bytes([report[off], report[off + 1]]);
                }
            }
            return Some(HidppEvent::DivertedButtons { device_index, cids });
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_mx_master_4_discovery_configuration_and_release() {
        #[derive(Default)]
        struct Bluetooth(std::sync::Mutex<Vec<[u8; 7]>>);
        impl HidTransport for Bluetooth {
            fn send(&self, _: &[u8]) -> Result<(), HidError> {
                unreachable!()
            }

            fn send_and_recv(&self, packet: &[u8], _: u32) -> Result<Vec<u8>, HidError> {
                assert_eq!(packet.len(), LONG_REPORT_LEN);
                assert_eq!(&packet[..2], &[REPORT_ID_LONG, 0xff]);
                let mut reply = packet.to_vec();
                match (packet[2], packet[3] >> 4) {
                    (0, 1) => reply[4..7].copy_from_slice(&[4, 5, 0x5a]),
                    (0, 0) => {
                        reply[4] = match u16::from_be_bytes([packet[4], packet[5]]) {
                            FEATURE_DEVICE_NAME => 5,
                            FEATURE_UNIFIED_BATTERY => 7,
                            FEATURE_SMARTSHIFT_ENHANCED => 11,
                            FEATURE_HIRES_WHEEL => 12,
                            FEATURE_THUMB_WHEEL => 13,
                            FEATURE_REPROG_CONTROLS_V4 => 14,
                            _ => 0,
                        };
                    }
                    (5, 0) => reply[4] = 11,
                    (5, 1) => reply[4..15].copy_from_slice(b"MX Master 4"),
                    (5, 2) => reply[4] = 3,
                    (7, 1) => reply[4] = 83,
                    (11, 0) => reply[4] = 1,
                    (11, 2) if packet[6] > 100 => return Err(HidError::DeviceError(2)),
                    _ => self
                        .0
                        .lock()
                        .unwrap()
                        .push(packet[2..9].try_into().unwrap()),
                }
                Ok(reply)
            }
        }
        let bt = Bluetooth::default();
        let dev = HidppClient::probe_slot(&bt, 0xff).unwrap().unwrap();
        assert_eq!(dev.device_type, DeviceType::Mouse);
        assert_eq!(dev.battery_percent, Some(83));
        let cfg = DeviceConfig {
            match_product: Some("MX Master 4".into()),
            divert_haptic_panel: true,
            ..Default::default()
        };
        assert!(dev.matches_target(&cfg));
        HidppClient::apply_config(&bt, &dev, &cfg).unwrap();
        HidppClient::release_device(&bt, &dev);
        assert_eq!(
            *bt.0.lock().unwrap(),
            [
                [11, 0x2a, 1, 255, 50, 0, 0],
                [12, 0x2a, 2, 0, 0, 0, 0],
                [13, 0x2a, 1, 0, 0, 0, 0],
                [14, 0x3a, 0, 0xc3, 3, 0, 0],
                [14, 0x3a, 1, 0xa0, 3, 0, 0],
                [14, 0x3a, 0, 0xc3, 2, 0, 0],
                [14, 0x3a, 1, 0xa0, 2, 0, 0],
                [13, 0x2a, 0, 0, 0, 0, 0],
                [12, 0x2a, 0, 0, 0, 0, 0],
            ]
        );
    }

    #[test]
    fn rejected_clutch_does_not_disable_the_thumb_panel() {
        #[derive(Default)]
        struct RejectClutch(std::sync::Mutex<Vec<u16>>);
        impl HidTransport for RejectClutch {
            fn send(&self, _: &[u8]) -> Result<(), HidError> {
                unreachable!()
            }
            fn send_and_recv(&self, packet: &[u8], _: u32) -> Result<Vec<u8>, HidError> {
                let mut reply = packet.to_vec();
                match (packet[2], packet[3] >> 4) {
                    (17, 0) => reply[4] = 0,
                    (17, 2) => {
                        assert_eq!(packet[6], 0); // no torque capability
                        return Err(HidError::DeviceError(2));
                    }
                    (13, 3) => self
                        .0
                        .lock()
                        .unwrap()
                        .push(u16::from_be_bytes([packet[4], packet[5]])),
                    (13, 2) => reply[6] = 1,
                    _ => unreachable!(),
                }
                Ok(reply)
            }
        }
        let tx = RejectClutch::default();
        let dev = ProbedDevice {
            device_index: 255,
            wpid: None,
            awake: true,
            protocol_major: 4,
            protocol_minor: 5,
            name: "MX Master 4".to_string(),
            device_type: DeviceType::Mouse,
            battery_percent: None,
            features: FeatureTable {
                smartshift_enhanced: Some(17),
                reprog_controls: Some(13),
                ..Default::default()
            },
        };
        let cfg = DeviceConfig {
            divert_haptic_panel: true,
            ..Default::default()
        };
        let mut warnings = Vec::new();
        HidppClient::configure(&tx, &dev, &cfg, |name, _| {
            warnings.push(name);
            Ok(())
        })
        .unwrap();
        assert_eq!(warnings, ["wheel mode"]);
        assert_eq!(
            *tx.0.lock().unwrap(),
            [CID_GESTURE_BUTTON, CID_HAPTIC_PANEL]
        );
        assert!(HidppClient::diversion_enabled(&tx, &dev, CID_HAPTIC_PANEL).unwrap());
    }

    #[test]
    fn thumb_panel_and_gesture_button_are_told_apart() {
        let mut cfg = DeviceConfig::default();
        let gesture = Some(ThumbButton::Gesture);
        for (cid, panel_off, panel_on) in [
            (0x1a0, None, Some(ThumbButton::HapticPanel)),
            (0xc3, gesture, gesture),
            (0x53, None, None),
            (0, None, None),
        ] {
            let [hi, lo] = (cid as u16).to_be_bytes();
            let mut report = [0x11, 0xff, 13, 0, hi, lo, 0, 0];
            let Some(HidppEvent::DivertedButtons { cids, .. }) =
                HidppClient::parse_notification(&report, None, Some(13))
            else {
                panic!()
            };
            cfg.divert_haptic_panel = false;
            assert_eq!(held_thumb_button(&cids, &cfg), panel_off);
            cfg.divert_haptic_panel = true;
            assert_eq!(held_thumb_button(&cids, &cfg), panel_on);
            report[3] = SW_ID;
            assert!(HidppClient::parse_notification(&report, None, Some(13)).is_none());
        }
    }

    #[test]
    fn bolt_keyboard_is_skipped_and_mx_master_matched() {
        let cfg = DeviceConfig::default();

        let keyboard = ProbedDevice {
            device_index: 1,
            wpid: Some(0xB36D),
            awake: false,
            protocol_major: 4,
            protocol_minor: 5,
            name: "MX MCHNCL M".to_string(),
            device_type: DeviceType::Keyboard,
            battery_percent: Some(90),
            features: FeatureTable::default(),
        };
        assert!(!keyboard.matches_target(&cfg));

        let mouse = ProbedDevice {
            device_index: 2,
            wpid: Some(0xB034),
            awake: true,
            protocol_major: 4,
            protocol_minor: 5,
            name: "MX Master 3S".to_string(),
            device_type: DeviceType::Mouse,
            battery_percent: Some(84),
            features: FeatureTable {
                hires_wheel: Some(14),
                thumb_wheel: Some(15),
                smartshift_enhanced: Some(13),
                ..Default::default()
            },
        };
        assert!(mouse.matches_target(&cfg));

        // Verify Bolt 0xB5 pairing info & name decoding against real MX Master 3S packets
        let pair_pkt = [
            0x11, 0xFF, 0x83, 0xB5, 0x52, 0x02, 0x34, 0xB0, 0xB3, 0x17, 0x2F, 0xC1, 0x01, 0x01,
            0x80, 0x14, 0x01, 0x00, 0x00, 0x00,
        ];
        assert_eq!(
            HidppClient::parse_bolt_pairing_info(&pair_pkt),
            Some((DeviceType::Mouse, 0xB034))
        );
        let name_pkt = [
            0x11, 0xFF, 0x83, 0xB5, 0x62, 0x01, 0x0C, b'M', b'X', b' ', b'M', b'a', b's', b't',
            b'e', b'r', b' ', b'3', b'S', 0x00,
        ];
        assert_eq!(
            HidppClient::parse_bolt_device_name(&name_pkt).as_deref(),
            Some("MX Master 3S")
        );
    }

    #[test]
    fn parses_diverted_thumbwheel_and_bolt_reconnect() {
        let mut thumb_pkt = [0u8; 20];
        thumb_pkt[0] = REPORT_ID_LONG;
        thumb_pkt[1] = 1;
        thumb_pkt[2] = 15; // thumb feature idx
        thumb_pkt[3] = 0x00;
        let bytes = (-12i16).to_be_bytes();
        thumb_pkt[4] = bytes[0];
        thumb_pkt[5] = bytes[1];
        thumb_pkt[8] = 0x02; // touch active

        let ev = HidppClient::parse_notification(&thumb_pkt, Some(15), Some(9));
        assert_eq!(
            ev,
            Some(HidppEvent::ThumbWheel {
                device_index: 1,
                delta: -12,
                touch: true,
                single_tap: false,
            })
        );

        let connect_pkt = [REPORT_ID_SHORT, 1, 0x41, 0x04, 0x02, 0x34, 0xB0];
        assert_eq!(
            HidppClient::parse_notification(&connect_pkt, Some(15), Some(9)),
            Some(HidppEvent::DeviceConnected { device_index: 1 })
        );

        let mut btn_pkt = [0u8; 20];
        btn_pkt[0] = REPORT_ID_LONG;
        btn_pkt[1] = 2;
        btn_pkt[2] = 9;
        btn_pkt[3] = 0x00;
        btn_pkt[4] = 0x00;
        btn_pkt[5] = 0xC3;
        assert_eq!(
            HidppClient::parse_notification(&btn_pkt, Some(15), Some(9)),
            Some(HidppEvent::DivertedButtons {
                device_index: 2,
                cids: [CID_GESTURE_BUTTON, 0, 0, 0],
            })
        );
    }
}
