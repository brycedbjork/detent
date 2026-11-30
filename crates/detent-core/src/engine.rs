use std::collections::VecDeque;
use std::sync::Arc;

use arc_swap::ArcSwap;

use crate::config::{Config, EffectiveProfile, ThumbMode, ZoomModifier};
use crate::events::{
    AppContext, InputEvent, Modifiers, OutputAction, TelemetryRecord, WheelSource,
};
use crate::gesture::{PinchZoomFsm, TrackpadSwipeFsm};
use crate::physics::{
    MiddlePanIntegrator, ThumbPanIntegrator, VerticalIntegrator, ZoomIntegrator,
    shape_pointer_delta,
};

const TELEMETRY_RING_CAPACITY: usize = 256;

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
    last_app: AppContext,
    last_zoom_cursor: (f64, f64),
    last_zoom_end_delay_ms: u32,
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
            last_app: AppContext::default(),
            last_zoom_cursor: (0.0, 0.0),
            last_zoom_end_delay_ms: 110,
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
        }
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
                            self.last_zoom_cursor = cursor;
                            self.last_zoom_end_delay_ms = profile.zoom.end_delay_ms;
                            self.zoom.push(
                                delta_y,
                                hi_res,
                                modifiers.shift,
                                timestamp_ms,
                                &profile.zoom,
                            );
                            if let Some(mag) = self.zoom.step(8.33) {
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
                                    format!("pinch mag={mag:+.4} (gain {:.2}x)", profile.zoom.gain),
                                );
                                actions.extend(out);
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

            InputEvent::PointerMove {
                dx,
                dy,
                app,
                cursor,
                timestamp_ms,
            } => {
                self.last_app = app.clone();
                let profile = cfg.resolve_for_app(&app);
                if profile.middle_pan.enabled && self.middle_pan.is_dragging() {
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
                    actions.extend(self.pinch_fsm.push(
                        mag,
                        self.last_zoom_cursor,
                        timestamp_ms,
                        self.last_zoom_end_delay_ms,
                    ));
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
    fn cmd_scroll_triggers_pinch_magnify_independently() {
        let mut engine = DetentEngine::new(Config::default(), true);
        let actions = engine.handle_input(InputEvent::Wheel {
            source: WheelSource::MainWheel,
            delta_x: 0.0,
            delta_y: 4.0,
            hi_res: true,
            modifiers: Modifiers {
                cmd: true,
                ..Default::default()
            },
            app: AppContext {
                bundle_id: Some("com.ponzu.Ponzu".into()),
                ..Default::default()
            },
            cursor: (700.0, 400.0),
            timestamp_ms: 1000,
        });
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            actions[1],
            OutputAction::PinchZoom {
                phase: GesturePhase::Began,
                ..
            }
        ));
    }
}
