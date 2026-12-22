//! In-memory P0 test status. No target text is stored in this structure.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Disabled,
    Ready,
    Verifying,
    Observing,
    ObservedUnchanged,
    ObservedEdited,
    Partial,
    Ambiguous,
    BaselineUnavailable,
    Skipped,
    ReadFailed,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    None,
    ModeExcluded,
    RemoteTargetUnsupported,
    TargetUnavailable,
    SecureInput,
    SecurityUnknown,
    UnsupportedControl,
    ControlTypeUnsupported,
    ControlNotFocusable,
    ControlReadOnly,
    EditablePatternMissing,
    ComboTextPatternMissing,
    DocumentEditabilityUnknown,
    SelectionUnavailable,
    MultipleSelections,
    PermissionDenied,
    TargetChanged,
    NoValue,
    TooLarge,
    ReadTimeout,
    NativeError,
    PreReadUnavailable,
    BaselineTransformed,
    DispatchFailed,
    Interrupted,
    FieldCleared,
    RangeAmbiguous,
    NativeWindowChanged,
    BudgetExceeded,
    Timeout,
    FocusLeft,
    NextRecording,
    NextInjection,
    ElementDestroyed,
    SessionCancelled,
    CompositionActive,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub enabled: bool,
    pub status: Status,
    pub reason: Reason,
    pub native_code: Option<i32>,
    pub insertions: Option<usize>,
    pub deletions: Option<usize>,
    pub substitutions: Option<usize>,
    pub strategy: Option<&'static str>,
    pub range_evidence: Option<&'static str>,
    pub last_observed_ms: Option<u64>,
    pub had_intermediate_changes: bool,
}

/// Explicit, local-only developer view. Never serialize or log these strings.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DebugSnapshot {
    pub raw: Option<String>,
    pub original: Option<String>,
    pub tracked: Option<String>,
    pub confirmed: Option<String>,
    pub stable: bool,
    pub read_issue: Option<Reason>,
}

static DEBUG: Mutex<Option<DebugSnapshot>> = Mutex::new(None);

pub fn debug_enabled() -> bool {
    DEBUG.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

pub fn set_debug_enabled(enabled: bool) {
    *DEBUG.lock().unwrap_or_else(|e| e.into_inner()) = enabled.then(DebugSnapshot::default);
}

pub fn debug_snapshot() -> Option<DebugSnapshot> {
    DEBUG.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn clear_debug() {
    if let Some(trace) = DEBUG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        *trace = DebugSnapshot::default();
    }
}

pub(super) fn debug_sample(
    attempt: u64,
    raw: Option<&str>,
    observation: &super::observation::Observation,
    issue: Option<Reason>,
) {
    let mut state = DEBUG.lock().unwrap_or_else(|e| e.into_inner());
    if !enabled() || !super::coordinator::attempt_is_current(attempt) {
        return;
    }
    if let Some(trace) = state.as_mut() {
        trace.raw = raw.map(str::to_owned);
        trace.original = Some(observation.original_text().to_owned());
        trace.tracked = Some(observation.tracked_text().to_owned());
        trace.confirmed = observation.confirmed_text().map(str::to_owned);
        trace.stable = observation.is_stable() && issue.is_none();
        trace.read_issue = issue;
    }
}

fn debug_status(status: Status, reason: Reason) {
    let mut state = DEBUG.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(trace) = state.as_mut() {
        if status == Status::Verifying {
            *trace = DebugSnapshot::default();
        } else if reason == Reason::FieldCleared {
            trace.raw = Some(String::new());
            trace.stable = false;
            trace.read_issue = None;
        } else if matches!(
            reason,
            Reason::SecureInput | Reason::SecurityUnknown | Reason::TargetChanged
        ) {
            trace.raw = None;
            trace.stable = false;
            trace.read_issue = Some(reason);
        }
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
#[cfg(any(test, feature = "test-support"))]
pub static TEST_LOCK: Mutex<()> = Mutex::new(());
static CURRENT: OnceLock<Mutex<Snapshot>> = OnceLock::new();

fn current() -> &'static Mutex<Snapshot> {
    CURRENT.get_or_init(|| {
        Mutex::new(Snapshot {
            enabled: false,
            status: Status::Disabled,
            reason: Reason::None,
            native_code: None,
            insertions: None,
            deletions: None,
            substitutions: None,
            strategy: None,
            range_evidence: None,
            last_observed_ms: None,
            had_intermediate_changes: false,
        })
    })
}

// A native host can redraw the settings row on changes without polling.
pub static NOTIFY: OnceLock<fn()> = OnceLock::new();

fn notify() {
    if let Some(update) = NOTIFY.get() {
        update();
    }
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

pub fn snapshot() -> Snapshot {
    current().lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn set_enabled(enabled: bool) -> Snapshot {
    ENABLED.store(enabled, Ordering::SeqCst);
    super::coordinator::cancel();
    clear_debug();
    let mut state = current().lock().unwrap_or_else(|e| e.into_inner());
    *state = Snapshot {
        enabled,
        status: if enabled {
            Status::Ready
        } else {
            Status::Disabled
        },
        reason: Reason::None,
        native_code: None,
        insertions: None,
        deletions: None,
        substitutions: None,
        strategy: None,
        range_evidence: None,
        last_observed_ms: None,
        had_intermediate_changes: false,
    };
    state.clone()
}

/// Reject stale completions while holding the same lock that clears the view.
pub(super) fn publish(
    attempt: u64,
    status: Status,
    reason: Reason,
    native_code: Option<i32>,
    edits: Option<super::diff::NetEdits>,
) {
    let mut state = current().lock().unwrap_or_else(|e| e.into_inner());
    if !enabled() || !super::coordinator::attempt_is_current(attempt) {
        return;
    }
    let changed = state.status != status
        || state.reason != reason
        || state.insertions != edits.map(|e| e.insertions)
        || state.deletions != edits.map(|e| e.deletions)
        || state.substitutions != edits.map(|e| e.substitutions);
    state.enabled = true;
    state.status = status;
    state.reason = reason;
    state.native_code = native_code;
    state.insertions = edits.map(|e| e.insertions);
    state.deletions = edits.map(|e| e.deletions);
    state.substitutions = edits.map(|e| e.substitutions);
    if status == Status::Verifying {
        state.strategy = None;
        state.range_evidence = None;
        state.last_observed_ms = None;
        state.had_intermediate_changes = false;
    }
    debug_status(status, reason);
    drop(state);
    if changed {
        notify();
    }
}

pub(super) fn context(
    attempt: u64,
    strategy: &'static str,
    evidence: &'static str,
    elapsed_ms: u64,
    intermediate: bool,
) {
    let mut state = current().lock().unwrap_or_else(|e| e.into_inner());
    if enabled() && super::coordinator::attempt_is_current(attempt) {
        state.strategy = Some(strategy);
        state.range_evidence = Some(evidence);
        state.last_observed_ms = Some(elapsed_ms);
        state.had_intermediate_changes = intermediate;
    }
}

pub(super) fn boundary(reason: Reason) {
    let mut state = current().lock().unwrap_or_else(|e| e.into_inner());
    if enabled() && matches!(state.status, Status::Verifying | Status::Observing) {
        state.status = Status::Partial;
        state.reason = reason;
        if reason == Reason::SessionCancelled {
            clear_debug();
        }
        drop(state);
        notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::post_edit::coordinator;

    #[test]
    fn debug_trace_is_opt_in_and_preserves_confirmed_text_on_clear() {
        use super::super::{
            observation::{Observation, STABLE_FOR},
            range::{RangeTracker, Snapshot as RangeSnapshot},
        };
        use std::time::Instant;

        let _guard = TEST_LOCK.lock().unwrap();
        set_debug_enabled(false);
        set_enabled(true);
        let attempt = coordinator::begin_attempt();
        fn sample(text: &str) -> RangeSnapshot<'_> {
            RangeSnapshot {
                target: 1,
                text,
                selection_utf16: Some(0..0),
            }
        }
        let tracker =
            RangeTracker::from_before_after(&sample(""), &sample("去上嗨"), "去上嗨").unwrap();
        let now = Instant::now();
        let mut observation = Observation::new(1, tracker, now);

        debug_sample(attempt, Some("去上嗨"), &observation, None);
        assert!(debug_snapshot().is_none());

        set_debug_enabled(true);
        debug_sample(attempt, Some("去上嗨"), &observation, None);
        assert!(debug_snapshot().unwrap().confirmed.is_none());
        let edited = sample("去上海");
        observation.sample(1, &edited, now + STABLE_FOR).unwrap();
        debug_sample(attempt, Some(edited.text), &observation, None);
        let trace = debug_snapshot().unwrap();
        assert_eq!(trace.tracked.as_deref(), Some("去上海"));
        assert!(!trace.stable);
        observation
            .sample(1, &edited, now + STABLE_FOR * 2)
            .unwrap();
        debug_sample(attempt, Some(edited.text), &observation, None);
        assert!(debug_snapshot().unwrap().stable);
        publish(attempt, Status::Partial, Reason::FieldCleared, None, None);
        let trace = debug_snapshot().unwrap();
        assert_eq!(trace.raw.as_deref(), Some(""));
        assert_eq!(trace.confirmed.as_deref(), Some("去上海"));
        assert!(!serde_json::to_string(&snapshot()).unwrap().contains("去上"));

        let next = coordinator::begin_attempt();
        debug_sample(attempt, Some("stale"), &observation, None);
        assert!(debug_snapshot().unwrap().raw.is_none());
        set_debug_enabled(false);
        debug_sample(next, Some("hidden"), &observation, None);
        assert!(debug_snapshot().is_none());
        set_enabled(false);
    }

    #[test]
    fn disabled_or_stale_attempts_cannot_repopulate_the_user_visible_status() {
        let _guard = TEST_LOCK.lock().unwrap();
        set_enabled(true);
        let first = coordinator::begin_attempt();
        assert_eq!(snapshot().status, Status::Verifying);
        publish(first, Status::Skipped, Reason::SecurityUnknown, None, None);
        assert_eq!(snapshot().reason, Reason::SecurityUnknown);
        let second = coordinator::begin_attempt();
        publish(
            first,
            Status::ObservedUnchanged,
            Reason::Timeout,
            None,
            None,
        );
        assert_eq!(snapshot().status, Status::Verifying);
        coordinator::report_read_error(
            second,
            crate::post_edit::platform::ReadError::SecurityUnknown,
            true,
        );
        assert_eq!(snapshot().status, Status::Partial);
        publish(second, Status::Observing, Reason::None, None, None);
        coordinator::cancel();
        assert_eq!(snapshot().status, Status::Partial);
        publish(second, Status::ObservedEdited, Reason::Timeout, None, None);
        assert_eq!(snapshot().status, Status::Partial);
        set_enabled(false);
        publish(
            second,
            Status::ObservedUnchanged,
            Reason::Timeout,
            None,
            None,
        );
        let cleared = snapshot();
        assert_eq!(cleared.status, Status::Disabled);
        assert!(!serde_json::to_string(&cleared).unwrap().contains("text"));
    }
}
