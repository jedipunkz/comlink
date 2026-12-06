//! Connect timeouts that do not count time spent waiting for the user
//! (#66): a host key question may take longer to answer than the network
//! steps around it are allowed to take.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::{Instant, sleep};

/// How often a timeout that ran out during a question checks again.
const RECHECK: Duration = Duration::from_millis(200);

/// Records time spent waiting for the user. Cheap to clone; clones share
/// the record.
#[derive(Clone, Default)]
pub struct UserWait(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    /// Questions open now.
    open: u32,
    /// Since when at least one question is open.
    since: Option<Instant>,
    /// Time of questions already answered.
    done: Duration,
}

/// Open question; ends when dropped.
pub struct Asking(UserWait);

impl UserWait {
    /// Mark the start of a question; the returned guard marks its end.
    pub fn begin(&self) -> Asking {
        let mut s = self.0.lock().unwrap();
        if s.open == 0 {
            s.since = Some(Instant::now());
        }
        s.open += 1;
        Asking(self.clone())
    }

    /// Time spent waiting so far, and whether a question is open now.
    fn waited(&self) -> (Duration, bool) {
        let s = self.0.lock().unwrap();
        let ongoing = s.since.map_or(Duration::ZERO, |t| t.elapsed());
        (s.done + ongoing, s.open > 0)
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        let mut s = (self.0).0.lock().unwrap();
        s.open -= 1;
        if s.open == 0
            && let Some(t) = s.since.take()
        {
            s.done += t.elapsed();
        }
    }
}

/// [`timeout_excluding`] ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimedOut;

/// Run `fut` with a time limit of `limit`, not counting time recorded in
/// `wait`.
pub async fn timeout_excluding<F: Future>(
    limit: Duration,
    wait: &UserWait,
    fut: F,
) -> Result<F::Output, TimedOut> {
    let start = Instant::now();
    tokio::pin!(fut);
    loop {
        let (waited, asking) = wait.waited();
        let used = start.elapsed().saturating_sub(waited);
        let next = if asking {
            RECHECK
        } else if used >= limit {
            return Err(TimedOut);
        } else {
            limit - used
        };
        tokio::select! {
            out = &mut fut => return Ok(out),
            _ = sleep(next) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn time_spent_asking_is_not_counted() {
        let wait = UserWait::default();
        let w = wait.clone();
        let fut = async move {
            sleep(Duration::from_secs(4)).await;
            {
                let _q = w.begin();
                sleep(Duration::from_secs(60)).await;
            }
            sleep(Duration::from_secs(4)).await;
            "done"
        };
        assert_eq!(
            timeout_excluding(Duration::from_secs(10), &wait, fut).await,
            Ok("done")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn network_time_still_times_out() {
        let wait = UserWait::default();
        let w = wait.clone();
        let fut = async move {
            {
                let _q = w.begin();
                sleep(Duration::from_secs(30)).await;
            }
            sleep(Duration::from_secs(11)).await;
        };
        let start = Instant::now();
        assert_eq!(
            timeout_excluding(Duration::from_secs(10), &wait, fut).await,
            Err(TimedOut)
        );
        let took = start.elapsed();
        assert!(
            took >= Duration::from_secs(40) && took < Duration::from_secs(41),
            "{took:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn plain_timeout_without_questions() {
        let wait = UserWait::default();
        let r = timeout_excluding(
            Duration::from_secs(10),
            &wait,
            sleep(Duration::from_secs(11)),
        )
        .await;
        assert_eq!(r, Err(TimedOut));
    }
}
