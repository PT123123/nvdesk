//! Per-display rotation slots.
//!
//! Every physical display gets its own [`RotationManager`] and therefore its
//! own queue cursor: two displays never advance each other's sequence, and one
//! display draining its collections cannot starve another. A screen rotates on
//! its own clock, so three screens can be on three different wallpapers at the
//! same moment and change at different times.
//!
//! The leftover `default` queue only carries a pre-slot state file forward; it
//! is not drawn from once displays can be enumerated.

use crate::rotation::RotationManager;
use crate::sources::ImageCandidate;
use crate::state::PersistedSlot;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How many queue fronts [`SlotStore::all_candidates`] puts ahead of the rest,
/// so the prefetch pump starts with what a display is about to show.
const QUEUE_LOOKAHEAD: usize = 24;

#[derive(Debug, Default)]
pub struct SlotStore {
    /// The last candidate list every queue was built from, so a slot created
    /// later (a display was hot-plugged) starts with the same pool instead of
    /// an empty one.
    candidates: Vec<ImageCandidate>,
    /// One queue per display, keyed by its stable device path.
    slots: HashMap<String, RotationManager>,
    /// Legacy queue from before per-display slots existed; kept so an old
    /// state file still loads, and so `export_state` can carry the field.
    default: RotationManager,
    /// Wallpaper currently on each display, for the state file.
    last_path: HashMap<String, String>,
    /// Display name per slot key, carried into the state file.
    names: HashMap<String, String>,
    /// Display key -> when it is allowed to rotate next.
    next_due: HashMap<String, Instant>,
}

impl SlotStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuild every queue from `candidates`.
    ///
    /// Each slot receives its own copy of the pool: candidates are cheap to
    /// clone (id + source) and a shared pool would let one display consume the
    /// entries another display is waiting for.
    pub fn rebuild_pools(&mut self, candidates: Vec<ImageCandidate>) {
        self.candidates = candidates.clone();
        self.default.rebuild_pool(candidates.clone());
        for slot in self.slots.values_mut() {
            slot.rebuild_pool(candidates.clone());
        }
    }

    /// The largest pool in the store: the switch path uses it as its attempt
    /// budget, and an empty store means there is nothing to switch to.
    pub fn pool_size(&self) -> usize {
        self.slots
            .values()
            .map(|slot| slot.pool_size())
            .chain(std::iter::once(self.default.pool_size()))
            .max()
            .unwrap_or(0)
    }

    /// The queue a display draws from, creating it on first use (a display
    /// plugged in after the pools were built must not start empty).
    pub fn manager_mut(&mut self, key: &str) -> &mut RotationManager {
        let pool = self.candidates.clone();
        self.slots.entry(key.to_string()).or_insert_with(|| {
            let mut fresh = RotationManager::new();
            fresh.rebuild_pool(pool);
            fresh
        })
    }

    /// Drop a display that is no longer attached, together with its schedule.
    pub fn remove_display(&mut self, key: &str) {
        self.slots.remove(key);
        self.names.remove(key);
        self.last_path.remove(key);
        self.next_due.remove(key);
    }

    pub fn has_slot(&self, key: &str) -> bool {
        self.slots.contains_key(key)
    }

    /// Drop a deleted wallpaper from every queue and from the candidate cache,
    /// so no display rotates back to a file that is gone. Returns true when
    /// anything was removed.
    pub fn remove_by_path(&mut self, target: &std::path::Path) -> bool {
        let canonical = target
            .canonicalize()
            .unwrap_or_else(|_| target.to_path_buf());
        let matches = |candidate: &ImageCandidate| {
            candidate
                .local_path()
                .ok()
                .flatten()
                .is_some_and(|path| path.canonicalize().unwrap_or(path) == canonical)
        };

        self.candidates.retain(|candidate| !matches(candidate));
        let before = self.all_candidates().len();
        self.default.remove_by_path(target);
        for slot in self.slots.values_mut() {
            slot.remove_by_path(target);
        }
        before != self.all_candidates().len()
    }

    pub fn slot_pool_size(&self, key: &str) -> usize {
        self.slots
            .get(key)
            .map(|slot| slot.pool_size())
            .unwrap_or(0)
    }

    /// The id the shared (legacy) queue would hand out next. Only meaningful
    /// for a state file from before per-display slots existed.
    pub fn default_next_id(&self) -> String {
        self.default
            .upcoming(1)
            .first()
            .map(|candidate| candidate.id.clone())
            .unwrap_or_default()
    }

    /// The id a display's queue would hand out next, without consuming it.
    pub fn slot_next_id(&self, key: &str) -> String {
        self.slots
            .get(key)
            .and_then(|slot| slot.upcoming(1).first().cloned())
            .map(|candidate| candidate.id)
            .unwrap_or_default()
    }

    pub fn slot_upcoming_count(&self, key: &str, limit: usize) -> usize {
        self.slots
            .get(key)
            .map(|slot| slot.upcoming(limit).len())
            .unwrap_or(0)
    }

    /// The ids a display's queue will hand out next, without consuming them.
    pub fn slot_upcoming_ids(&self, key: &str, limit: usize) -> Vec<String> {
        self.slots
            .get(key)
            .map(|slot| {
                slot.upcoming(limit)
                    .into_iter()
                    .map(|candidate| candidate.id)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every distinct candidate across all queues, nearest-in-queue first: the
    /// prefetch pump warms whatever some display will ask for next, and the
    /// fronts of the queues are exactly those.
    pub fn all_candidates(&self) -> Vec<ImageCandidate> {
        fn dedup(candidates: impl Iterator<Item = ImageCandidate>) -> Vec<ImageCandidate> {
            let mut seen = std::collections::HashSet::new();
            let mut out = Vec::new();
            for candidate in candidates {
                if seen.insert(candidate.id.clone()) {
                    out.push(candidate);
                }
            }
            out
        }

        // Real displays come first: the leftover shared queue only carries an
        // old state file forward and must not jump ahead of them.
        dedup(
            self.slots
                .values()
                .flat_map(|slot| slot.upcoming(QUEUE_LOOKAHEAD))
                .chain(self.default.upcoming(QUEUE_LOOKAHEAD))
                .chain(self.slots.values().flat_map(|slot| slot.candidates()))
                .chain(self.default.candidates()),
        )
    }

    /// Arm a display to rotate once after `delay`.
    pub fn arm(&mut self, key: &str, delay: Duration) {
        self.next_due
            .insert(key.to_string(), Instant::now() + delay);
    }

    /// Displays whose rotation is due at `now`, in no particular order.
    pub fn due_keys(&self, now: Instant) -> Vec<String> {
        self.next_due
            .iter()
            .filter(|(_, due)| **due <= now)
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Record that a display just rotated, so it waits a full interval again.
    pub fn mark_advanced(&mut self, key: &str, interval: Duration) {
        self.arm(key, interval);
    }

    /// Forget a display's schedule (used when the interval is disabled).
    pub fn disarm(&mut self, key: &str) {
        self.next_due.remove(key);
    }

    pub fn set_last_path(&mut self, key: &str, path: &str) {
        self.last_path.insert(key.to_string(), path.to_string());
    }

    /// Every display that currently has a wallpaper recorded.
    ///
    /// This is what lets the daemon put the desktop back after the engine
    /// process is replaced (crash, update): its slots live in that process,
    /// ours survive here.
    pub fn assigned_paths(&self, keys: &[String]) -> Vec<(String, String)> {
        keys.iter()
            .filter_map(|key| {
                self.last_path(key)
                    .map(|path| (key.clone(), path.to_string()))
            })
            .collect()
    }

    pub fn last_path(&self, key: &str) -> Option<&str> {
        self.last_path.get(key).map(String::as_str)
    }

    /// Restore the per-display cursors. Call *after* [`SlotStore::rebuild_pools`]:
    /// restoring filters ids against the pool, so an empty pool would drop
    /// everything.
    pub fn restore_slots(&mut self, saved: &[PersistedSlot]) {
        for slot in saved {
            let mut manager = RotationManager::new();
            // Restore filters ids against the pool, so the pool has to be in
            // place before the cursor is: an empty pool would drop every entry.
            manager.rebuild_pool(self.candidates.clone());
            manager.restore_queue(&slot.remaining_queue, &slot.shown_ids);
            self.slots.insert(slot.monitor_key.clone(), manager);
            if let Some(path) = &slot.last_path {
                self.last_path
                    .insert(slot.monitor_key.clone(), path.clone());
            }
        }
    }

    pub fn restore_shared_queue(&mut self, remaining: &[String], shown: &[String]) {
        self.default.restore_queue(remaining, shown);
    }

    /// The whole persisted state this store owns: the shared queue in the
    /// top-level fields (so an older build still finds its queue) and the
    /// per-display cursors beside it.
    pub fn export_state(&self) -> crate::state::PersistedState {
        let (remaining_queue, shown_ids) = self.default.export_queue();
        crate::state::PersistedState {
            remaining_queue,
            shown_ids,
            last_image_id: None,
            favorites: Vec::new(),
            blocked_cache_keys: Vec::new(),
            monitor_profiles: Vec::new(),
            monitor_order: Vec::new(),
            wallpaper_order: Vec::new(),
            wallpaper_usage: Vec::new(),
            slots: self.export_slots(),
        }
    }

    /// RSS candidates queued anywhere: a local source refresh replaces the
    /// local list, and the remote entries have to be carried over by hand.
    pub fn rss_candidates(&self) -> Vec<ImageCandidate> {
        self.all_candidates()
            .into_iter()
            .filter(|candidate| matches!(candidate.origin, crate::sources::Origin::Rss))
            .collect()
    }

    /// Export the per-display state, key-sorted so the file stays stable.
    pub fn export_slots(&self) -> Vec<PersistedSlot> {
        let mut out: Vec<PersistedSlot> = self
            .slots
            .iter()
            .map(|(key, manager)| {
                let (remaining_queue, shown_ids) = manager.export_queue();
                PersistedSlot {
                    monitor_key: key.clone(),
                    monitor_name: self.names.get(key).cloned().unwrap_or_default(),
                    remaining_queue,
                    shown_ids,
                    last_path: self.last_path.get(key).cloned(),
                }
            })
            .collect();
        out.sort_by(|a, b| a.monitor_key.cmp(&b.monitor_key));
        out
    }

    /// Remember the display name that goes into the exported state, so a slot
    /// restored on a later run still names the screen it belongs to.
    pub fn note_display_name(&mut self, key: &str, name: &str) {
        if self.slots.contains_key(key) {
            self.names.insert(key.to_string(), name.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::Origin;
    use std::path::PathBuf;

    fn candidate(id: &str) -> ImageCandidate {
        ImageCandidate::local(
            id.to_string(),
            Origin::Directory,
            PathBuf::from(format!("{id}.jpg")),
            None,
        )
    }

    fn store_with(ids: &[&str]) -> SlotStore {
        let mut store = SlotStore::new();
        store.rebuild_pools(ids.iter().map(|id| candidate(id)).collect());
        store
    }

    /// Each display owns its cursor over the same pool: draining one queue must
    /// not consume anything from another.
    #[test]
    fn every_display_draws_from_its_own_queue() {
        let mut store = store_with(&["a", "b", "c"]);

        let screen_1_first = store.manager_mut("screen-1").next().unwrap().id;
        assert!(["a", "b", "c"].contains(&screen_1_first.as_str()));
        // Screen 2's pick is invisible to screen 1's queue.
        store.manager_mut("screen-2").next();

        let mut cycle = vec![screen_1_first];
        for _ in 0..2 {
            cycle.push(store.manager_mut("screen-1").next().unwrap().id);
        }
        let unique: std::collections::HashSet<_> = cycle.iter().collect();
        assert_eq!(unique.len(), 3, "a queue cycles without repeating");

        // Screen 1 took three entries, screen 2 only one, and neither sees the
        // other's consumption.
        assert_eq!(store.slot_upcoming_count("screen-1", 10), 0);
        assert_eq!(store.slot_upcoming_count("screen-2", 10), 2);
    }

    /// Creating a slot after the pool was built must not leave it empty: it
    /// clones the last candidate list.
    #[test]
    fn a_slot_created_later_gets_the_current_pool() {
        let mut store = store_with(&["a", "b"]);
        assert!(!store.has_slot("late"));
        let picked = store
            .manager_mut("late")
            .next()
            .expect("late slot starts with the pool");
        assert!(store.has_slot("late"));
        assert!(["a", "b"].contains(&picked.id.as_str()));
    }

    #[test]
    fn schedule_reports_only_the_displays_that_are_due() {
        let mut store = SlotStore::new();
        store.arm("screen-1", Duration::from_millis(5));
        store.arm("screen-9", Duration::from_secs(60));

        std::thread::sleep(Duration::from_millis(20));
        let due = store.due_keys(Instant::now());
        assert_eq!(due, vec!["screen-1".to_string()]);

        store.mark_advanced("screen-1", Duration::from_secs(30));
        assert!(store.due_keys(Instant::now()).is_empty());
        store.disarm("screen-1");
        store.disarm("screen-9");
    }

    /// Export/restore keeps each display's cursor and its last wallpaper, and
    /// the state survives a fresh store over the same pool.
    #[test]
    fn slot_cursors_round_trip_through_exported_state() {
        let mut store = store_with(&["a", "b", "c"]);
        let first = store.manager_mut("screen-2").next().unwrap();
        store.set_last_path("screen-2", r"C:\pics\a.jpg");
        store.note_display_name("screen-2", "主屏");

        let saved = store.export_slots();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].monitor_key, "screen-2");
        assert_eq!(saved[0].monitor_name, "主屏");
        assert_eq!(saved[0].last_path.as_deref(), Some(r"C:\pics\a.jpg"));

        let mut restored = store_with(&["a", "b", "c"]);
        restored.restore_slots(&saved);
        // The restored queue already showed `first`, so the next pick differs.
        let next = restored
            .manager_mut("screen-2")
            .next()
            .expect("restored slot keeps its pool");
        assert_ne!(
            next.id, first.id,
            "the cursor moved past the shown wallpaper"
        );
        assert_eq!(restored.last_path("screen-2"), Some(r"C:\pics\a.jpg"));
    }

    /// Removing a display drops its queue and schedule with it.
    #[test]
    fn removing_a_display_drops_its_slot() {
        let mut store = store_with(&["a", "b"]);
        store.manager_mut("gone").next();
        store.arm("gone", Duration::ZERO);
        assert!(store.has_slot("gone"));

        store.remove_display("gone");
        assert!(!store.has_slot("gone"));
        assert!(store.due_keys(Instant::now()).is_empty());
    }

    /// A source refresh rebuilds the pools but keeps the cursors that still
    /// point at something — otherwise every directory scan would restart every
    /// display's cycle.
    #[test]
    fn rebuilding_the_pools_keeps_a_slot_cursor() {
        let mut store = store_with(&["a", "b", "c"]);
        store.restore_slots(&[PersistedSlot {
            monitor_key: "screen-1".into(),
            remaining_queue: vec!["b".into(), "c".into()],
            shown_ids: vec!["a".into()],
            ..PersistedSlot::default()
        }]);

        // The refresh drops "a" and adds "d": the cursor keeps its order and
        // the new entry joins behind it instead of restarting the cycle.
        store.rebuild_pools(vec![candidate("b"), candidate("c"), candidate("d")]);
        assert_eq!(store.slot_upcoming_ids("screen-1", 10), vec!["b", "c", "d"]);
        assert_eq!(
            store.slot_next_id("screen-1"),
            "b",
            "the cursor survives the rebuild"
        );
    }

    /// Restoring ignores ids the pool no longer knows, so a stale state file
    /// cannot pin a slot's queue forever.
    #[test]
    fn restoring_drops_ids_the_pool_no_longer_has() {
        let mut store = store_with(&["a", "b"]);
        store.restore_slots(&[PersistedSlot {
            monitor_key: "screen-1".into(),
            remaining_queue: vec!["gone".into(), "a".into()],
            shown_ids: vec!["also-gone".into()],
            ..PersistedSlot::default()
        }]);
        assert_eq!(store.slot_upcoming_ids("screen-1", 10), vec!["a"]);
    }

    /// The prefetch pump works off this list: queue fronts first (what a
    /// display is about to show), each candidate once even when several
    /// displays hold the same one.
    #[test]
    fn all_candidates_puts_queue_fronts_first_and_dedupes() {
        let mut store = store_with(&["a", "b", "c"]);
        // Two displays whose queues both start at the same two entries.
        for key in ["screen-1", "screen-2"] {
            store.restore_slots(&[PersistedSlot {
                monitor_key: key.into(),
                remaining_queue: vec!["a".into(), "b".into()],
                ..PersistedSlot::default()
            }]);
        }
        let ids: Vec<String> = store
            .all_candidates()
            .into_iter()
            .map(|candidate| candidate.id)
            .collect();
        assert_eq!(ids.len(), 3, "no duplicates across queues");
        assert!(ids.iter().position(|id| id == "a") <= Some(1));
        assert!(ids.iter().position(|id| id == "b") <= Some(1));
    }

    /// Deleting a wallpaper removes it from every display's queue and from the
    /// candidate cache, so no screen rotates back to a file that is gone.
    #[test]
    fn removing_a_wallpaper_reaches_every_queue() {
        let mut store = store_with(&["a", "b", "c"]);
        store.restore_slots(&[PersistedSlot {
            monitor_key: "screen-1".into(),
            remaining_queue: vec!["a".into(), "b".into()],
            ..PersistedSlot::default()
        }]);

        assert!(store.remove_by_path(std::path::Path::new("b.jpg")));
        assert_eq!(store.slot_upcoming_ids("screen-1", 10), vec!["a"]);
        assert!(
            !store
                .all_candidates()
                .iter()
                .any(|candidate| candidate.id == "b"),
            "the deleted file leaves the prefetch list too"
        );
        assert!(!store.remove_by_path(std::path::Path::new("never-existed.jpg")));
    }

    /// What the daemon re-pushes after the engine's process was replaced: only
    /// the displays that actually have a wallpaper recorded.
    #[test]
    fn assigned_paths_report_only_displays_with_a_wallpaper() {
        let mut store = store_with(&["a", "b"]);
        assert!(store.assigned_paths(&["s1".into(), "s2".into()]).is_empty());

        store.set_last_path("s1", r"C:\pics\a.jpg");
        store.manager_mut("s1").next();

        assert_eq!(
            store.assigned_paths(&["s1".into(), "s2".into()]),
            vec![("s1".to_string(), r"C:\pics\a.jpg".to_string())]
        );
    }

    /// The whole persisted state keeps the shared queue in the legacy fields,
    /// so a pre-slot state file still loads after an upgrade.
    #[test]
    fn export_state_carries_the_shared_queue_in_the_legacy_fields() {
        let mut store = store_with(&["a", "b"]);
        store.restore_shared_queue(&["a".into()], &[]);

        let state = store.export_state();
        assert_eq!(state.remaining_queue, vec!["a".to_string()]);
        assert!(state.slots.is_empty(), "no per-display slots yet");

        let mut loaded = SlotStore::new();
        loaded.rebuild_pools(vec![candidate("a"), candidate("b")]);
        loaded.restore_shared_queue(&state.remaining_queue, &state.shown_ids);
        loaded.restore_slots(&state.slots);
        assert_eq!(loaded.slot_upcoming_count("screen-1", 10), 0);
        assert_eq!(loaded.default_next_id(), "a");
    }
}
