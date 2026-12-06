//! Text shared by the TUI and `--dump`.

use jiff::{
    SignedDuration, Timestamp, Unit,
    fmt::friendly::{Designator, Spacing, SpanPrinter},
};

use crate::api::{Attribute, Build, Effect, Outcome, Status};

/// The glyphs `nbo` prints, which counts a cancellation as a failure too.
pub fn glyph(status: &Status) -> &'static str {
    use Outcome::*;

    match status.outcome() {
        Failed | Cancelled => "✗",
        Running => "⏵",
        Queued => "·",
        Succeeded => "✓",
    }
}

/// Format a non-negative duration in at most two units, e.g. `3m12s`, `2h5m` or `3d2h`.
pub fn format_duration(elapsed: SignedDuration) -> String {
    let elapsed = elapsed.max(SignedDuration::ZERO);
    let smallest = match elapsed.as_secs() {
        ..3600 => Unit::Second,
        3600..86400 => Unit::Minute,
        _ => Unit::Hour,
    };
    let span = jiff::Span::try_from(elapsed)
        .and_then(|span| {
            span.round(
                jiff::SpanRound::new()
                    .largest(Unit::Day)
                    .smallest(smallest)
                    .mode(jiff::RoundMode::Trunc)
                    .days_are_24_hours(),
            )
        })
        .unwrap_or_default();
    SpanPrinter::new()
        .designator(Designator::Compact)
        .spacing(Spacing::None)
        .span_to_string(&span)
}

/// Elapsed time in at most two units, e.g. `3m12s`, `2h5m` or `3d2h`.
pub fn age(since: Timestamp, now: Timestamp) -> String {
    format_duration(since.duration_until(now))
}

/// Duration of an item that started at `started` and finished at `finished` (or is still running at `now`).
pub fn duration_between(
    started: Option<Timestamp>,
    finished: Option<Timestamp>,
    now: Timestamp,
) -> Option<String> {
    started.map(|s| age(s, finished.unwrap_or(now)))
}

pub fn short_sha(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

/// Attribute counts for the builds list's progress column.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    pub total: usize,
    pub done: usize,
    pub failed: usize,
}

impl Progress {
    pub fn of(attributes: &[Attribute]) -> Self {
        Self {
            total: attributes.len(),
            done: attributes.iter().filter(|a| !a.status.is_active()).count(),
            failed: attributes.iter().filter(|a| a.status.is_failure()).count(),
        }
    }
}

impl std::fmt::Display for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.done, self.total)?;
        if self.failed > 0 {
            write!(f, " ✗{}", self.failed)?;
        }
        Ok(())
    }
}

/// Effect counts for the builds list: effects keep running after the build is done.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EffectSummary {
    pub total: usize,
    pub running: usize,
    pub queued: usize,
    pub failed: usize,
}

impl EffectSummary {
    pub fn of(effects: &[Effect]) -> Self {
        let count = |outcome: Outcome| {
            effects
                .iter()
                .filter(|e| e.status.outcome() == outcome)
                .count()
        };

        Self {
            total: effects.len(),
            running: count(Outcome::Running),
            queued: count(Outcome::Queued),
            failed: effects.iter().filter(|e| e.status.is_failure()).count(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.running + self.queued > 0
    }
}

/// `⏵2 ·3 ✗1` while effects run or failed, `✓5` once all succeeded.
impl std::fmt::Display for EffectSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            total,
            running,
            queued,
            failed,
        } = *self;
        let parts: Vec<String> = [("⏵", running), ("·", queued), ("✗", failed)]
            .into_iter()
            .filter(|&(_, n)| n > 0)
            .map(|(glyph, n)| format!("{glyph}{n}"))
            .collect();

        match (parts.is_empty(), total) {
            (_, 0) => Ok(()),
            (true, total) => write!(f, "✓{total}"),
            (false, _) => f.write_str(&parts.join(" ")),
        }
    }
}

/// Wall-clock boundaries for a build's overall run and its eval, build and effects phases.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuildTiming {
    pub started_at: Option<Timestamp>,
    pub finished_at: Option<Timestamp>,
    pub is_active: bool,
    pub eval_ms: Option<u64>,
    pub eval_active: bool,
    pub build_start: Option<Timestamp>,
    pub build_end: Option<Timestamp>,
    pub build_active: bool,
    pub effects_start: Option<Timestamp>,
    pub effects_end: Option<Timestamp>,
    pub effects_active: bool,
}

impl BuildTiming {
    pub fn of(build: &Build, attributes: &[Attribute], effects: &[Effect]) -> Self {
        let attr_start = attributes.iter().filter_map(|a| a.started_at).min();
        let attr_end = attributes.iter().filter_map(|a| a.finished_at).max();
        let attr_active = attributes.iter().any(|a| a.status.is_active());

        let effects_start = effects.iter().filter_map(|e| e.started_at).min();
        let effects_end = effects.iter().filter_map(|e| e.finished_at).max();
        let effects_active = effects.iter().any(|e| e.status.is_active());

        let is_active = build.status.is_active() || effects_active;
        let finished_at = if is_active {
            None
        } else {
            [build.finished_at, attr_end, effects_end]
                .into_iter()
                .flatten()
                .max()
        };

        let eval_active = build.eval_duration_ms.is_none() && build.status == Status::Evaluating;
        let eval_ms = build.eval_duration_ms.or_else(|| {
            let started = build.started_at?;
            let eval_end = if build.status == Status::FailedEval {
                build.finished_at
            } else {
                attr_start
            }?;
            let ms = started
                .duration_until(eval_end)
                .max(SignedDuration::ZERO)
                .as_millis();
            u64::try_from(ms).ok()
        });

        let build_active =
            attr_active || (build.status == Status::Building && attr_start.is_some());
        let build_end = if build_active {
            None
        } else {
            attr_end.or(build.finished_at)
        };

        Self {
            started_at: build.started_at,
            finished_at,
            is_active,
            eval_ms,
            eval_active,
            build_start: attr_start,
            build_end,
            build_active,
            effects_start,
            effects_end: if effects_active { None } else { effects_end },
            effects_active,
        }
    }

    /// End-to-end wall time from build start to the last finished attribute or effect.
    pub fn total(&self, now: Timestamp) -> Option<SignedDuration> {
        let start = self.started_at?;
        let end = if self.is_active {
            now
        } else {
            self.finished_at?
        };
        Some(start.duration_until(end).max(SignedDuration::ZERO))
    }

    pub fn eval(&self, now: Timestamp) -> Option<SignedDuration> {
        if let Some(ms) = self.eval_ms {
            return Some(SignedDuration::from_millis(
                i64::try_from(ms).unwrap_or(i64::MAX),
            ));
        }
        if self.eval_active {
            return self
                .started_at
                .map(|s| s.duration_until(now).max(SignedDuration::ZERO));
        }
        None
    }

    pub fn build_phase(&self, now: Timestamp) -> Option<SignedDuration> {
        let start = self.build_start?;
        let end = if self.build_active {
            now
        } else {
            self.build_end?
        };
        Some(start.duration_until(end).max(SignedDuration::ZERO))
    }

    pub fn effects_phase(&self, now: Timestamp) -> Option<SignedDuration> {
        let start = self.effects_start?;
        let end = if self.effects_active {
            now
        } else {
            self.effects_end?
        };
        Some(start.duration_until(end).max(SignedDuration::ZERO))
    }

    pub fn total_text(&self, now: Timestamp) -> String {
        self.total(now).map(format_duration).unwrap_or_default()
    }

    /// Total duration with per-phase split, e.g. `1m30s (eval 7s · build 41s · effects 23s)`.
    pub fn breakdown(&self, now: Timestamp) -> Option<String> {
        let total = format_duration(self.total(now)?);
        let mut parts = Vec::new();
        if let Some(d) = self.eval(now) {
            parts.push(format!("eval {}", format_duration(d)));
        }
        if let Some(d) = self.build_phase(now) {
            parts.push(format!("build {}", format_duration(d)));
        }
        if let Some(d) = self.effects_phase(now) {
            parts.push(format!("effects {}", format_duration(d)));
        }
        if parts.is_empty() {
            Some(total)
        } else {
            Some(format!("{total} ({})", parts.join(" · ")))
        }
    }
}

/// `queued for eval (pos N) behind owner/repo#N`, as `nbo` says it.
pub fn queue_note(build: &Build) -> Option<String> {
    let queue = build.eval_queue.as_ref()?;
    let position = queue.position.map(|p| format!(" (pos {p})"));
    let behind: Vec<String> = queue
        .blocked_by
        .iter()
        .map(|b| format!("{}/{}#{}", b.owner, b.project_name, b.number))
        .collect();
    let behind = (!behind.is_empty()).then(|| format!(" behind {}", behind.join(", ")));

    Some(format!(
        "queued for eval{}{}",
        position.unwrap_or_default(),
        behind.unwrap_or_default()
    ))
}

/// Attribute progress, or where the build is when it has no attributes (yet).
pub fn progress_text(build: &Build, progress: Option<Progress>) -> String {
    match (&build.status, progress) {
        (Status::Evaluating, _) => "evaluating".to_owned(),
        (Status::Pending, _) if build.eval_queue.is_some() => {
            let position = build.eval_queue.as_ref().and_then(|q| q.position);
            position.map_or("queued".to_owned(), |p| format!("queued #{p}"))
        }
        (_, Some(progress)) if progress.total > 0 => progress.to_string(),
        (status, _) => status.label().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_keeps_two_units() {
        let now: Timestamp = "2026-10-27T12:00:00Z".parse().unwrap();
        let cases = [
            ("2026-10-27T11:59:55Z", "5s"),
            ("2026-10-27T11:56:48Z", "3m12s"),
            ("2026-10-27T09:54:30Z", "2h5m"),
            ("2026-10-24T10:00:00Z", "3d2h"),
            ("2026-10-27T12:00:09Z", "0s"),
        ];
        for (since, expected) in cases {
            assert_eq!(age(since.parse().unwrap(), now), expected, "{since}");
        }
    }

    #[test]
    fn effect_summary_shows_what_is_still_going() {
        let detail: crate::api::BuildDetail =
            serde_json::from_str(include_str!("../tests/fixtures/build_effects.json")).unwrap();
        let summary = EffectSummary::of(&detail.effects);
        assert_eq!(
            summary,
            EffectSummary {
                total: 9,
                running: 1,
                queued: 4,
                failed: 0
            }
        );
        assert!(summary.is_active());
        assert_eq!(summary.to_string(), "⏵1 ·4");

        let done = EffectSummary {
            running: 0,
            queued: 0,
            ..summary
        };
        assert!(!done.is_active());
        assert_eq!(done.to_string(), "✓9");
        assert_eq!(EffectSummary::default().to_string(), "");
    }

    #[test]
    fn queued_builds_say_what_they_wait_for() {
        let queue: Vec<crate::api::QueueEntry> =
            serde_json::from_str(include_str!("../tests/fixtures/queue.json")).unwrap();
        let build = &queue[2].build;
        assert_eq!(
            queue_note(build).as_deref(),
            Some("queued for eval (pos 1) behind example/project#121")
        );
        assert_eq!(progress_text(build, None), "queued #1");
        assert_eq!(queue_note(&queue[0].build), None);
    }

    #[test]
    fn builds_without_attributes_show_their_status() {
        let detail: crate::api::BuildDetail =
            serde_json::from_str(include_str!("../tests/fixtures/build_eval_failed.json")).unwrap();
        let progress = Some(Progress::of(&detail.attributes));
        assert_eq!(progress_text(&detail.build, progress), "failed");
    }

    #[test]
    fn progress_counts_finished_and_failed() {
        let detail: crate::api::BuildDetail =
            serde_json::from_str(include_str!("../tests/fixtures/build_running.json")).unwrap();
        let progress = Progress::of(&detail.attributes);
        assert_eq!(
            progress,
            Progress {
                total: 12,
                done: 6,
                failed: 0
            }
        );
        assert_eq!(progress.to_string(), "6/12");
        let failing = Progress {
            failed: 2,
            ..progress
        };
        assert_eq!(failing.to_string(), "6/12 ✗2");
    }

    #[test]
    fn build_timing_splits_eval_build_and_effects() {
        let mut detail: crate::api::BuildDetail =
            serde_json::from_str(include_str!("../tests/fixtures/build_effects.json")).unwrap();
        // Realistic finished pipeline: eval 7.2s, attrs 08:51:38..08:52:20, effects 08:52:40..08:53:03.
        detail.build.status = Status::Succeeded;
        detail.build.started_at = Some("2026-12-05T08:51:32Z".parse().unwrap());
        detail.build.finished_at = Some("2026-12-05T08:52:20Z".parse().unwrap());
        detail.build.eval_duration_ms = Some(7242);
        detail.attributes = vec![Attribute {
            attr: "checks.x86_64-linux.a".into(),
            status: Status::Succeeded,
            is_cached: false,
            error: None,
            started_at: Some("2026-12-05T08:51:38Z".parse().unwrap()),
            finished_at: Some("2026-12-05T08:52:20Z".parse().unwrap()),
        }];
        detail.effects = vec![Effect {
            id: 1,
            kind: "push".into(),
            name: "deploy-alaska".into(),
            status: Status::Succeeded,
            error: None,
            started_at: Some("2026-12-05T08:52:40Z".parse().unwrap()),
            finished_at: Some("2026-12-05T08:53:03Z".parse().unwrap()),
        }];

        let now: Timestamp = "2026-12-05T09:00:00Z".parse().unwrap();
        let timing = BuildTiming::of(&detail.build, &detail.attributes, &detail.effects);
        assert!(!timing.is_active);
        assert_eq!(timing.total_text(now), "1m31s");
        assert_eq!(
            timing.breakdown(now).as_deref(),
            Some("1m31s (eval 7s · build 42s · effects 23s)")
        );
    }

    #[test]
    fn build_timing_ticks_live_while_effects_run() {
        let detail: crate::api::BuildDetail =
            serde_json::from_str(include_str!("../tests/fixtures/build_effects.json")).unwrap();
        let timing = BuildTiming::of(&detail.build, &detail.attributes, &detail.effects);
        assert!(timing.is_active);
        assert!(timing.effects_active);
        assert!(!timing.build_active);

        let t1: Timestamp = "2026-12-05T00:00:00Z".parse().unwrap();
        let t2: Timestamp = "2026-12-05T00:01:00Z".parse().unwrap();
        assert_ne!(timing.total(t1), timing.total(t2));
        assert_ne!(timing.effects_phase(t1), timing.effects_phase(t2));
    }

    #[test]
    fn build_timing_is_empty_while_pending() {
        let queue: Vec<crate::api::QueueEntry> =
            serde_json::from_str(include_str!("../tests/fixtures/queue.json")).unwrap();
        let pending = &queue[2].build;
        let timing = BuildTiming::of(pending, &[], &[]);
        let now: Timestamp = "2026-12-05T00:00:00Z".parse().unwrap();
        assert_eq!(timing.total(now), None);
        assert_eq!(timing.breakdown(now), None);
        assert_eq!(timing.total_text(now), "");
    }

    #[test]
    fn duration_between_handles_pending_running_and_finished() {
        let start: Timestamp = "2026-12-06T14:45:00Z".parse().unwrap();
        let finish: Timestamp = "2026-12-06T14:45:17Z".parse().unwrap();
        let now: Timestamp = "2026-12-06T14:46:05Z".parse().unwrap();

        assert_eq!(duration_between(None, None, now), None);
        assert_eq!(duration_between(None, Some(finish), now), None);
        assert_eq!(
            duration_between(Some(start), Some(finish), now).as_deref(),
            Some("17s")
        );
        assert_eq!(
            duration_between(Some(start), None, now).as_deref(),
            Some("1m5s")
        );
    }
}
