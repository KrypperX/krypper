//! Width-aware presentation of already validated capture state.

use super::EventCapture;
use krypper::streaming::TaskInvocationOutcome;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use krypper::task_lifecycle::TaskState;

/// Text for the same read-only state at normal and narrow terminal widths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EventStatus {
    full: &'static str,
    compact: &'static str,
    narrow_marker: &'static str,
    token_report: Option<TokenReport>,
    compact_usage_label: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TokenReport {
    pub(super) input: Option<u64>,
    pub(super) output: Option<u64>,
    pub(super) total: Option<u64>,
}

impl EventStatus {
    pub(crate) const fn new(full: &'static str, compact: &'static str) -> Self {
        Self {
            full,
            compact,
            narrow_marker: "",
            token_report: None,
            compact_usage_label: false,
        }
    }

    const fn incomplete_capture() -> Self {
        Self {
            narrow_marker: "!",
            ..Self::new("Incomplete capture: no outcome recorded", "Incomplete")
        }
    }

    pub(crate) fn label(self, width: u16) -> &'static str {
        let width = usize::from(width);
        if self.full.len() <= width {
            self.full
        } else if self.compact.len() <= width {
            self.compact
        } else if self.narrow_marker.len() <= width {
            self.narrow_marker
        } else {
            ""
        }
    }

    pub(crate) fn label_and_usage(self, width: u16) -> (&'static str, Option<String>) {
        let label = self.label(width);
        let preferred = (label == self.full || (self.compact_usage_label && label == self.compact))
            .then(|| self.usage_suffix(label, width))
            .flatten()
            .map(|suffix| (label, Some(suffix)));
        // Keep the status meaningful even when a shorter label makes room
        // for counts; do not replace the outcome or the narrow marker.
        preferred
            .or_else(|| {
                (self.compact_usage_label && label == self.full && self.compact != label)
                    .then(|| self.usage_suffix(self.compact, width))
                    .flatten()
                    .map(|suffix| (self.compact, Some(suffix)))
            })
            .unwrap_or((label, None))
    }

    fn usage_suffix(self, label: &str, width: u16) -> Option<String> {
        let usage = self.token_report?;
        if label.is_empty() || label.len() > usize::from(width) {
            return None;
        }
        for (prefix, labels) in [
            (" | Last token report:", [" in ", " out ", " total "]),
            (" | Last", [" I:", " O:", " T:"]),
        ] {
            let mut suffix = String::from(prefix);
            for (label, value) in labels
                .into_iter()
                .zip([usage.input, usage.output, usage.total])
            {
                if let Some(value) = value {
                    use std::fmt::Write as _;
                    let _ = write!(suffix, "{label}{value}");
                }
            }
            if label.len() + suffix.len() <= usize::from(width) {
                return Some(suffix);
            }
        }
        None
    }
}

impl EventCapture {
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    pub(crate) fn live_status(&self, ended: bool) -> EventStatus {
        let mut status = match self.outcome {
            Some(TaskInvocationOutcome::Paused) => EventStatus::new("Outcome: paused", "Paused"),
            Some(TaskInvocationOutcome::Succeeded) => {
                EventStatus::new("Outcome: succeeded", "Succeeded")
            }
            Some(TaskInvocationOutcome::Failed) => EventStatus::new("Outcome: failed", "Failed"),
            Some(TaskInvocationOutcome::Cancelled) => {
                EventStatus::new("Outcome: cancelled", "Cancelled")
            }
            None if ended => EventStatus::new("Stream ended; outcome unknown", "Unknown"),
            None => match self.reported_task_state {
                // A lifecycle state does not tell us how this invocation ended.
                Some(TaskState::Succeeded | TaskState::Failed | TaskState::Cancelled) => {
                    EventStatus::new("Awaiting task outcome", "Awaiting")
                }
                Some(TaskState::Running) => self
                    .last_activity
                    .unwrap_or(EventStatus::new("Task running", "Running")),
                _ => self
                    .last_activity
                    .unwrap_or(EventStatus::new("Waiting for task activity", "Waiting")),
            },
        };
        if !ended || self.outcome.is_some() {
            status.token_report = self.token_report;
            status.compact_usage_label = true;
        }
        status
    }

    pub(crate) fn recorded_status(&self) -> EventStatus {
        if self.recovered_incomplete_tail {
            return EventStatus::incomplete_capture();
        }
        let mut status = match self.outcome {
            Some(TaskInvocationOutcome::Paused) => {
                EventStatus::new("Recorded outcome: paused", "Paused")
            }
            Some(TaskInvocationOutcome::Succeeded) => {
                EventStatus::new("Recorded outcome: succeeded", "Succeeded")
            }
            Some(TaskInvocationOutcome::Failed) => {
                EventStatus::new("Recorded outcome: failed", "Failed")
            }
            Some(TaskInvocationOutcome::Cancelled) => {
                EventStatus::new("Recorded outcome: cancelled", "Cancelled")
            }
            None => EventStatus::new("No outcome recorded", "Unknown"),
        };
        status.token_report = self.token_report;
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_token_report_is_exact_and_either_fits_in_full_or_disappears() {
        let mut status = EventStatus::new("Task running", "Running");
        status.token_report = Some(TokenReport {
            input: Some(18),
            output: Some(0),
            total: Some(18),
        });
        assert_eq!(
            status.label_and_usage(33).1.as_deref(),
            Some(" | Last I:18 O:0 T:18")
        );
        assert_eq!(status.label_and_usage(32), ("Task running", None));
        status.compact_usage_label = true;
        assert_eq!(
            status.label_and_usage(32),
            ("Running", Some(" | Last I:18 O:0 T:18".into()))
        );
        assert_eq!(status.label_and_usage(16), ("Task running", None));
        assert_eq!(status.label(9), "Running");
        assert_eq!(status.label_and_usage(9).1, None);
        status.token_report = Some(TokenReport {
            input: None,
            output: Some(0),
            total: Some(u64::MAX),
        });
        assert_eq!(
            status.label_and_usage(47).1.as_deref(),
            Some(" | Last O:0 T:18446744073709551615")
        );
        assert_eq!(
            status.label_and_usage(45),
            ("Running", Some(" | Last O:0 T:18446744073709551615".into()))
        );
        assert_eq!(status.label_and_usage(30), ("Task running", None));
    }
}
