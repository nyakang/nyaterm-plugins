//! Selective scanout progress is independent of new decoder damage.
use crate::frame::{SurfaceError, validate_rect};
use nyaterm_remote_desktop::DirtyRect;
use nyaterm_remote_desktop::spice::display::{SpiceDisplayId, SpiceMonitor};
use nyaterm_remote_desktop::spice::protocol::SpicePresentationTarget;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameTicket {
    generation: u64,
    serial: u64,
}

struct Scanout {
    remaining: DirtyRect,
    initial: bool,
}

#[derive(Default)]
pub struct Selection {
    generation: Option<u64>,
    paused: bool,
    topology: Option<Vec<SpiceMonitor>>,
    target: Option<SpicePresentationTarget>,
    scanout: Option<Scanout>,
    serial: u64,
    pending: Option<(FrameTicket, DirtyRect)>,
}

impl Selection {
    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if paused {
            self.invalidate();
        }
    }

    pub fn is_legacy(&self) -> bool {
        self.generation.is_none()
    }

    pub fn accepts(&self, generation: u64) -> bool {
        self.generation.is_none_or(|current| generation > current)
    }

    pub fn select(&mut self, generation: u64, target: Option<SpicePresentationTarget>) -> bool {
        if self.paused
            || !self.accepts(generation)
            || target
                .as_ref()
                .is_some_and(|target| target.monitor.validate().is_err())
        {
            return false;
        }
        self.generation = Some(generation);
        self.invalidate();
        self.scanout = target.as_ref().map(|target| Scanout {
            remaining: crop(target),
            initial: true,
        });
        self.target = target;
        true
    }

    pub fn invalidate(&mut self) {
        // Generation is retained: old requests cannot revive a retired surface.
        self.target = None;
        self.scanout = None;
        self.pending = None;
    }

    pub fn monitors_changed(&mut self, monitors: &[SpiceMonitor]) -> bool {
        if self.topology.as_deref() == Some(monitors) {
            return false;
        }
        self.topology = Some(monitors.to_vec());
        self.invalidate();
        true
    }

    pub fn target(&self) -> Option<&SpicePresentationTarget> {
        self.target.as_ref()
    }

    pub fn needs_damage(&self) -> bool {
        self.target.is_some() && self.scanout.is_none() && self.pending.is_none()
    }

    pub fn damage(&mut self, rect: DirtyRect) -> Result<(), SurfaceError> {
        let Some(target) = &self.target else {
            return Ok(());
        };
        let bounds = crop(target);
        validate_rect(rect, bounds.x + bounds.width, bounds.y + bounds.height)?;
        if rect.x < bounds.x || rect.y < bounds.y || !self.needs_damage() {
            return Err(SurfaceError::Rectangle);
        }
        self.scanout = Some(Scanout {
            remaining: rect,
            initial: false,
        });
        Ok(())
    }

    pub fn prepare(
        &mut self,
        max_bytes: usize,
    ) -> Result<Option<(FrameTicket, DirtyRect)>, SurfaceError> {
        if self.pending.is_some() {
            return Ok(None);
        }
        let Some(scanout) = &self.scanout else {
            return Ok(None);
        };
        let rect = scanout.remaining;
        let rows = max_bytes / (rect.width as usize * 4);
        if rows == 0 {
            return Err(SurfaceError::ChunkBudget);
        }
        let rect = DirtyRect {
            height: rows.min(rect.height as usize) as u32,
            ..rect
        };
        self.serial = self.serial.wrapping_add(1);
        let ticket = FrameTicket {
            generation: self.generation.expect("selected target"),
            serial: self.serial,
        };
        self.pending = Some((ticket, rect));
        Ok(self.pending)
    }

    /// Only a successful enqueue consumes rows or confirms a complete snapshot.
    pub fn queued(&mut self, ticket: FrameTicket) -> Option<(u64, SpicePresentationTarget)> {
        let (pending, rect) = self.pending?;
        if pending != ticket {
            return None;
        }
        self.pending = None;
        let scanout = self.scanout.as_mut()?;
        scanout.remaining.y += rect.height;
        scanout.remaining.height -= rect.height;
        if scanout.remaining.height != 0 {
            return None;
        }
        let initial = scanout.initial;
        self.scanout = None;
        initial.then(|| {
            (
                ticket.generation,
                self.target.as_ref().expect("selected target").clone(),
            )
        })
    }

    pub fn rejected(&mut self, ticket: FrameTicket) {
        if self.pending.is_some_and(|(pending, _)| pending == ticket) {
            self.pending = None;
        }
    }
}

/// Only primary surfaces exist in this decoder adapter. Resolve against the
/// actual surface extent, not merely the protocol's maximum monitor dimensions.
pub fn resolve_target<'a>(
    requested: SpiceDisplayId,
    monitors: impl Iterator<Item = &'a SpiceMonitor>,
    mut surface: impl FnMut(u32) -> Option<(u64, u32, u32)>,
) -> Option<SpicePresentationTarget> {
    let mut first = None;
    for monitor in monitors {
        let Some((epoch, width, height)) = surface(monitor.id.channel) else {
            continue;
        };
        if monitor.surface != 0
            || monitor.validate().is_err()
            || monitor
                .x
                .checked_add(monitor.width)
                .is_none_or(|right| right > width)
            || monitor
                .y
                .checked_add(monitor.height)
                .is_none_or(|bottom| bottom > height)
        {
            continue;
        }
        let target = SpicePresentationTarget {
            monitor: monitor.clone(),
            epoch,
        };
        if monitor.id == requested {
            return Some(target);
        }
        first.get_or_insert(target);
    }
    first
}

pub fn crop(target: &SpicePresentationTarget) -> DirtyRect {
    DirtyRect {
        x: target.monitor.x,
        y: target.monitor.y,
        width: target.monitor.width,
        height: target.monitor.height,
    }
}

#[cfg(test)]
mod tests {
    use crate::frame::selection::{Selection, crop, resolve_target};
    use crate::frame::{DamageTracker, FRAME_CHUNK_BYTES};
    use nyaterm_remote_desktop::DirtyRect;
    use nyaterm_remote_desktop::spice::display::{SpiceDisplayId, SpiceMonitor};
    use nyaterm_remote_desktop::spice::protocol::SpicePresentationTarget;

    fn target(monitor: u32) -> SpicePresentationTarget {
        SpicePresentationTarget {
            monitor: SpiceMonitor {
                id: SpiceDisplayId {
                    channel: 0,
                    monitor,
                },
                surface: 0,
                x: monitor * 1920,
                y: 17,
                width: 1920,
                height: 1080,
            },
            epoch: 3,
        }
    }

    #[test]
    fn monitor_resolution_rejects_missing_and_out_of_surface_crops_and_falls_back() {
        let first = target(0).monitor;
        let second = target(1).monitor;
        let mut unsupported = second.clone();
        unsupported.id.channel = 2;
        unsupported.id.monitor = 0;
        unsupported.surface = 1;
        let monitors = [unsupported.clone(), first.clone(), second.clone()];
        let layout = |channel| (channel == 0).then_some((7, 3840, 2160));
        let selected = resolve_target(second.id, monitors.iter(), layout).unwrap();
        assert_eq!(selected.monitor, second);
        assert_eq!(selected.epoch, 7);
        assert_eq!(
            resolve_target(unsupported.id, monitors.iter(), layout)
                .unwrap()
                .monitor,
            first
        );
        let small_layout = |channel| (channel == 0).then_some((8, 1920, 2160));
        assert_eq!(
            resolve_target(second.id, monitors.iter(), small_layout)
                .unwrap()
                .monitor,
            first
        );
        assert!(resolve_target(first.id, monitors.iter(), |_| None).is_none());
    }

    #[test]
    fn repeated_identical_monitors_preserve_progress_but_real_topology_changes_retire_it() {
        let selected = target(0);
        let mut selection = Selection::default();
        assert!(selection.monitors_changed(std::slice::from_ref(&selected.monitor)));
        selection.select(1, Some(selected.clone()));
        let (ticket, _) = selection.prepare(FRAME_CHUNK_BYTES).unwrap().unwrap();
        assert!(!selection.monitors_changed(std::slice::from_ref(&selected.monitor)));
        selection.queued(ticket);
        let (_, next) = selection.prepare(FRAME_CHUNK_BYTES).unwrap().unwrap();
        assert!(next.y > selected.monitor.y);
        assert!(selection.monitors_changed(&[]));
        assert!(selection.target().is_none());
        assert!(selection.prepare(FRAME_CHUNK_BYTES).unwrap().is_none());
        assert!(!selection.select(1, Some(selected)));
    }

    #[test]
    fn migration_discards_pending_snapshot_and_requires_a_new_selection_after_resume() {
        let mut selection = Selection::default();
        selection.select(1, Some(target(0)));
        let (ticket, _) = selection.prepare(FRAME_CHUNK_BYTES).unwrap().unwrap();
        selection.set_paused(true);
        assert!(selection.paused());
        assert!(selection.queued(ticket).is_none());
        assert!(!selection.select(2, Some(target(0))));
        selection.set_paused(false);
        assert!(!selection.paused());
        assert!(selection.prepare(FRAME_CHUNK_BYTES).unwrap().is_none());
        assert!(!selection.select(1, Some(target(0))));
        assert!(selection.select(3, Some(target(0))));
        assert_eq!(
            selection.prepare(FRAME_CHUNK_BYTES).unwrap().unwrap().1.y,
            target(0).monitor.y,
        );
    }

    #[test]
    fn continuous_damage_cannot_restart_the_initial_crop_or_an_active_delta() {
        let selected = target(1);
        let mut selection = Selection::default();
        let mut damage = DamageTracker::new(3840, 2160).unwrap();
        assert!(selection.is_legacy());
        selection.select(1, Some(selected.clone()));
        let mut next_y = selected.monitor.y;
        let mut ready = None;
        while ready.is_none() {
            damage.mark_full();
            let (ticket, rect) = selection.prepare(FRAME_CHUNK_BYTES).unwrap().unwrap();
            assert_eq!(rect.x, 1920);
            assert_eq!(rect.y, next_y);
            assert!(rect.width as usize * rect.height as usize * 4 <= FRAME_CHUNK_BYTES);
            next_y += rect.height;
            ready = selection.queued(ticket);
        }
        assert_eq!(next_y, selected.monitor.y + selected.monitor.height);
        assert_eq!(ready, Some((1, selected.clone())));
        selection
            .damage(damage.take_region(crop(&selected)).unwrap())
            .unwrap();
        let (first, first_rect) = selection.prepare(FRAME_CHUNK_BYTES).unwrap().unwrap();
        assert!(selection.queued(first).is_none());
        damage.mark_full();
        let (_, second) = selection.prepare(FRAME_CHUNK_BYTES).unwrap().unwrap();
        assert_eq!(second.y, first_rect.y + first_rect.height);
    }

    #[test]
    fn final_stripe_is_not_ready_until_enqueued_and_can_be_retried() {
        let selected = target(0);
        let mut selection = Selection::default();
        selection.select(8, Some(selected.clone()));
        let (ticket, rect) = selection.prepare(16 * 1024 * 1024).unwrap().unwrap();
        assert_eq!(rect, crop(&selected));
        assert!(selection.prepare(FRAME_CHUNK_BYTES).unwrap().is_none());
        selection.rejected(ticket);
        let (retry, retried) = selection.prepare(16 * 1024 * 1024).unwrap().unwrap();
        assert_eq!(retried, rect);
        assert!(selection.queued(ticket).is_none());
        assert_eq!(selection.queued(retry), Some((8, selected)));
    }

    #[test]
    fn rapid_a_b_a_and_topology_retirement_reject_old_tickets_and_generations() {
        let mut selection = Selection::default();
        selection.select(1, Some(target(0)));
        let (old, _) = selection.prepare(FRAME_CHUNK_BYTES).unwrap().unwrap();
        selection.select(2, Some(target(1)));
        selection.select(3, Some(target(0)));
        assert!(!selection.select(2, Some(target(1))));
        let (current, _) = selection.prepare(FRAME_CHUNK_BYTES).unwrap().unwrap();
        assert!(selection.queued(old).is_none());
        assert!(selection.prepare(FRAME_CHUNK_BYTES).unwrap().is_none());
        selection.invalidate();
        assert!(selection.queued(current).is_none());
        assert!(selection.target().is_none());
        assert!(!selection.select(3, Some(target(0))));
        assert!(selection.select(4, Some(target(0))));
        assert!(!selection.is_legacy());
    }

    #[test]
    fn deselected_output_and_damage_outside_the_crop_produce_no_pixels() {
        let mut selection = Selection::default();
        selection.select(1, None);
        assert!(!selection.is_legacy());
        assert!(selection.prepare(FRAME_CHUNK_BYTES).unwrap().is_none());
        let mut damage = DamageTracker::new(3840, 2160).unwrap();
        damage
            .mark(DirtyRect {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            })
            .unwrap();
        assert!(damage.take_region(crop(&target(1))).is_none());
        assert!(damage.is_empty());
    }
}
