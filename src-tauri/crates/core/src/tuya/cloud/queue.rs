//! Pacing of Smart Life cloud requests. Port of `SmartLifeRequestQueue`.
//!
//! * Reads run one at a time, starting at least 500 ms apart.
//! * Commands start at least 120 ms apart, at most four in flight, one at a time per device.
//! * A rate-limit answer pauses both lanes, doubling the pause on each repeat (2 s … 60 s).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::time::Instant;

use super::CloudError;

const READ_SPACING: Duration = Duration::from_millis(500);
const COMMAND_SPACING: Duration = Duration::from_millis(120);
const MAX_COMMANDS_IN_FLIGHT: usize = 4;
const FIRST_PAUSE_MS: f64 = 2_000.0;
const MAX_PAUSE_MS: f64 = 60_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    Read,
    Command,
}

#[derive(Default)]
struct State {
    last_read: Option<Instant>,
    last_command: Option<Instant>,
    paused_until: Option<Instant>,
    failures: u32,
}

pub struct RequestQueue {
    state: Mutex<State>,
    read_gate: AsyncMutex<()>,
    command_start_gate: AsyncMutex<()>,
    command_slots: Semaphore,
    device_gates: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    /// Jitter source in `0.0..1.0`; the pause grows by up to 25 %.
    random: fn() -> f64,
}

fn jitter() -> f64 {
    let mut bytes = [0u8; 4];
    let _ = getrandom::getrandom(&mut bytes);
    f64::from(u32::from_le_bytes(bytes)) / (f64::from(u32::MAX) + 1.0)
}

impl Default for RequestQueue {
    fn default() -> Self {
        Self::with_random(jitter)
    }
}

impl RequestQueue {
    pub fn with_random(random: fn() -> f64) -> Self {
        Self {
            state: Mutex::default(),
            read_gate: AsyncMutex::new(()),
            command_start_gate: AsyncMutex::new(()),
            command_slots: Semaphore::new(MAX_COMMANDS_IN_FLIGHT),
            device_gates: Mutex::default(),
            random,
        }
    }

    /// True while a rate-limit pause is running.
    pub fn cooling_down(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .paused_until
            .is_some_and(|until| Instant::now() < until)
    }

    /// Runs `work` when its lane allows. A command with a `device` also waits for that device's
    /// previous command.
    pub async fn run<T, F, Fut>(&self, lane: Lane, device: Option<&str>, work: F) -> Result<T, CloudError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, CloudError>>,
    {
        let device_gate = match (lane, device) {
            (Lane::Command, Some(id)) => Some(
                self.device_gates
                    .lock()
                    .unwrap()
                    .entry(id.to_string())
                    .or_default()
                    .clone(),
            ),
            _ => None,
        };
        let _device = match &device_gate {
            Some(gate) => Some(gate.lock().await),
            None => None,
        };
        let result = match lane {
            Lane::Read => {
                let _turn = self.read_gate.lock().await;
                self.wait_for_start(lane).await;
                work().await
            }
            Lane::Command => {
                let turn = self.command_start_gate.lock().await;
                let _slot = self
                    .command_slots
                    .acquire()
                    .await
                    .expect("the semaphore is never closed");
                self.wait_for_start(lane).await;
                drop(turn);
                work().await
            }
        };
        let mut state = self.state.lock().unwrap();
        match &result {
            Ok(_) => state.failures = 0,
            Err(CloudError::RateLimited) => {
                let pause = (FIRST_PAUSE_MS * 2f64.powi(state.failures as i32) * (1.0 + (self.random)() * 0.25))
                    .min(MAX_PAUSE_MS);
                state.paused_until = Some(Instant::now() + Duration::from_millis(pause as u64));
                state.failures += 1;
            }
            Err(_) => {}
        }
        result
    }

    /// Sleeps until the lane's spacing and any pause have passed, then records the start.
    async fn wait_for_start(&self, lane: Lane) {
        loop {
            let wait = {
                let state = self.state.lock().unwrap();
                let now = Instant::now();
                let (last, spacing) = match lane {
                    Lane::Read => (state.last_read, READ_SPACING),
                    Lane::Command => (state.last_command, COMMAND_SPACING),
                };
                let spaced = last.map_or(Duration::ZERO, |last| (last + spacing).saturating_duration_since(now));
                let paused = state
                    .paused_until
                    .map_or(Duration::ZERO, |until| until.saturating_duration_since(now));
                spaced.max(paused)
            };
            if wait.is_zero() {
                break;
            }
            tokio::time::sleep(wait).await;
        }
        let mut state = self.state.lock().unwrap();
        match lane {
            Lane::Read => state.last_read = Some(Instant::now()),
            Lane::Command => state.last_command = Some(Instant::now()),
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;

    fn queue() -> Arc<RequestQueue> {
        Arc::new(RequestQueue::with_random(|| 0.0))
    }

    type Starts = Arc<Mutex<Vec<u64>>>;

    fn elapsed(origin: Instant) -> u64 {
        origin.elapsed().as_millis() as u64
    }

    #[tokio::test(start_paused = true)]
    async fn starts_four_commands_120_ms_apart_and_caps_in_flight_work_at_four() {
        let (queue, origin, starts) = (queue(), Instant::now(), Starts::default());
        let mut releases = Vec::new();
        let mut tasks = Vec::new();
        for id in 1..=5 {
            let (release, gate) = oneshot::channel::<()>();
            releases.push(release);
            let (queue, starts) = (queue.clone(), starts.clone());
            tasks.push(tokio::spawn(async move {
                queue
                    .run(Lane::Command, Some(&id.to_string()), || async {
                        starts.lock().unwrap().push(elapsed(origin));
                        let _ = gate.await;
                        Ok(())
                    })
                    .await
            }));
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert_eq!(*starts.lock().unwrap(), [0, 120, 240, 360]);
        let mut releases = releases.into_iter();
        releases.next().unwrap().send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(1000)).await;
        // The fifth starts as soon as a slot frees: the spacing from the fourth start is long past.
        assert_eq!(starts.lock().unwrap().len(), 5);
        assert_eq!(starts.lock().unwrap()[4], 1000);
        releases.for_each(|release| release.send(()).unwrap());
        for task in tasks {
            task.await.unwrap().unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_fifth_command_released_early_still_keeps_the_spacing() {
        let (queue, origin, starts) = (queue(), Instant::now(), Starts::default());
        let mut tasks = Vec::new();
        for id in 1..=5 {
            let (queue, starts) = (queue.clone(), starts.clone());
            tasks.push(tokio::spawn(async move {
                queue
                    .run(Lane::Command, Some(&id.to_string()), || async {
                        starts.lock().unwrap().push(elapsed(origin));
                        // Work that ends at once: the slot is free before the next start is due.
                        Ok(())
                    })
                    .await
            }));
            tokio::task::yield_now().await;
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        assert_eq!(*starts.lock().unwrap(), [0, 120, 240, 360, 480]);
    }

    #[tokio::test(start_paused = true)]
    async fn commands_for_one_device_are_serial_and_a_rate_limit_pauses_both_lanes() {
        let (queue, origin, starts) = (queue(), Instant::now(), Starts::default());
        let (release, gate) = oneshot::channel::<()>();
        let first = {
            let (queue, starts) = (queue.clone(), starts.clone());
            tokio::spawn(async move {
                queue
                    .run(Lane::Command, Some("one"), || async {
                        starts.lock().unwrap().push(elapsed(origin));
                        let _ = gate.await;
                        Ok(())
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;
        let second = {
            let (queue, starts) = (queue.clone(), starts.clone());
            tokio::spawn(async move {
                queue
                    .run(Lane::Command, Some("one"), || async {
                        starts.lock().unwrap().push(elapsed(origin));
                        Err::<(), _>(CloudError::RateLimited)
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*starts.lock().unwrap(), [0]);
        release.send(()).unwrap();
        first.await.unwrap().unwrap();
        assert_eq!(second.await.unwrap(), Err(CloudError::RateLimited));
        assert_eq!(*starts.lock().unwrap(), [0, 120]);
        assert!(queue.cooling_down());

        let note = |starts: Starts| {
            move || async move {
                starts.lock().unwrap().push(elapsed(origin));
                Ok(())
            }
        };
        queue.run(Lane::Read, None, note(starts.clone())).await.unwrap();
        queue
            .run(Lane::Command, Some("two"), note(starts.clone()))
            .await
            .unwrap();
        assert_eq!(*starts.lock().unwrap(), [0, 120, 2120, 2120]);
    }

    #[tokio::test(start_paused = true)]
    async fn reads_are_two_per_second_and_the_pause_doubles_on_each_rate_limit() {
        let (queue, origin, starts) = (queue(), Instant::now(), Starts::default());
        let ok = |starts: Starts| {
            move || async move {
                starts.lock().unwrap().push(elapsed(origin));
                Ok(true)
            }
        };
        let limited = |starts: Starts| {
            move || async move {
                starts.lock().unwrap().push(elapsed(origin));
                Err::<bool, _>(CloudError::RateLimited)
            }
        };
        let (a, b) = tokio::join!(
            queue.run(Lane::Read, None, ok(starts.clone())),
            queue.run(Lane::Read, None, ok(starts.clone()))
        );
        assert!(a.unwrap() && b.unwrap());
        assert_eq!(*starts.lock().unwrap(), [0, 500]);
        assert!(queue.run(Lane::Read, None, limited(starts.clone())).await.is_err());
        assert!(queue.cooling_down());
        assert!(queue.run(Lane::Read, None, limited(starts.clone())).await.is_err());
        queue.run(Lane::Read, None, ok(starts.clone())).await.unwrap();
        assert_eq!(*starts.lock().unwrap(), [0, 500, 1000, 3000, 7000]);
        assert!(!queue.cooling_down());
    }

    #[tokio::test(start_paused = true)]
    async fn an_ordinary_error_neither_pauses_nor_resets_the_backoff() {
        let queue = queue();
        let failed = queue
            .run(Lane::Read, None, || async { Err::<(), _>(CloudError::message("boom")) })
            .await;
        assert_eq!(failed, Err(CloudError::message("boom")));
        assert!(!queue.cooling_down());
    }

    #[tokio::test(start_paused = true)]
    async fn the_pause_never_exceeds_one_minute() {
        let queue = queue();
        for _ in 0..8 {
            let _ = queue
                .run(Lane::Read, None, || async { Err::<(), _>(CloudError::RateLimited) })
                .await;
        }
        let before = Instant::now();
        queue.run(Lane::Read, None, || async { Ok(()) }).await.unwrap();
        assert_eq!(before.elapsed(), Duration::from_secs(60));
    }
}
