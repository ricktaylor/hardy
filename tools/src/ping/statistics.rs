use std::{
    collections::HashSet,
    fmt::{self, Display, Formatter},
    time::Duration,
};

use hardy_bpa::services::StatusNotify;

// Statistics for ping session, following IP ping conventions.
#[derive(Default, Clone)]
pub struct Statistics {
    pub sent: u32,
    pub received: u32,
    pub corrupted: u32,
    pub min_rtt: Option<Duration>,
    pub max_rtt: Option<Duration>,
    pub reported: ReportedPings,
    sum_rtt_us: u128,         // Microseconds for precision
    sum_rtt_squared_us: u128, // For stddev calculation
}

impl Statistics {
    pub fn record_rtt(&mut self, rtt: Duration) {
        self.received += 1;
        let rtt_us = rtt.as_micros();
        self.sum_rtt_us += rtt_us;
        self.sum_rtt_squared_us += rtt_us * rtt_us;
        self.min_rtt = Some(self.min_rtt.map_or(rtt, |min| min.min(rtt)));
        self.max_rtt = Some(self.max_rtt.map_or(rtt, |max| max.max(rtt)));
    }

    pub fn avg_rtt(&self) -> Option<Duration> {
        if self.received > 0 {
            Some(Duration::from_micros(
                (self.sum_rtt_us / self.received as u128) as u64,
            ))
        } else {
            None
        }
    }

    pub fn stddev_rtt(&self) -> Option<Duration> {
        if self.received > 1 {
            let n = self.received as u128;
            let mean = self.sum_rtt_us / n;
            let variance = (self.sum_rtt_squared_us / n).saturating_sub(mean * mean);
            let stddev_us = (variance as f64).sqrt() as u64;
            Some(Duration::from_micros(stddev_us))
        } else {
            None
        }
    }

    pub fn loss_percent(&self) -> f64 {
        if self.sent > 0 {
            ((self.sent - self.received) as f64 / self.sent as f64) * 100.0
        } else {
            0.0
        }
    }
}

// The sequence numbers of the pings that a remote node reported, per status
// assertion (RFC 9171 §6.1.1). A ping counts once per assertion however many
// reports repeat it, so a delivered count equal to the pings sent means the
// destination reported the delivery of every ping.
#[derive(Default, Clone)]
pub struct ReportedPings {
    received: HashSet<u32>,
    forwarded: HashSet<u32>,
    delivered: HashSet<u32>,
    deleted: HashSet<u32>,
}

impl ReportedPings {
    pub fn record(&mut self, kind: StatusNotify, seqno: u32) {
        let seqnos = match kind {
            StatusNotify::Received => &mut self.received,
            StatusNotify::Forwarded => &mut self.forwarded,
            StatusNotify::Delivered => &mut self.delivered,
            StatusNotify::Deleted => &mut self.deleted,
        };
        seqnos.insert(seqno);
    }

    pub fn is_delivered(&self, seqno: u32) -> bool {
        self.delivered.contains(&seqno)
    }
}

impl Display for ReportedPings {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "pings reported by remote nodes: {} received, {} forwarded, {} delivered, {} deleted",
            self.received.len(),
            self.forwarded.len(),
            self.delivered.len(),
            self.deleted.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // min/max/avg/stddev over a known sample set, recorded out of order to
    // catch a swapped min/max fold.
    #[test]
    fn test_statistics_math() {
        let mut stats = Statistics::default();
        stats.record_rtt(Duration::from_millis(4));
        stats.record_rtt(Duration::from_millis(2));
        stats.record_rtt(Duration::from_millis(6));

        assert_eq!(stats.received, 3);
        assert_eq!(stats.min_rtt, Some(Duration::from_millis(2)));
        assert_eq!(stats.max_rtt, Some(Duration::from_millis(6)));
        assert_eq!(stats.avg_rtt(), Some(Duration::from_millis(4)));
        // Population stddev of {2ms, 4ms, 6ms} is 1632.99us; the integer
        // arithmetic truncates to 1632us.
        assert_eq!(stats.stddev_rtt(), Some(Duration::from_micros(1632)));
    }

    #[test]
    fn test_statistics_identical_samples() {
        let mut stats = Statistics::default();
        for _ in 0..3 {
            stats.record_rtt(Duration::from_millis(5));
        }

        assert_eq!(stats.min_rtt, Some(Duration::from_millis(5)));
        assert_eq!(stats.max_rtt, Some(Duration::from_millis(5)));
        assert_eq!(stats.avg_rtt(), Some(Duration::from_millis(5)));
        assert_eq!(stats.stddev_rtt(), Some(Duration::ZERO));
    }

    #[test]
    fn test_statistics_single_sample() {
        let mut stats = Statistics::default();
        stats.record_rtt(Duration::from_millis(2));

        assert_eq!(stats.avg_rtt(), Some(Duration::from_millis(2)));
        assert_eq!(stats.stddev_rtt(), None);
    }

    #[test]
    fn test_statistics_empty() {
        let stats = Statistics::default();

        assert_eq!(stats.avg_rtt(), None);
        assert_eq!(stats.stddev_rtt(), None);
        assert_eq!(stats.min_rtt, None);
        assert_eq!(stats.max_rtt, None);
        assert_eq!(stats.loss_percent(), 0.0);
    }

    #[test]
    fn test_loss_percent() {
        let mut stats = Statistics {
            sent: 4,
            ..Default::default()
        };
        for _ in 0..3 {
            stats.record_rtt(Duration::from_millis(1));
        }
        assert_eq!(stats.loss_percent(), 25.0);

        stats.record_rtt(Duration::from_millis(1));
        assert_eq!(stats.loss_percent(), 0.0);
    }

    // Each assertion lands in its own count, and a repeated report of the same
    // ping and assertion counts once.
    #[test]
    fn reported_pings_count_each_ping_once_per_assertion() {
        let mut reported = ReportedPings::default();
        reported.record(StatusNotify::Delivered, 1);
        reported.record(StatusNotify::Delivered, 1);
        reported.record(StatusNotify::Delivered, 2);
        reported.record(StatusNotify::Received, 1);
        reported.record(StatusNotify::Received, 2);
        reported.record(StatusNotify::Received, 3);
        reported.record(StatusNotify::Forwarded, 4);
        reported.record(StatusNotify::Deleted, 5);

        assert_eq!(
            reported.to_string(),
            "pings reported by remote nodes: 3 received, 1 forwarded, 2 delivered, 1 deleted"
        );
    }
}
