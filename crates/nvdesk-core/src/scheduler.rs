use std::time::Duration;
use tokio::time::{interval_at, Instant, Interval, MissedTickBehavior};

#[derive(Debug, Clone, Copy)]
pub enum SchedulerEvent {
    /// One heartbeat of the desktop: the per-display rotation clocks are
    /// checked against it, so a display rotates on its own schedule instead of
    /// the whole desktop switching in lockstep.
    Tick,
    RefreshRemote,
}

pub struct Scheduler {
    tick_interval: Interval,
    remote_interval: Interval,
}

impl Scheduler {
    /// `remote_every` paces the remote source refresh; the heartbeat is fixed
    /// at one second because the rotation clocks only need second resolution.
    pub fn new(remote_every: Duration) -> Self {
        let tick_period = Duration::from_secs(1);
        let mut tick_interval = interval_at(Instant::now() + tick_period, tick_period);
        tick_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let mut remote_interval = interval_at(Instant::now() + remote_every, remote_every);
        remote_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        Self {
            tick_interval,
            remote_interval,
        }
    }

    pub async fn next_event(&mut self) -> SchedulerEvent {
        tokio::select! {
            _ = self.tick_interval.tick() => SchedulerEvent::Tick,
            _ = self.remote_interval.tick() => SchedulerEvent::RefreshRemote,
        }
    }
}
