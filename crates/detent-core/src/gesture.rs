use crate::events::{GesturePhase, OutputAction};

/// Stateful phased two-finger trackpad swipe state machine.
///
/// Mirrors the exact sequence required by Apple Messages (`com.apple.MobileSMS`)
/// and Apple Mail (`com.apple.mail`):
/// `Idle -> MayBegin(0) + Began(dx) -> Changed(dx)... -> Ended(0) after idle_ms`.
#[derive(Debug, Default)]
pub struct TrackpadSwipeFsm {
    active: bool,
    last_event_ms: u64,
    last_cursor: (f64, f64),
    idle_ms: u64,
}

impl TrackpadSwipeFsm {
    pub fn push(
        &mut self,
        dx: f64,
        cursor: (f64, f64),
        now_ms: u64,
        idle_ms: u32,
    ) -> Vec<OutputAction> {
        if dx == 0.0 {
            return Vec::new();
        }
        self.last_event_ms = now_ms;
        self.last_cursor = cursor;
        self.idle_ms = idle_ms as u64;

        if !self.active {
            self.active = true;
            vec![
                OutputAction::TrackpadSwipe {
                    dx: 0.0,
                    phase: GesturePhase::MayBegin,
                    cursor,
                },
                OutputAction::TrackpadSwipe {
                    dx,
                    phase: GesturePhase::Began,
                    cursor,
                },
            ]
        } else {
            vec![OutputAction::TrackpadSwipe {
                dx,
                phase: GesturePhase::Changed,
                cursor,
            }]
        }
    }

    pub fn poll_timeout(&mut self, now_ms: u64) -> Option<OutputAction> {
        if !self.active {
            return None;
        }
        if now_ms.saturating_sub(self.last_event_ms) >= self.idle_ms {
            self.active = false;
            return Some(OutputAction::TrackpadSwipe {
                dx: 0.0,
                phase: GesturePhase::Ended,
                cursor: self.last_cursor,
            });
        }
        None
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn reset(&mut self) {
        self.active = false;
    }
}

/// Stateful phased pinch-zoom gesture state machine (`MayBegin -> Began -> Changed -> Ended`).
#[derive(Debug, Default)]
pub struct PinchZoomFsm {
    active: bool,
    last_event_ms: u64,
    last_cursor: (f64, f64),
    end_delay_ms: u64,
}

impl PinchZoomFsm {
    pub fn push(
        &mut self,
        magnification: f64,
        cursor: (f64, f64),
        now_ms: u64,
        end_delay_ms: u32,
    ) -> Vec<OutputAction> {
        if magnification.abs() < 1e-6 {
            return Vec::new();
        }
        self.last_event_ms = now_ms;
        self.last_cursor = cursor;
        self.end_delay_ms = end_delay_ms as u64;

        if !self.active {
            self.active = true;
            vec![
                OutputAction::PinchZoom {
                    magnification: 0.0,
                    phase: GesturePhase::MayBegin,
                    cursor,
                },
                OutputAction::PinchZoom {
                    magnification,
                    phase: GesturePhase::Began,
                    cursor,
                },
            ]
        } else {
            vec![OutputAction::PinchZoom {
                magnification,
                phase: GesturePhase::Changed,
                cursor,
            }]
        }
    }

    pub fn poll_timeout(&mut self, now_ms: u64) -> Option<OutputAction> {
        if !self.active {
            return None;
        }
        if now_ms.saturating_sub(self.last_event_ms) >= self.end_delay_ms {
            self.active = false;
            return Some(OutputAction::PinchZoom {
                magnification: 0.0,
                phase: GesturePhase::Ended,
                cursor: self.last_cursor,
            });
        }
        None
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn reset(&mut self) {
        self.active = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trackpad_swipe_lifecycle_matches_messages_phases() {
        let mut fsm = TrackpadSwipeFsm::default();

        let start = fsm.push(12.0, (400.0, 300.0), 1000, 140);
        assert_eq!(start.len(), 2);
        assert!(matches!(
            start[0],
            OutputAction::TrackpadSwipe {
                phase: GesturePhase::MayBegin,
                ..
            }
        ));
        assert!(matches!(
            start[1],
            OutputAction::TrackpadSwipe {
                phase: GesturePhase::Began,
                ..
            }
        ));

        let mid = fsm.push(8.0, (400.0, 300.0), 1040, 140);
        assert_eq!(mid.len(), 1);
        assert!(matches!(
            mid[0],
            OutputAction::TrackpadSwipe {
                phase: GesturePhase::Changed,
                ..
            }
        ));

        assert!(fsm.poll_timeout(1150).is_none());
        let end = fsm.poll_timeout(1180);
        assert!(matches!(
            end,
            Some(OutputAction::TrackpadSwipe {
                phase: GesturePhase::Ended,
                ..
            })
        ));
        assert!(!fsm.is_active());
    }
}
