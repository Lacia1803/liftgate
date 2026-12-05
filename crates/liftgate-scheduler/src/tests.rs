use super::*;

fn spec(revision: &str) -> Spec {
    Spec {
        group: "g".into(),
        revision: revision.into(),
        initial_secs: Some(0),
    }
}

fn specs<const N: usize>(jobs: [(&str, &str); N]) -> BTreeMap<String, Spec> {
    jobs.map(|(id, revision)| (id.to_owned(), spec(revision)))
        .into()
}

fn config(policy: Policy) -> Config {
    Config::new(BTreeMap::from([("g".into(), policy)]))
}

/// One job `a`, due at once, every 300 s plus up to 30 s, on a single worker.
fn scheduler() -> Scheduler {
    let mut c = config(Policy::every(300, 30));
    c.concurrency = 1;
    let mut w = Scheduler::new(c).unwrap();
    w.reconcile(specs([("a", "1")]), 0);
    w
}

fn advance(w: &mut Scheduler, now: u64) -> Vec<Run> {
    let mut runs = Vec::new();
    w.advance(now, &mut runs);
    runs
}

fn state(w: &Scheduler) -> MutexGuard<'_, Agenda> {
    lock(&w.agenda)
}

fn due(w: &Scheduler, id: &str) -> u64 {
    state(w).jobs[id].due.map_or(0, NonZeroU64::get)
}

fn last_event(w: &Scheduler) -> EventKind {
    state(w).history.events.back().map(|e| e.kind).unwrap()
}

/// The worked example in docs/timing-wheel-design.md.
#[test]
fn documented_route_1392() {
    let mut w = Scheduler::new(config(Policy::every(1392, 0))).unwrap();
    let mut task = spec("1");
    task.initial_secs = None;
    w.reconcile(BTreeMap::from([("a".into(), task)]), 0);
    assert_eq!(state(&w).jobs["a"].bucket, Some([2, 21]));
    assert!(advance(&mut w, 1_344_000).is_empty());
    assert_eq!(state(&w).jobs["a"].bucket, Some([1, 48]));
    let run = advance(&mut w, 1_392_000).pop().unwrap();
    assert_eq!(due(&w, "a"), 2_784_000);
    w.finish(run, "ok", 1_392_000);
    let kinds: Vec<_> = state(&w)
        .history
        .events
        .iter()
        .map(|e| e.kind.as_str())
        .collect();
    assert_eq!(
        kinds,
        [
            "added",
            "scheduled",
            "cascade",
            "queued",
            "scheduled",
            "running",
            "ok"
        ]
    );
}

#[test]
fn deadlines_between_ticks_round_up_for_periods_and_retries() {
    let mut w = Scheduler::new(config(Policy::every(1392, 0))).unwrap();
    let now = 748_686;
    advance(&mut w, now);
    let mut task = spec("1");
    task.initial_secs = None;
    w.reconcile(BTreeMap::from([("a".into(), task)]), now);
    assert!(advance(&mut w, 2_140_999).is_empty());
    let run = advance(&mut w, 2_141_000).pop().unwrap();
    let busy = Completion {
        status: "busy",
        details: None,
        retry_secs: Some(60),
    };
    w.finish(run, busy, 2_141_200);
    assert!(advance(&mut w, 2_201_999).is_empty());
    assert_eq!(advance(&mut w, 2_202_000).len(), 1);
}

#[test]
fn missed_periods_coalesce_and_history_stays_bounded() {
    let mut w = scheduler();
    let run = advance(&mut w, 1_000).pop().unwrap();
    let next = due(&w, "a");
    assert!((301_000..=331_000).contains(&next));
    assert!(advance(&mut w, next - 1).is_empty());
    assert!(advance(&mut w, next).is_empty(), "still running");
    assert!(
        state(&w)
            .history
            .events
            .iter()
            .any(|e| e.kind == EventKind::Skipped)
    );
    w.finish(run, "ok", next);
    // Each jump spans several periods but yields one run.
    for n in 1..100 {
        let now = n * 1_000_000;
        let run = advance(&mut w, now).pop().unwrap();
        assert!(advance(&mut w, now).is_empty());
        w.finish(run, "ok", now);
    }
    assert_eq!(state(&w).history.events.len(), HISTORY_LEN);
}

#[test]
fn results_keep_their_time_and_a_clipped_reason() {
    let mut w = scheduler();
    let run = advance(&mut w, 1_000).pop().unwrap();
    let long = "x".repeat(REASON_CHARS + 50);
    w.finish(run, Completion::failed(format!("  {long}\n")), 2_000);
    let state = state(&w);
    let job = &state.jobs["a"];
    assert_eq!((job.last, job.last_at), (Some("failed"), Some(2_000)));
    let reason = job.details.as_ref().and_then(|d| d.reason.as_deref());
    let expected = format!("{}…", "x".repeat(REASON_CHARS));
    assert_eq!(reason, Some(expected.as_str()));
}

#[test]
fn busy_retry_replaces_the_period_unless_the_policy_changed_meanwhile() {
    let mut w = scheduler();
    let busy = || Completion {
        status: "deferred_busy",
        details: None,
        retry_secs: Some(60),
    };
    let run = advance(&mut w, 1_000).pop().unwrap();
    w.finish(run, busy(), 1_000);
    let retry_due = due(&w, "a");
    assert!((61_000..=91_000).contains(&retry_due));
    {
        let state = state(&w);
        let job = &state.jobs["a"];
        assert!(job.retry && !job.initial);
        assert_eq!(job.completed, 0);
    }
    assert_eq!(last_event(&w), EventKind::Retry);

    let run = advance(&mut w, retry_due).pop().unwrap();
    let edit = Edit::Task {
        id: "a".into(),
        policy: Policy::every(900, 0),
    };
    w.configure(w.edited_config(edit).unwrap(), retry_due);
    w.finish(run, busy(), retry_due);
    assert_eq!(due(&w, "a"), retry_due + 900_000);
    assert!(advance(&mut w, retry_due + 899_999).is_empty());
}

#[test]
fn resize_pause_and_resume_never_fire_superseded_deadlines() {
    let mut w = scheduler();
    let run = advance(&mut w, 1_000).pop().unwrap();
    w.finish(run, "ok", 1_000);
    let next = due(&w, "a");

    let mut resized = w.config().clone();
    resized.tick_ms = 250;
    resized.slots = 32;
    w.configure(resized.clone(), 1_111);
    assert_eq!(due(&w, "a"), next, "absolute deadlines survive a resize");
    {
        let state = state(&w);
        assert!(state.geometry_seq > 0);
        let replaced = state.history.events.back().and_then(|e| e.to);
        assert_eq!(replaced, state.jobs["a"].bucket);
    }

    let paused = Policy {
        enabled: false,
        ..Policy::every(300, 0)
    };
    let edit = Edit::Task {
        id: "a".into(),
        policy: paused,
    };
    w.configure(w.edited_config(edit).unwrap(), 1_200);
    assert!(advance(&mut w, next).is_empty());
    // Dropping the override resumes with the job's first-run delay.
    w.configure(resized, next);
    assert_eq!(advance(&mut w, next + 250).len(), 1);

    let edit = Edit::Group {
        id: "g".into(),
        policy: Policy::every(15, 16),
    };
    assert!(w.edited_config(edit).is_none(), "jitter above the period");
}

#[test]
fn reconcile_keeps_survivors_and_fences_runs_of_replaced_jobs() {
    let mut w = scheduler();
    w.reconcile(specs([("a", "1"), ("b", "1"), ("c", "1")]), 0);
    let first = advance(&mut w, 1_000).pop().unwrap();
    assert_eq!(&*first.id, "a");
    // a's inputs change and c disappears while a's old run holds the only worker.
    w.reconcile(specs([("a", "2"), ("b", "1")]), 1_000);
    let b_due = due(&w, "b");
    assert!(advance(&mut w, 2_000).is_empty());
    w.finish(first, "failed", 2_000);
    assert_eq!(
        state(&w).jobs["a"].last,
        None,
        "the replacement never sees the old result"
    );
    let b = advance(&mut w, 2_000).pop().unwrap();
    assert_eq!(&*b.id, "b", "b was queued before the replacement");
    w.finish(b, "ok", 2_000);
    assert_eq!(due(&w, "b"), b_due);
    assert_eq!(&*advance(&mut w, 2_000).pop().unwrap().revision, "2");
}
