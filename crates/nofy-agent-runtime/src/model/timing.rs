//! Exclusive client-side durations for one governed attempt, including an interrupted wait.
use serde::Serialize;
use std::{
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy)]
pub enum Phase {
    Local,
    Connect,
    Headers,
    FirstBody,
    Stream,
}

struct Clock {
    since: Instant,
    phase: Phase,
    connectors: usize,
    elapsed: [Duration; 5],
    requests: u32,
    reported: u32,
    inference: Duration,
}
impl Clock {
    fn advance(&mut self) {
        let now = Instant::now();
        let phase = if matches!(self.phase, Phase::Headers) && self.connectors > 0 {
            Phase::Connect
        } else {
            self.phase
        };
        let [local, connect, headers, first_body, stream] = &mut self.elapsed;
        let counter = match phase {
            Phase::Local => local,
            Phase::Connect => connect,
            Phase::Headers => headers,
            Phase::FirstBody => first_body,
            Phase::Stream => stream,
        };
        *counter += now - self.since;
        self.since = now;
    }
}

pub struct AttemptTiming {
    started_unix_us: u64,
    clock: Mutex<Clock>,
}
impl Default for AttemptTiming {
    fn default() -> Self {
        Self {
            started_unix_us: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros() as u64,
            clock: Mutex::new(Clock {
                since: Instant::now(),
                phase: Phase::Local,
                connectors: 0,
                elapsed: [Duration::ZERO; 5],
                requests: 0,
                reported: 0,
                inference: Duration::ZERO,
            }),
        }
    }
}

#[derive(Serialize)]
pub struct AttemptDurations {
    started_unix_us: u64,
    requests: u32,
    local_us: u64,
    connect_us: u64,
    headers_wait_us: u64,
    first_body_wait_us: u64,
    stream_wait_us: u64,
    provider_inference_us: Option<u64>,
}
impl AttemptTiming {
    pub fn phase(&self, phase: Phase) {
        let Ok(mut c) = self.clock.lock() else { return };
        c.advance();
        if matches!(phase, Phase::Headers) {
            c.requests += 1;
        }
        c.phase = phase;
    }
    pub fn connector(&self, entered: bool) {
        let Ok(mut c) = self.clock.lock() else { return };
        c.advance();
        if entered {
            c.connectors += 1;
        } else {
            c.connectors = c.connectors.saturating_sub(1);
        }
    }
    pub fn provider_inference(&self, duration: Duration) {
        let Ok(mut c) = self.clock.lock() else { return };
        c.reported += 1;
        c.inference += duration;
    }
    pub(crate) fn snapshot(&self) -> Option<AttemptDurations> {
        let mut c = self.clock.lock().ok()?;
        c.advance();
        let [
            local_us,
            connect_us,
            headers_wait_us,
            first_body_wait_us,
            stream_wait_us,
        ] = c.elapsed.map(|d| d.as_micros() as u64);
        Some(AttemptDurations {
            started_unix_us: self.started_unix_us,
            requests: c.requests,
            local_us,
            connect_us,
            headers_wait_us,
            first_body_wait_us,
            stream_wait_us,
            provider_inference_us: (c.requests > 0 && c.requests == c.reported)
                .then(|| c.inference.as_micros() as u64),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_accounts_for_an_in_progress_wait_and_excludes_nested_connect_time() {
        let attempt = AttemptTiming::default();
        let advance = || {
            attempt.clock.lock().unwrap().since -= Duration::from_millis(20);
        };
        attempt.phase(Phase::Headers);
        advance();
        attempt.connector(true);
        advance();
        attempt.connector(false);
        attempt.phase(Phase::FirstBody);
        advance();
        attempt.phase(Phase::Stream);
        advance();
        let sample = attempt.snapshot().unwrap();
        assert_eq!(sample.requests, 1);
        for interval in [
            sample.connect_us,
            sample.headers_wait_us,
            sample.first_body_wait_us,
            sample.stream_wait_us,
        ] {
            assert!(interval >= 20_000);
        }
        assert!(sample.provider_inference_us.is_none());
        attempt.provider_inference(Duration::from_millis(7));
        assert_eq!(
            attempt.snapshot().unwrap().provider_inference_us,
            Some(7000)
        );
        attempt.phase(Phase::Headers);
        assert!(attempt.snapshot().unwrap().provider_inference_us.is_none());
    }
}
