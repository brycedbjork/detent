use std::collections::VecDeque;
use std::sync::Arc;

use arc_swap::ArcSwap;

use crate::config::{Config, EffectiveProfile, GestureAction, ThumbMode, ZoomModifier};
use crate::events::{
    AppContext, DockSwipeAxis, GesturePhase, InputEvent, Modifiers, OutputAction, TelemetryRecord,
    ThumbButton, WheelSource,
};
use crate::gesture::{PinchZoomFsm, TrackpadSwipeFsm};
use crate::physics::{
    MiddlePanIntegrator, ThumbPanIntegrator, VerticalIntegrator, ZoomIntegrator,
    shape_pointer_delta,
};

const TELEMETRY_RING_CAPACITY: usize = 256;

/// State machine for the thumb gesture button and MX Master 4 haptic panel (each has its own
/// click action, hold + drag = live 3-finger DockSwipe for Mission Control / App Exposé / Spaces).
#[derive(Debug, Default)]
struct GestureButtonState {
    pressed: bool,
    /// The button that started this press; it decides the click action.
    button: ThumbButton,
    accum_x: f64,
    accum_y: f64,
    locked_axis: Option<DockSwipeAxis>,
    origin_offset: f64,
    last_delta: f64,
    natural: bool,
}

impl GestureButtonState {
    fn reset(&mut self) {
        self.pressed = false;
        self.accum_x = 0.0;
        self.accum_y = 0.0;
        self.locked_axis = None;
        self.origin_offset = 0.0;
        self.last_delta = 0.0;
    }
}

/// Central portable event router combining live config, independent physics integrators,
/// trackpad gesture state machines, and structured telemetry capture.
pub struct DetentEngine {
    config: Arc<ArcSwap<Config>>,
    is_macos: bool,
    paused: bool,
    vertical: VerticalIntegrator,
    thumb_pan: ThumbPanIntegrator,
    zoom: ZoomIntegrator,
    middle_pan: MiddlePanIntegrator,
    swipe_fsm: TrackpadSwipeFsm,
    pinch_fsm: PinchZoomFsm,
    gesture_btn: GestureButtonState,
    last_app: AppContext,
    last_zoom_cursor: (f64, f64),
    last_zoom_end_delay_ms: u32,
    last_zoom_uses_ctrl_wheel: bool,
    telemetry: VecDeque<TelemetryRecord>,
}

impl DetentEngine {
    pub fn new(config: Config, is_macos: bool) -> Self {
        Self {
            config: Arc::new(ArcSwap::from_pointee(config)),
            is_macos,
            paused: false,
            vertical: VerticalIntegrator::default(),
            thumb_pan: ThumbPanIntegrator::default(),
            zoom: ZoomIntegrator::default(),
            middle_pan: MiddlePanIntegrator::default(),
            swipe_fsm: TrackpadSwipeFsm::default(),
            pinch_fsm: PinchZoomFsm::default(),
            gesture_btn: GestureButtonState::default(),
            last_app: AppContext::default(),
            last_zoom_cursor: (0.0, 0.0),
            last_zoom_end_delay_ms: 110,
            last_zoom_uses_ctrl_wheel: true,
            telemetry: VecDeque::with_capacity(TELEMETRY_RING_CAPACITY),
        }
    }

    pub fn config_handle(&self) -> Arc<ArcSwap<Config>> {
        Arc::clone(&self.config)
    }

    pub fn config_snapshot(&self) -> Arc<Config> {
        self.config.load_full()
    }

    pub fn swap_config(&self, next: Config) {
        self.config.store(Arc::new(next));
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if paused {
            self.vertical.reset();
            self.thumb_pan.reset();
            self.zoom.reset();
            self.middle_pan.reset();
            self.swipe_fsm.reset();
            self.pinch_fsm.reset();
            self.gesture_btn.reset();
        }
    }

    pub fn is_gesture_button_held(&self) -> bool {
        self.gesture_btn.pressed
    }

    /// A disconnected mouse cannot send a button-up. Do not synthesize a click.
    pub fn cancel_gesture_button(&mut self) {
        self.gesture_btn.reset();
    }

    pub fn last_app(&self) -> &AppContext {
        &self.last_app
    }

    pub fn explain(&self, app_query: &str) -> EffectiveProfile {
        let cfg = self.config.load();
        cfg.resolve_for_app(&AppContext::from_query(app_query))
    }

    /// Returns true if any integrator or gesture timeout requires active frame ticks.
    /// Allows `CVDisplayLink` / timers to sleep at 0% CPU when idle.
    pub fn needs_tick(&self) -> bool {
        !self.paused
            && (self.vertical.is_active()
                || self.thumb_pan.is_active()
                || self.zoom.is_active()
                || self.middle_pan.is_coasting()
                || self.swipe_fsm.is_active()
                || self.pinch_fsm.is_active())
    }

    pub fn recent_telemetry(&self, limit: usize) -> Vec<TelemetryRecord> {
        let skip = self.telemetry.len().saturating_sub(limit);
        self.telemetry.iter().skip(skip).cloned().collect()
    }

    fn record(&mut self, ts: u64, channel: &str, app: &AppContext, input: String, output: String) {
        if self.telemetry.len() >= TELEMETRY_RING_CAPACITY {
            self.telemetry.pop_front();
        }
        self.telemetry.push_back(TelemetryRecord {
            timestamp_ms: ts,
            channel: channel.to_string(),
            app: app.display_label(),
            input,
            output,
        });
    }

    fn zoom_modifier_active(&self, mods: Modifiers, mode: ZoomModifier) -> bool {
        match mode {
            ZoomModifier::Primary => mods.primary(self.is_macos),
            ZoomModifier::Cmd => mods.cmd,
            ZoomModifier::Ctrl => mods.ctrl,
            ZoomModifier::Alt => mods.alt,
            ZoomModifier::Disabled => false,
        }
    }

    /// Process one unified [`InputEvent`] and return zero or more [`OutputAction`]s to inject.
    pub fn handle_input(&mut self, event: InputEvent) -> Vec<OutputAction> {
        if self.paused {
            return Vec::new();
        }

        let cfg = self.config.load_full();
        let mut actions = Vec::new();

        match event {
            InputEvent::Wheel {
                source,
                delta_x,
                delta_y,
                hi_res,
                modifiers,
                app,
                cursor,
                timestamp_ms,
            } => {
                self.last_app = app.clone();
                let profile = cfg.resolve_for_app(&app);

                match source {
                    WheelSource::MainWheel => {
                        if profile.zoom.enabled
                            && self.zoom_modifier_active(modifiers, profile.zoom.modifier)
                            && delta_y != 0.0
                        {
                            let use_ctrl_wheel =
                                profile.zoom.should_use_ctrl_wheel(&app, self.is_macos);
                            self.last_zoom_cursor = cursor;
                            self.last_zoom_end_delay_ms = profile.zoom.end_delay_ms;
                            self.last_zoom_uses_ctrl_wheel = use_ctrl_wheel;
                            self.zoom.push(
                                delta_y,
                                hi_res,
                                modifiers.shift,
                                timestamp_ms,
                                &profile.zoom,
                            );
                            if let Some(mag) = self.zoom.step(8.33) {
                                if use_ctrl_wheel {
                                    let wheel_dy = 100.0 * (1.0 + mag.clamp(-0.7, 2.0)).ln();
                                    self.record(
                                        timestamp_ms,
                                        "zoom",
                                        &app,
                                        format!("wheel dy={delta_y:.1} + mod"),
                                        format!(
                                            "ctrl_wheel dy={wheel_dy:+.1}px (gain {:.2}x)",
                                            profile.zoom.gain
                                        ),
                                    );
                                    actions.push(OutputAction::CtrlWheelZoom {
                                        dy: wheel_dy,
                                        cursor,
                                    });
                                } else {
                                    let out = self.pinch_fsm.push(
                                        mag,
                                        cursor,
                                        timestamp_ms,
                                        profile.zoom.end_delay_ms,
                                    );
                                    self.record(
                                        timestamp_ms,
                                        "zoom",
                                        &app,
                                        format!("wheel dy={delta_y:.1} + mod"),
                                        format!(
                                            "pinch mag={mag:+.4} (gain {:.2}x)",
                                            profile.zoom.gain
                                        ),
                                    );
                                    actions.extend(out);
                                }
                            }
                        } else if profile.vertical.enabled && delta_y != 0.0 {
                            self.vertical.push(
                                delta_y,
                                hi_res,
                                modifiers.shift,
                                cursor,
                                timestamp_ms,
                                &profile.vertical,
                            );
                            if let Some((dy, loc, natural)) =
                                self.vertical.step(8.33, &profile.vertical)
                            {
                                self.record(
                                    timestamp_ms,
                                    "vertical",
                                    &app,
                                    format!("wheel dy={delta_y:.1} hi_res={hi_res}"),
                                    format!("scroll dy={dy:+.1}px"),
                                );
                                actions.push(OutputAction::SmoothScroll {
                                    dx: 0.0,
                                    dy,
                                    cursor: loc,
                                    natural,
                                });
                            }
                        } else if delta_x != 0.0 {
                            // Horizontal wheel events coming through the main wheel tap
                            self.route_thumb_delta(
                                delta_x,
                                cursor,
                                timestamp_ms,
                                &app,
                                &profile,
                                &mut actions,
                            );
                        }
                    }
                    WheelSource::ThumbWheel => {
                        let raw = if delta_x != 0.0 { delta_x } else { delta_y };
                        self.route_thumb_delta(
                            raw,
                            cursor,
                            timestamp_ms,
                            &app,
                            &profile,
                            &mut actions,
                        );
                    }
                }
            }

            InputEvent::MiddleButton {
                pressed,
                app,
                cursor,
                timestamp_ms,
            } => {
                self.last_app = app.clone();
                let profile = cfg.resolve_for_app(&app);
                if profile.middle_pan.enabled {
                    self.middle_pan
                        .set_pressed(pressed, cursor, timestamp_ms, &profile.middle_pan);
                    self.record(
                        timestamp_ms,
                        "middle_pan",
                        &app,
                        format!("middle_button pressed={pressed}"),
                        if pressed {
                            "grab pan start".to_string()
                        } else {
                            "grab pan release (inertia armed)".to_string()
                        },
                    );
                }
            }

            InputEvent::GestureButton {
                held,
                app,
                timestamp_ms,
                ..
            } => {
                self.last_app = app.clone();
                let profile = cfg.resolve_for_app(&app);
                if !profile.gesture_button.enabled {
                    self.gesture_btn.reset();
                } else if let Some(button) = held {
                    self.gesture_btn.reset();
                    self.gesture_btn.pressed = true;
                    self.gesture_btn.button = button;
                    self.gesture_btn.natural = profile.gesture_button.natural;
                    self.record(
                        timestamp_ms,
                        "gesture_button",
                        &app,
                        format!("{button:?} down"),
                        "armed (click or drag)".to_string(),
                    );
                } else if self.gesture_btn.pressed {
                    if let Some(axis) = self.gesture_btn.locked_axis {
                        let same_dir = self.gesture_btn.last_delta == 0.0
                            || self.gesture_btn.last_delta.signum()
                                == self.gesture_btn.origin_offset.signum();
                        let phase = if same_dir || self.gesture_btn.origin_offset.abs() > 0.25 {
                            GesturePhase::Ended
                        } else {
                            GesturePhase::Cancelled
                        };
                        actions.push(OutputAction::DockSwipe {
                            axis,
                            delta: self.gesture_btn.last_delta,
                            origin_offset: self.gesture_btn.origin_offset,
                            phase,
                            natural: self.gesture_btn.natural,
                        });
                        self.record(
                            timestamp_ms,
                            "gesture_button",
                            &app,
                            format!("gesture_button up after {axis:?} drag"),
                            format!(
                                "DockSwipe {phase:?} offset={:+.3}",
                                self.gesture_btn.origin_offset
                            ),
                        );
                    } else {
                        let button = self.gesture_btn.button;
                        let action = match button {
                            ThumbButton::Gesture => profile.gesture_button.click_action,
                            ThumbButton::HapticPanel => profile.haptic_panel.click_action,
                        };
                        if action != GestureAction::None {
                            actions.push(OutputAction::SystemGesture { action });
                            self.record(
                                timestamp_ms,
                                "gesture_button",
                                &app,
                                format!("{button:?} click"),
                                format!("SystemGesture({action:?})"),
                            );
                        }
                    }
                    self.gesture_btn.reset();
                }
            }

            InputEvent::PointerMove {
                dx,
                dy,
                app,
                cursor,
                timestamp_ms,
            } => {
                self.last_app = app.clone();
                let profile = cfg.resolve_for_app(&app);
                if profile.gesture_button.enabled && self.gesture_btn.pressed {
                    self.gesture_btn.accum_x += dx;
                    self.gesture_btn.accum_y += dy;
                    let sens = profile.gesture_button.sensitivity;
                    if let Some(axis) = self.gesture_btn.locked_axis {
                        let delta = match axis {
                            DockSwipeAxis::Vertical => dy * (sens / 700.0),
                            DockSwipeAxis::Horizontal => -dx * (sens / 1100.0),
                        };
                        if delta.abs() > 1e-6 {
                            self.gesture_btn.origin_offset =
                                (self.gesture_btn.origin_offset + delta).clamp(-2.0, 2.0);
                            self.gesture_btn.last_delta = delta;
                            actions.push(OutputAction::DockSwipe {
                                axis,
                                delta,
                                origin_offset: self.gesture_btn.origin_offset,
                                phase: GesturePhase::Changed,
                                natural: self.gesture_btn.natural,
                            });
                        }
                    } else {
                        let dist = self.gesture_btn.accum_x.hypot(self.gesture_btn.accum_y);
                        if dist >= profile.gesture_button.drag_threshold_px {
                            let axis = if self.gesture_btn.accum_y.abs()
                                >= self.gesture_btn.accum_x.abs()
                            {
                                DockSwipeAxis::Vertical
                            } else {
                                DockSwipeAxis::Horizontal
                            };
                            let delta = match axis {
                                DockSwipeAxis::Vertical => {
                                    self.gesture_btn.accum_y * (sens / 700.0)
                                }
                                DockSwipeAxis::Horizontal => {
                                    -self.gesture_btn.accum_x * (sens / 1100.0)
                                }
                            };
                            self.gesture_btn.locked_axis = Some(axis);
                            self.gesture_btn.origin_offset = delta.clamp(-2.0, 2.0);
                            self.gesture_btn.last_delta = delta;
                            self.record(
                                timestamp_ms,
                                "gesture_button",
                                &app,
                                format!("drag locked {axis:?}"),
                                format!("DockSwipe Began delta={delta:+.3}"),
                            );
                            actions.push(OutputAction::DockSwipe {
                                axis,
                                delta,
                                origin_offset: self.gesture_btn.origin_offset,
                                phase: GesturePhase::Began,
                                natural: self.gesture_btn.natural,
                            });
                        }
                    }
                } else if profile.middle_pan.enabled && self.middle_pan.is_dragging() {
                    let (sx, sy) = self.middle_pan.on_drag_move(
                        dx,
                        dy,
                        cursor,
                        timestamp_ms,
                        &profile.middle_pan,
                    );
                    if sx.abs() > 0.01 || sy.abs() > 0.01 {
                        actions.push(OutputAction::SmoothScroll {
                            dx: sx,
                            dy: sy,
                            cursor,
                            natural: true,
                        });
                    }
                } else if profile.pointer.enabled {
                    let (pdx, pdy) = shape_pointer_delta(dx, dy, &profile.pointer);
                    actions.push(OutputAction::PointerDelta { dx: pdx, dy: pdy });
                }
            }

            InputEvent::Tick {
                dt_ms,
                timestamp_ms,
            } => {
                let profile = cfg.resolve_for_app(&self.last_app);

                if let Some((dy, cursor, natural)) = self.vertical.step(dt_ms, &profile.vertical) {
                    actions.push(OutputAction::SmoothScroll {
                        dx: 0.0,
                        dy,
                        cursor,
                        natural,
                    });
                }

                if let Some((dx, cursor, natural)) = self.thumb_pan.step(dt_ms) {
                    actions.push(OutputAction::SmoothScroll {
                        dx,
                        dy: 0.0,
                        cursor,
                        natural,
                    });
                }

                if let Some(mag) = self.zoom.step(dt_ms) {
                    if self.last_zoom_uses_ctrl_wheel {
                        let wheel_dy = 100.0 * (1.0 + mag.clamp(-0.7, 2.0)).ln();
                        actions.push(OutputAction::CtrlWheelZoom {
                            dy: wheel_dy,
                            cursor: self.last_zoom_cursor,
                        });
                    } else {
                        actions.extend(self.pinch_fsm.push(
                            mag,
                            self.last_zoom_cursor,
                            timestamp_ms,
                            self.last_zoom_end_delay_ms,
                        ));
                    }
                }

                if let Some((dx, dy, cursor)) =
                    self.middle_pan.step_inertia(dt_ms, &profile.middle_pan)
                {
                    actions.push(OutputAction::SmoothScroll {
                        dx,
                        dy,
                        cursor,
                        natural: true,
                    });
                }

                if let Some(end_swipe) = self.swipe_fsm.poll_timeout(timestamp_ms) {
                    let app_clone = self.last_app.clone();
                    self.record(
                        timestamp_ms,
                        "gesture",
                        &app_clone,
                        "swipe idle timeout".to_string(),
                        "emit TrackpadSwipe Ended(4)".to_string(),
                    );
                    actions.push(end_swipe);
                }

                if let Some(end_pinch) = self.pinch_fsm.poll_timeout(timestamp_ms) {
                    let app_clone = self.last_app.clone();
                    self.record(
                        timestamp_ms,
                        "zoom",
                        &app_clone,
                        "pinch idle timeout".to_string(),
                        "emit PinchZoom Ended(4)".to_string(),
                    );
                    actions.push(end_pinch);
                }
            }
        }

        actions
    }

    fn route_thumb_delta(
        &mut self,
        raw: f64,
        cursor: (f64, f64),
        timestamp_ms: u64,
        app: &AppContext,
        profile: &EffectiveProfile,
        actions: &mut Vec<OutputAction>,
    ) {
        if raw == 0.0 {
            return;
        }
        match profile.thumb.mode {
            ThumbMode::Disabled => {}
            ThumbMode::SmoothPan => {
                self.thumb_pan
                    .push(raw, cursor, timestamp_ms, &profile.thumb);
                if let Some((dx, loc, natural)) = self.thumb_pan.step(8.33) {
                    self.record(
                        timestamp_ms,
                        "thumb",
                        app,
                        format!("thumb raw={raw:.1}"),
                        format!("smooth_pan dx={dx:+.1}px"),
                    );
                    actions.push(OutputAction::SmoothScroll {
                        dx,
                        dy: 0.0,
                        cursor: loc,
                        natural,
                    });
                }
            }
            ThumbMode::TrackpadSwipe => {
                let sign = if profile.thumb.invert { -1.0 } else { 1.0 };
                let scaled = raw * sign * profile.thumb.speed * 4.5;
                let emitted =
                    self.swipe_fsm
                        .push(scaled, cursor, timestamp_ms, profile.thumb.swipe_idle_ms);
                self.record(
                    timestamp_ms,
                    "thumb_swipe",
                    app,
                    format!("thumb raw={raw:.1}"),
                    format!("trackpad_swipe dx={scaled:+.1}px ({} ev)", emitted.len()),
                );
                actions.extend(emitted);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::GesturePhase;

    #[test]
    fn routes_thumb_to_smooth_pan_in_ponzu_and_swipe_in_messages() {
        let cfg: Config = toml::from_str(crate::config::PRESET_MX_MASTER_3S_CANVAS).unwrap();
        let mut engine = DetentEngine::new(cfg, true);

        let ponzu_actions = engine.handle_input(InputEvent::Wheel {
            source: WheelSource::ThumbWheel,
            delta_x: 4.0,
            delta_y: 0.0,
            hi_res: true,
            modifiers: Modifiers::default(),
            app: AppContext {
                bundle_id: Some("com.ponzu.Ponzu".into()),
                ..Default::default()
            },
            cursor: (500.0, 500.0),
            timestamp_ms: 1000,
        });
        assert!(matches!(
            ponzu_actions.first(),
            Some(OutputAction::SmoothScroll { dx, .. }) if *dx != 0.0
        ));

        let msg_actions = engine.handle_input(InputEvent::Wheel {
            source: WheelSource::ThumbWheel,
            delta_x: 4.0,
            delta_y: 0.0,
            hi_res: true,
            modifiers: Modifiers::default(),
            app: AppContext {
                bundle_id: Some("com.apple.MobileSMS".into()),
                ..Default::default()
            },
            cursor: (500.0, 500.0),
            timestamp_ms: 2000,
        });
        assert_eq!(msg_actions.len(), 2);
        assert!(matches!(
            msg_actions[0],
            OutputAction::TrackpadSwipe {
                phase: GesturePhase::MayBegin,
                ..
            }
        ));
        assert!(matches!(
            msg_actions[1],
            OutputAction::TrackpadSwipe {
                phase: GesturePhase::Began,
                ..
            }
        ));
    }

    #[test]
    fn cmd_scroll_uses_ctrl_wheel_in_ponzu_and_pinch_in_preview() {
        let mut engine = DetentEngine::new(Config::default(), true);
        let ponzu_actions = engine.handle_input(InputEvent::Wheel {
            source: WheelSource::MainWheel,
            delta_x: 0.0,
            delta_y: 4.0,
            hi_res: true,
            modifiers: Modifiers {
                cmd: true,
                ..Default::default()
            },
            app: AppContext {
                bundle_id: Some("design.ponzu.app".into()),
                ..Default::default()
            },
            cursor: (700.0, 400.0),
            timestamp_ms: 1000,
        });
        assert_eq!(ponzu_actions.len(), 1);
        assert!(matches!(
            ponzu_actions[0],
            OutputAction::CtrlWheelZoom { dy, .. } if dy > 0.0
        ));

        let preview_actions = engine.handle_input(InputEvent::Wheel {
            source: WheelSource::MainWheel,
            delta_x: 0.0,
            delta_y: 4.0,
            hi_res: true,
            modifiers: Modifiers {
                cmd: true,
                ..Default::default()
            },
            app: AppContext {
                bundle_id: Some("com.apple.Preview".into()),
                ..Default::default()
            },
            cursor: (700.0, 400.0),
            timestamp_ms: 1200,
        });
        assert_eq!(preview_actions.len(), 1);
        assert!(matches!(
            preview_actions[0],
            OutputAction::PinchZoom {
                phase: GesturePhase::Began,
                ..
            }
        ));
    }

    #[test]
    fn disconnect_cancels_a_held_gesture_without_a_click() {
        let mut engine = DetentEngine::new(Config::default(), true);
        let button = |held| InputEvent::GestureButton {
            held,
            app: AppContext::default(),
            cursor: (0.0, 0.0),
            timestamp_ms: 1,
        };
        engine.handle_input(button(Some(ThumbButton::Gesture)));
        assert!(engine.is_gesture_button_held());
        engine.cancel_gesture_button();
        assert!(!engine.is_gesture_button_held());
        assert!(engine.handle_input(button(None)).is_empty());
    }

    #[test]
    fn each_thumb_button_has_its_own_click_and_shares_the_drag() {
        let event = |held| InputEvent::GestureButton {
            held,
            app: AppContext::default(),
            cursor: (0.0, 0.0),
            timestamp_ms: 1,
        };
        // A config written before `[haptic_panel]` existed keeps Mission Control on the pad.
        let cfg: Config =
            toml::from_str("[gesture_button]\nclick_action = \"app_expose\"").unwrap();
        let mut engine = DetentEngine::new(cfg, true);
        for (button, action) in [
            (ThumbButton::HapticPanel, GestureAction::MissionControl),
            (ThumbButton::Gesture, GestureAction::AppExpose),
        ] {
            assert!(engine.handle_input(event(Some(button))).is_empty());
            assert_eq!(
                engine.handle_input(event(None)),
                [OutputAction::SystemGesture { action }]
            );
        }

        engine.handle_input(event(Some(ThumbButton::HapticPanel)));
        let drag = engine.handle_input(InputEvent::PointerMove {
            dx: 30.0,
            dy: 0.0,
            app: AppContext::default(),
            cursor: (0.0, 0.0),
            timestamp_ms: 2,
        });
        assert!(matches!(
            drag[..],
            [OutputAction::DockSwipe {
                axis: DockSwipeAxis::Horizontal,
                ..
            }]
        ));
        assert!(matches!(
            engine.handle_input(event(None))[..],
            [OutputAction::DockSwipe { .. }]
        ));
    }

    #[test]
    fn gesture_button_clicks_mission_control_and_drags_dock_swipe() {
        let mut engine = DetentEngine::new(Config::default(), true);
        let app = AppContext {
            bundle_id: Some("design.ponzu.app".into()),
            ..Default::default()
        };

        // Click without dragging -> Mission Control
        assert!(
            engine
                .handle_input(InputEvent::GestureButton {
                    held: Some(ThumbButton::Gesture),
                    app: app.clone(),
                    cursor: (500.0, 500.0),
                    timestamp_ms: 1000,
                })
                .is_empty()
        );
        let click = engine.handle_input(InputEvent::GestureButton {
            held: None,
            app: app.clone(),
            cursor: (500.0, 500.0),
            timestamp_ms: 1120,
        });
        assert_eq!(
            click,
            vec![OutputAction::SystemGesture {
                action: GestureAction::MissionControl
            }]
        );

        // Hold + drag up -> vertical DockSwipe (Began -> Changed -> Ended)
        engine.handle_input(InputEvent::GestureButton {
            held: Some(ThumbButton::Gesture),
            app: app.clone(),
            cursor: (500.0, 500.0),
            timestamp_ms: 2000,
        });
        let began = engine.handle_input(InputEvent::PointerMove {
            dx: 0.0,
            dy: -30.0,
            app: app.clone(),
            cursor: (500.0, 470.0),
            timestamp_ms: 2020,
        });
        assert!(matches!(
            began.first(),
            Some(OutputAction::DockSwipe {
                axis: DockSwipeAxis::Vertical,
                phase: GesturePhase::Began,
                delta,
                ..
            }) if *delta < 0.0
        ));
        let ended = engine.handle_input(InputEvent::GestureButton {
            held: None,
            app,
            cursor: (500.0, 420.0),
            timestamp_ms: 2150,
        });
        assert!(matches!(
            ended.first(),
            Some(OutputAction::DockSwipe {
                axis: DockSwipeAxis::Vertical,
                phase: GesturePhase::Ended,
                ..
            })
        ));
    }
}
