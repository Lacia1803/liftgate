//! Run timing and allocation measurements separately to avoid instrumenting timings.
use liftgate_scheduler::{Completion, Config, Policy, Run, Scheduler, Spec};
use std::{collections::BTreeMap, hint::black_box, time::Instant};

#[cfg(feature = "bench-alloc")]
mod allocation {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };
    struct Counting;
    #[global_allocator]
    static ALLOC: Counting = Counting;
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static BYTES: AtomicUsize = AtomicUsize::new(0);
    static LIVE: AtomicUsize = AtomicUsize::new(0);
    fn add(size: usize) {
        CALLS.fetch_add(1, Relaxed);
        BYTES.fetch_add(size, Relaxed);
        LIVE.fetch_add(size, Relaxed);
    }
    // SAFETY: all layouts, pointers and sizes are forwarded unchanged to System.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            // SAFETY: caller provides a valid nonempty layout.
            let p = unsafe { System.alloc(l) };
            if !p.is_null() {
                add(l.size());
            }
            p
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            LIVE.fetch_sub(l.size(), Relaxed);
            // SAFETY: same allocator and original layout.
            unsafe { System.dealloc(p, l) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
            // SAFETY: System owns p and the caller guarantees the new size is valid.
            let p = unsafe { System.realloc(p, l, n) };
            if !p.is_null() {
                LIVE.fetch_sub(l.size(), Relaxed);
                add(n);
            }
            p
        }
    }
    pub fn stats() -> (usize, usize, usize) {
        (CALLS.load(Relaxed), BYTES.load(Relaxed), LIVE.load(Relaxed))
    }
}
#[cfg(feature = "bench-alloc")]
use allocation::stats;
#[cfg(not(feature = "bench-alloc"))]
fn stats() -> (usize, usize, usize) {
    (0, 0, 0)
}

fn measure(label: &str, ops: usize, f: impl FnOnce()) {
    let before = stats();
    let t = Instant::now();
    f();
    let elapsed = t.elapsed();
    let after = stats();
    if cfg!(feature = "bench-alloc") {
        println!(
            "{label} calls={} bytes={} live_delta={}",
            after.0 - before.0,
            after.1 - before.1,
            after.2 as i64 - before.2 as i64
        );
    } else {
        println!(
            "{label} ns/op={:.2}",
            elapsed.as_nanos() as f64 / ops as f64
        );
    }
}

fn advance(w: &mut Scheduler, now: u64) -> Vec<Run> {
    let mut runs = Vec::new();
    w.advance(now, &mut runs);
    runs
}

fn specs(n: usize) -> BTreeMap<String, Spec> {
    (0..n)
        .map(|i| {
            let spec = Spec {
                group: "quota".into(),
                revision: "12345678abcdef".into(),
                initial_secs: None,
            };
            (format!("quota/codex-instance-{i:08}"), spec)
        })
        .collect()
}

fn scheduler(policy: Policy) -> Scheduler {
    let mut config = Config::new(BTreeMap::from([("quota".into(), policy)]));
    config.concurrency = 8;
    Scheduler::new(config).unwrap()
}

fn suite(n: usize) {
    println!("jobs={n}");
    let start = stats().2;
    let mut w = scheduler(Policy::every(86400, 0));
    let specs = specs(n);
    measure("register", n, || w.reconcile(black_box(specs), 0));
    if cfg!(feature = "bench-alloc") {
        println!("registered_live={}", stats().2 - start);
    }
    measure("distant_tick", 4096, || {
        for tick in 1..=4096 {
            assert!(black_box(advance(&mut w, tick * 1000)).is_empty());
        }
    });
    let day = 86_400_000;
    for round in 1..=2 {
        measure(if round == 1 { "burst" } else { "repeat" }, n, || {
            let mut count = 0;
            loop {
                let runs = advance(&mut w, round * day);
                if runs.is_empty() {
                    break;
                }
                for run in runs {
                    count += 1;
                    w.finish(black_box(run), "ok", round * day);
                }
            }
            assert_eq!(count, n);
        });
    }
    let active = advance(&mut w, 3 * day);
    measure("remove_queued", n, || w.reconcile(BTreeMap::new(), 3 * day));
    for run in active {
        w.finish(run, "ok", 3 * day);
    }
    if cfg!(feature = "bench-alloc") {
        println!("removed_live={}", stats().2 - start);
    }
}
/// Isolate the primitive from name registration, history and worker dispatch.
fn indexed(n: u32) {
    use liftgate_timing_wheel::TimerIndex;
    println!("indexed={n}");
    let start = stats().2;
    let mut w = TimerIndex::new(64, 0).unwrap();
    w.resize(n);
    let tick = |id: u32| 1 + (u64::from(id) * 7919) % 86400;
    // Materialize all rings needed by this workload before measuring.
    let _ = w.arm(0, 86400);
    w.cancel(0);
    if cfg!(feature = "bench-alloc") {
        println!("indexed_live={}", stats().2 - start);
    }
    let mut out = Vec::with_capacity(n as usize);
    let calls = stats().0;
    measure("arm", n as usize, || {
        for id in 0..n {
            assert!(w.arm(id, tick(id)).is_some());
        }
    });
    measure("replace", n as usize, || {
        for id in 0..n {
            assert!(w.arm(id, 86401 - tick(id)).is_some());
        }
    });
    measure("cancel", n as usize / 2, || {
        for id in (0..n).step_by(2) {
            assert!(w.cancel(id));
        }
    });
    measure("expire", n as usize / 2, || {
        w.advance_to(86400, black_box(&mut out))
    });
    assert_eq!(out.len(), n as usize / 2);
    assert_eq!(stats().0, calls);
}

fn reused(n: usize, retry: bool) {
    println!("reused={n}");
    let (label, p, hop) = if retry {
        ("jitter_retry", Policy::every(300, 30), 330_000)
    } else {
        ("repeat_into", Policy::every(86400, 0), 86_400_000)
    };
    let mut w = scheduler(p);
    w.reconcile(specs(n), 0);
    let mut runs = Vec::new();
    let mut sweep = |now| {
        let mut count = 0;
        loop {
            w.advance(now, &mut runs);
            if runs.is_empty() {
                break;
            }
            for run in runs.drain(..) {
                count += 1;
                let result = if retry {
                    Completion {
                        status: "busy",
                        details: None,
                        retry_secs: Some(60),
                    }
                } else {
                    "ok".into()
                };
                w.finish(black_box(run), result, now);
            }
        }
        assert_eq!(count, n);
    };
    for day in 1..=5 {
        sweep(day * hop);
    }
    measure(label, n, || {
        let calls = stats().0;
        sweep(6 * hop);
        assert_eq!(stats().0, calls);
    });
}

fn shared(n: usize) {
    use liftgate_timing_wheel::{ReferenceWheel, Step};
    use std::sync::Arc;
    let mut wheel = ReferenceWheel::new(64, 0).unwrap();
    let entry = Arc::new(());
    let mut released = Vec::with_capacity(n);
    let mut sweep = |tick| {
        for _ in 0..n {
            assert!(wheel.insert(1, &entry));
        }
        wheel.advance(tick, |step| {
            if let Step::Expire { entry, .. } = step {
                released.push(entry);
            }
        });
        assert_eq!(released.len(), n);
        released.clear();
    };
    sweep(1);
    measure("clone_reinsert_release", n, || {
        let calls = stats().0;
        sweep(2);
        assert_eq!(stats().0, calls);
    });
}
fn callbacks(n: usize) {
    println!("callbacks={n}");
    let mut w = liftgate_timing_wheel::TimingWheel::new(64, 0).unwrap();
    measure("after", n, || {
        for i in 0..n {
            w.after(1 + (i as u64 * 7919) % 86400, move || {
                black_box(i);
            })
            .unwrap();
        }
    });
    measure("release", n, || w.advance_to(86400));
}
fn main() {
    for _ in 0..if cfg!(feature = "bench-alloc") { 1 } else { 7 } {
        indexed(65536);
        callbacks(8192);
        shared(8192);
        for n in [8, 1024, 8192] {
            suite(n);
            reused(n, false);
            reused(n, true);
        }
    }
}
