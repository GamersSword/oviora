//! Pure device selection, hotplug enumeration throttling, and "follow last pressed" state machine.
//!
//! Mirrors `ControllerInput.cpp:22-96` generically over a device handle `T` so every selection
//! rule is tested directly without requiring SDL or physical hardware.

use oviora_remoteplay::types::HostTime;

/// Enumeration retry interval in 100 ns units (1.0 second; `ControllerInput.cpp:84`).
pub const ENUMERATE_INTERVAL_100NS: HostTime = 10_000_000;

/// An opened gamepad slot binding its SDL instance ID to its handle.
#[derive(Debug, PartialEq, Eq)]
pub struct DeviceSlot<T> {
    pub id: u32,
    pub handle: T,
}

/// Result of reconciling connected devices at the start of a poll tick.
#[derive(Debug)]
pub struct ReconcileOutcome<T> {
    /// Active pad that disconnected and must be deactivated and closed by the caller.
    pub deactivated_active: Option<DeviceSlot<T>>,
    /// Inactive follow-mode pads that disconnected and must be closed by the caller.
    pub closed_others: Vec<DeviceSlot<T>>,
    /// True when a pad from `others` was promoted to `active` and must now be activated.
    pub promoted_new_active: bool,
}

/// Result of a button-down switch in follow-last-pressed mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchOutcome {
    Unchanged,
    /// `active` was swapped: caller must deactivate the previous pad (now last in `others`)
    /// and activate the new `active` pad.
    Switched {
        previous_id: u32,
        new_id: u32,
    },
}

/// Tracks the active gamepad, secondary pads in follow mode, preferred device filter, and
/// 1-second enumeration cadence.
#[derive(Debug)]
pub struct DeviceSelector<T> {
    active: Option<DeviceSlot<T>>,
    others: Vec<DeviceSlot<T>>,
    follow: bool,
    preferred_device: u32,
    enumerate_at: HostTime,
}

impl<T> Default for DeviceSelector<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> DeviceSelector<T> {
    pub fn new() -> Self {
        Self {
            active: None,
            others: Vec::new(),
            follow: false,
            preferred_device: 0,
            enumerate_at: 0,
        }
    }

    pub fn set_preferred_device(&mut self, preferred_device: u32) {
        self.preferred_device = preferred_device;
    }

    pub const fn preferred_device(&self) -> u32 {
        self.preferred_device
    }

    pub const fn follow_last_pressed(&self) -> bool {
        self.follow
    }

    pub const fn enumerate_at(&self) -> HostTime {
        self.enumerate_at
    }

    /// Forces the next poll to enumerate immediately (e.g. on hotplug events).
    pub fn invalidate_enumeration(&mut self) {
        self.enumerate_at = 0;
    }

    pub fn active(&self) -> Option<&DeviceSlot<T>> {
        self.active.as_ref()
    }

    pub fn active_mut(&mut self) -> Option<&mut DeviceSlot<T>> {
        self.active.as_mut()
    }

    pub fn active_id(&self) -> Option<u32> {
        self.active.as_ref().map(|s| s.id)
    }

    pub fn others(&self) -> &[DeviceSlot<T>] {
        &self.others
    }

    pub fn open_count(&self) -> usize {
        usize::from(self.active.is_some()) + self.others.len()
    }

    pub fn is_opened(&self, id: u32) -> bool {
        self.active.as_ref().is_some_and(|s| s.id == id)
            || self.others.iter().any(|s| s.id == id)
    }

    /// Updates follow-last-pressed mode (`ControllerInput.cpp:37-41`).
    ///
    /// Returns any closed secondary pads when turning follow mode off.
    pub fn set_follow_last_pressed(&mut self, on: bool) -> Vec<DeviceSlot<T>> {
        let mut closed = Vec::new();
        if !on {
            closed.append(&mut self.others);
        }
        if on != self.follow {
            self.enumerate_at = 0;
        }
        self.follow = on;
        closed
    }

    /// Drains all open pads (others first, then active) and resets follow/enumeration state
    /// (`ControllerInput.cpp:29-36`).
    pub fn drain_for_stop(&mut self) -> (Vec<DeviceSlot<T>>, Option<DeviceSlot<T>>) {
        let others = std::mem::take(&mut self.others);
        let active = self.active.take();
        self.follow = false;
        self.enumerate_at = 0;
        (others, active)
    }

    /// Checks connection health of open pads, removing disconnected ones and promoting the first
    /// healthy pad from `others` in follow mode (`ControllerInput.cpp:69-73`).
    pub fn reconcile_connected<F>(&mut self, mut is_connected: F) -> ReconcileOutcome<T>
    where
        F: FnMut(&T) -> bool,
    {
        let mut deactivated_active = None;
        if let Some(slot) = &self.active
            && !is_connected(&slot.handle)
        {
            deactivated_active = self.active.take();
            self.enumerate_at = 0;
        }

        let mut closed_others = Vec::new();
        let mut promoted_new_active = false;
        if self.follow {
            let mut kept = Vec::with_capacity(self.others.len());
            for slot in self.others.drain(..) {
                if is_connected(&slot.handle) {
                    kept.push(slot);
                } else {
                    closed_others.push(slot);
                }
            }
            self.others = kept;
            if self.active.is_none() && !self.others.is_empty() {
                let next = self.others.remove(0);
                self.active = Some(next);
                promoted_new_active = true;
            }
        }

        ReconcileOutcome {
            deactivated_active,
            closed_others,
            promoted_new_active,
        }
    }

    /// Returns true if enumeration should run at `now` (`ControllerInput.cpp:77`).
    pub fn should_enumerate(&self, now: HostTime) -> bool {
        (self.active.is_none() || self.follow) && now >= self.enumerate_at
    }

    /// Opens eligible devices from `available_ids` and advances the 1-second throttle
    /// (`ControllerInput.cpp:77-85`).
    ///
    /// Returns `true` if a new `active` pad was selected during this enumeration pass.
    pub fn enumerate<F>(&mut self, now: HostTime, available_ids: &[u32], mut open: F) -> bool
    where
        F: FnMut(u32) -> Option<T>,
    {
        if !self.should_enumerate(now) {
            return false;
        }
        let mut activated_new = false;
        for &id in available_ids {
            if !(self.follow || self.active.is_none()) {
                break;
            }
            if (self.preferred_device != 0 && id != self.preferred_device) || self.is_opened(id) {
                continue;
            }
            if let Some(handle) = open(id) {
                let slot = DeviceSlot { id, handle };
                if self.active.is_none() {
                    self.active = Some(slot);
                    activated_new = true;
                } else {
                    self.others.push(slot);
                }
            }
        }
        self.enumerate_at = now + ENUMERATE_INTERVAL_100NS;
        activated_new
    }

    /// Handles a gamepad button-down event in follow-last-pressed mode (`ControllerInput.cpp:92-95`).
    ///
    /// Only switches when `follow && focused`, an active pad exists, and `which` belongs to an
    /// already-open secondary pad in `others`.
    pub fn on_button_down(&mut self, which: u32, focused: bool) -> SwitchOutcome {
        if !self.follow || !focused {
            return SwitchOutcome::Unchanged;
        }
        let Some(active_id) = self.active_id() else {
            return SwitchOutcome::Unchanged;
        };
        if which == active_id {
            return SwitchOutcome::Unchanged;
        }
        let Some(pos) = self.others.iter().position(|s| s.id == which) else {
            return SwitchOutcome::Unchanged;
        };
        let next = self.others.remove(pos);
        let prev = self.active.replace(next).expect("checked active_id");
        let previous_id = prev.id;
        self.others.push(prev);
        SwitchOutcome::Switched {
            previous_id,
            new_id: which,
        }
    }
}
