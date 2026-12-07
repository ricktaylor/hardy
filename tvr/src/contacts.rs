use std::{sync::Arc, time::Duration};

use hardy_bpa::routing::{RouteAction, RoutingAgent, RoutingSink};
use hardy_bpv7::eid::NodeId;
use thiserror::Error;
use time::OffsetDateTime;
use tracing::{debug, info};

use crate::{cron::CronExpr, scheduler::SchedulerHandle};

// A scheduled contact — the canonical internal representation used by
// both the file parser and gRPC session service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    // EID pattern that this contact matches against (e.g. `ipn:2.*.*`).
    pub pattern: hardy_eid_patterns::EidPattern,
    // Routing action to take for matching bundles (`via` or `drop`).
    pub action: RouteAction,
    // Optional priority override; if `None`, the agent's default priority is used.
    pub priority: Option<u32>,
    // When this contact is active.
    pub schedule: Schedule,
    // Optional link bandwidth in bits per second.
    pub bandwidth_bps: Option<u64>,
    // Optional one-way link delay in microseconds.
    pub delay_us: Option<u32>,
}

// Time window for a contact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Schedule {
    // Always active (like a static route).
    Permanent,

    // Active during a single time window.
    OneShot {
        start: Option<OffsetDateTime>,
        end: Option<OffsetDateTime>,
    },

    // Recurring via cron expression.
    Recurring {
        cron: CronExpr,
        duration: Duration,
        until: Option<OffsetDateTime>,
    },
}

/// The schedule fields a contact gives, before they are checked against each
/// other.
#[derive(Debug, Default)]
pub struct ScheduleFields {
    pub start: Option<OffsetDateTime>,
    pub end: Option<OffsetDateTime>,
    pub cron: Option<CronExpr>,
    pub duration: Option<Duration>,
    pub until: Option<OffsetDateTime>,
}

/// The reason a contact's schedule fields do not form a schedule.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ScheduleError {
    /// The fields mix a one-shot window with a recurrence.
    #[error("cannot mix one-shot (start/end) and recurring (cron/duration) fields")]
    MixedOneShotAndRecurring,

    /// A cron is given without a duration.
    #[error("'cron' requires a 'duration' field")]
    CronWithoutDuration,

    /// A duration is given without a cron.
    #[error("'duration' requires a 'cron' field")]
    DurationWithoutCron,

    /// An until is given without a cron.
    #[error("'until' requires a 'cron' field")]
    UntilWithoutCron,

    /// The end is not after the start.
    #[error("'end' must be after 'start'")]
    EndBeforeStart,
}

impl TryFrom<ScheduleFields> for Schedule {
    type Error = ScheduleError;

    fn try_from(fields: ScheduleFields) -> Result<Self, ScheduleError> {
        let ScheduleFields {
            start,
            end,
            cron,
            duration,
            until,
        } = fields;
        match (start, end, cron, duration, until) {
            (None, None, None, None, None) => Ok(Self::Permanent),
            (None, None, Some(cron), Some(duration), until) => Ok(Self::Recurring {
                cron,
                duration,
                until,
            }),
            (None, None, Some(_), None, _) => Err(ScheduleError::CronWithoutDuration),
            (None, None, None, Some(_), _) => Err(ScheduleError::DurationWithoutCron),
            // Before the catch-all, so `start` or `end` with `until` names
            // the rule it breaks rather than a mix the user never wrote.
            (_, _, None, None, Some(_)) => Err(ScheduleError::UntilWithoutCron),
            (Some(start), Some(end), None, None, None) if end <= start => {
                Err(ScheduleError::EndBeforeStart)
            }
            (start, end, None, None, None) => Ok(Self::OneShot { start, end }),
            _ => Err(ScheduleError::MixedOneShotAndRecurring),
        }
    }
}

// The TVR routing agent. Manages the RIB and projects active contacts
// into the BPA's FIB via the RoutingSink.
pub struct TvrAgent {
    default_priority: u32,
    scheduler: SchedulerHandle,
    sink: hardy_async::sync::spin::Once<Arc<dyn RoutingSink>>,
}

impl TvrAgent {
    // Create a new TVR agent with the given default contact priority
    // and a handle to the scheduler.
    pub fn new(default_priority: u32, scheduler: SchedulerHandle) -> Self {
        Self {
            default_priority,
            scheduler,
            sink: hardy_async::sync::spin::Once::new(),
        }
    }

    // Returns the default priority used for contacts without an explicit priority.
    pub fn default_priority(&self) -> u32 {
        self.default_priority
    }

    // Returns a reference to the scheduler handle for submitting contact operations.
    pub fn scheduler(&self) -> &SchedulerHandle {
        &self.scheduler
    }

    // Get the stored sink (available after registration).
    pub fn sink(&self) -> Option<Arc<dyn RoutingSink>> {
        self.sink.get().cloned()
    }

    // Explicitly unregister from the BPA.
    pub async fn unregister(&self) {
        if let Some(sink) = self.sink.get() {
            sink.unregister().await;
        }
    }
}

#[hardy_bpa::async_trait]
impl RoutingAgent for TvrAgent {
    async fn on_register(&self, sink: Box<dyn RoutingSink>, node_ids: &[NodeId]) {
        info!(
            "TVR agent registered, node IDs: {:?}",
            node_ids.iter().map(|n| n.to_string()).collect::<Vec<_>>()
        );
        let sink: Arc<dyn RoutingSink> = sink.into();
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {
        debug!("TVR agent unregistered");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> Option<OffsetDateTime> {
        Some(OffsetDateTime::from_unix_timestamp(seconds).unwrap())
    }

    fn cron() -> Option<CronExpr> {
        Some(CronExpr::parse("0 8 * * *").unwrap())
    }

    const HOUR: Option<Duration> = Some(Duration::from_secs(3600));

    #[test]
    fn schedule_rules() {
        assert_eq!(
            Schedule::try_from(ScheduleFields::default()),
            Ok(Schedule::Permanent)
        );
        assert_eq!(
            Schedule::try_from(ScheduleFields {
                cron: cron(),
                ..Default::default()
            }),
            Err(ScheduleError::CronWithoutDuration)
        );
        assert_eq!(
            Schedule::try_from(ScheduleFields {
                duration: HOUR,
                ..Default::default()
            }),
            Err(ScheduleError::DurationWithoutCron)
        );
        assert_eq!(
            Schedule::try_from(ScheduleFields {
                until: at(2000),
                ..Default::default()
            }),
            Err(ScheduleError::UntilWithoutCron)
        );
        assert_eq!(
            Schedule::try_from(ScheduleFields {
                start: at(1000),
                until: at(2000),
                ..Default::default()
            }),
            Err(ScheduleError::UntilWithoutCron)
        );
        assert_eq!(
            Schedule::try_from(ScheduleFields {
                end: at(1000),
                until: at(2000),
                ..Default::default()
            }),
            Err(ScheduleError::UntilWithoutCron)
        );
        assert_eq!(
            Schedule::try_from(ScheduleFields {
                start: at(2000),
                end: at(1000),
                ..Default::default()
            }),
            Err(ScheduleError::EndBeforeStart)
        );
        assert_eq!(
            Schedule::try_from(ScheduleFields {
                start: at(1000),
                cron: cron(),
                duration: HOUR,
                ..Default::default()
            }),
            Err(ScheduleError::MixedOneShotAndRecurring)
        );
    }

    #[test]
    fn schedules_that_keep_the_rules() {
        assert_eq!(
            Schedule::try_from(ScheduleFields {
                start: at(1000),
                end: at(2000),
                ..Default::default()
            }),
            Ok(Schedule::OneShot {
                start: at(1000),
                end: at(2000)
            })
        );
        assert!(matches!(
            Schedule::try_from(ScheduleFields {
                cron: cron(),
                duration: HOUR,
                ..Default::default()
            }),
            Ok(Schedule::Recurring { until: None, .. })
        ));
    }
}
