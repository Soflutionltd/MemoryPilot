//! What the steps of one request took, for the log line of a slow one.
//! Nothing is kept unless a caller collects: a step then costs two clock
//! readings.

use std::cell::RefCell;
use std::time::{Duration, Instant};

/// One step of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub name: &'static str,
    pub took: Duration,
    /// Timed inside another step: shown in the line, not counted twice.
    pub within: bool,
}

pub type Steps = Vec<Step>;

#[derive(Default)]
struct Collected {
    steps: Steps,
    /// How many steps are being timed around the code that runs now.
    depth: usize,
}

thread_local! {
    static COLLECTED: RefCell<Option<Collected>> = const { RefCell::new(None) };
}

/// Runs `f` and returns, with its result, the steps timed on this thread
/// meanwhile, in the order they ended (a step timed inside another comes
/// before it).
pub fn collect<T>(f: impl FnOnce() -> T) -> (T, Steps) {
    let outer = COLLECTED.with(|collected| collected.replace(Some(Collected::default())));
    let out = f();
    let steps = COLLECTED.with(|collected| collected.replace(outer)).map(|collected| collected.steps).unwrap_or_default();
    (out, steps)
}

fn deeper(by: isize) {
    COLLECTED.with(|collected| {
        if let Some(collected) = collected.borrow_mut().as_mut() {
            collected.depth = collected.depth.saturating_add_signed(by);
        }
    });
}

fn push(name: &'static str, took: Duration, inside_caller: bool) {
    COLLECTED.with(|collected| {
        if let Some(collected) = collected.borrow_mut().as_mut() {
            let within = inside_caller || collected.depth > 0;
            collected.steps.push(Step { name, took, within });
        }
    });
}

fn timed<T>(name: &'static str, inside_caller: bool, f: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    deeper(1);
    let out = f();
    deeper(-1);
    push(name, started.elapsed(), inside_caller);
    out
}

/// Runs `f`, noting what it took when a caller collects the steps. The
/// steps timed while `f` runs are noted as within this one.
pub fn time<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
    timed(name, false, f)
}

/// [`time`] for a step of a stretch the caller notes by itself with
/// [`note`]: it is within that stretch, wherever the caller runs.
pub fn time_within<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
    timed(name, true, f)
}

/// Notes a step the caller timed itself, when the steps are collected.
pub fn note(name: &'static str, took: Duration) {
    push(name, took, false);
}

/// Runs `f`, one request, and says in the log where the time went when it
/// took `threshold` or more. Durations only: what was asked may hold what
/// the user would not want in a log. A request made inside another is
/// left to that one, which then shows the steps of both.
pub fn log_slow<T>(what: &str, threshold: Duration, f: impl FnOnce() -> T) -> T {
    if COLLECTED.with(|collected| collected.borrow().is_some()) {
        return f();
    }
    let started = Instant::now();
    let (out, steps) = collect(f);
    if let Some(line) = slow_line(what, started.elapsed(), threshold, &steps) {
        eprintln!("[MemoryPilot] {}", line);
    }
    out
}

/// One log line for a request that took `total`: every step with its
/// duration, and the time no step accounts for. `None` under `threshold`.
pub fn slow_line(what: &str, total: Duration, threshold: Duration, steps: &Steps) -> Option<String> {
    if total < threshold {
        return None;
    }
    let seconds = |duration: Duration| format!("{:.2} s", duration.as_secs_f64());
    let accounted: Duration = steps.iter().filter(|step| !step.within).map(|step| step.took).sum();
    let mut parts: Vec<String> = steps.iter().map(|step| format!("{} {}", step.name, seconds(step.took))).collect();
    parts.push(format!("other {}", seconds(total.saturating_sub(accounted))));
    Some(format!("slow {}: {} ({})", what, seconds(total), parts.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(steps: &Steps) -> Vec<(&'static str, bool)> {
        steps.iter().map(|step| (step.name, step.within)).collect()
    }

    #[test]
    fn steps_are_kept_only_while_collected() {
        assert_eq!(time("outside", || 1), 1);
        let (out, steps) = collect(|| {
            time("first", || ());
            time("second", || 2)
        });
        assert_eq!(out, 2);
        assert_eq!(names(&steps), [("first", false), ("second", false)]);
        let (_, after) = collect(|| ());
        assert!(after.is_empty(), "nothing leaks from one collection to the next");
    }

    #[test]
    fn a_step_timed_inside_another_is_known_as_such_whoever_asks() {
        // The same search, on its own and as a part of another step.
        let search = || {
            note("query vector", Duration::from_millis(300));
            time_within("reranker", || ());
            note("ranking", Duration::from_millis(700));
        };
        let (_, alone) = collect(search);
        assert_eq!(names(&alone), [("query vector", false), ("reranker", true), ("ranking", false)]);
        let (_, beside) = collect(|| {
            time("related memories", search);
            time("after", || ());
        });
        assert_eq!(
            names(&beside),
            [("query vector", true), ("reranker", true), ("ranking", true), ("related memories", false), ("after", false)]
        );
        // Counted once: the time no step explains is not hidden by a step counted twice.
        let line = slow_line("memory_admin", Duration::from_millis(5_000), Duration::ZERO, &beside).expect("a line");
        assert!(line.ends_with("other 5.00 s)"), "{line}");
    }

    #[test]
    fn a_request_inside_another_leaves_its_steps_to_the_outer_one() {
        let (_, steps) = collect(|| {
            log_slow("inner", Duration::ZERO, || note("timed by the caller", Duration::from_millis(5)));
        });
        assert_eq!(steps, [Step { name: "timed by the caller", took: Duration::from_millis(5), within: false }]);
        // Outside any collection the request collects for itself, and nothing is left behind.
        log_slow("alone", Duration::from_secs(3_600), || time("step", || ()));
        let (_, after) = collect(|| ());
        assert!(after.is_empty());
    }

    #[test]
    fn a_collection_inside_another_keeps_its_own_steps() {
        let (inner_steps, outer_steps) = collect(|| {
            time("before", || ());
            let (_, inner) = collect(|| time("within", || ()));
            time("after", || ());
            inner
        });
        assert_eq!(names(&inner_steps), [("within", false)]);
        assert_eq!(names(&outer_steps), [("before", false), ("after", false)]);
    }

    #[test]
    fn a_slow_request_gets_one_line_with_the_time_left_unexplained() {
        let ms = Duration::from_millis;
        let step = |name, took, within| Step { name, took: ms(took), within };
        let steps: Steps = vec![step("cursor list", 6000, true), step("catch-up", 6300, false), step("search", 400, false)];
        assert_eq!(slow_line("find_conversation", ms(1999), ms(2000), &steps), None);
        assert_eq!(
            slow_line("find_conversation", ms(18700), ms(2000), &steps).as_deref(),
            Some("slow find_conversation: 18.70 s (cursor list 6.00 s, catch-up 6.30 s, search 0.40 s, other 12.00 s)")
        );
    }
}
