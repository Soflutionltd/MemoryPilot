//! What the steps of one request took, for the log line of a slow one.
//! Nothing is kept unless a caller collects: a step then costs two clock
//! readings.

use std::cell::RefCell;
use std::time::{Duration, Instant};

pub type Steps = Vec<(&'static str, Duration)>;

thread_local! {
    static STEPS: RefCell<Option<Steps>> = const { RefCell::new(None) };
}

/// Runs `f` and returns, with its result, the steps timed on this thread
/// meanwhile, in the order they ended (a step timed inside another comes
/// before it).
pub fn collect<T>(f: impl FnOnce() -> T) -> (T, Steps) {
    let outer = STEPS.with(|steps| steps.replace(Some(Vec::new())));
    let out = f();
    let steps = STEPS.with(|steps| steps.replace(outer)).unwrap_or_default();
    (out, steps)
}

/// Runs `f`, noting what it took when a caller collects the steps.
pub fn time<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let out = f();
    let elapsed = started.elapsed();
    STEPS.with(|steps| {
        if let Some(steps) = steps.borrow_mut().as_mut() {
            steps.push((name, elapsed));
        }
    });
    out
}

/// One log line for a request that took `total`: every step with its
/// duration, and the time no step accounts for. `None` under `threshold`.
/// `nested` names the steps timed inside another one: they are shown, not
/// counted twice.
pub fn slow_line(what: &str, total: Duration, threshold: Duration, steps: &Steps, nested: &[&str]) -> Option<String> {
    if total < threshold {
        return None;
    }
    let seconds = |duration: Duration| format!("{:.2} s", duration.as_secs_f64());
    let accounted: Duration = steps.iter().filter(|(name, _)| !nested.contains(name)).map(|(_, took)| *took).sum();
    let mut parts: Vec<String> = steps.iter().map(|(name, took)| format!("{} {}", name, seconds(*took))).collect();
    parts.push(format!("other {}", seconds(total.saturating_sub(accounted))));
    Some(format!("slow {}: {} ({})", what, seconds(total), parts.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_are_kept_only_while_collected() {
        assert_eq!(time("outside", || 1), 1);
        let (out, steps) = collect(|| {
            time("inner", || ());
            time("outer", || 2)
        });
        assert_eq!(out, 2);
        assert_eq!(steps.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["inner", "outer"]);
        let (_, after) = collect(|| ());
        assert!(after.is_empty(), "nothing leaks from one collection to the next");
    }

    #[test]
    fn a_collection_inside_another_keeps_its_own_steps() {
        let (inner_steps, outer_steps) = collect(|| {
            time("before", || ());
            let (_, inner) = collect(|| time("within", || ()));
            time("after", || ());
            inner
        });
        assert_eq!(inner_steps.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["within"]);
        assert_eq!(outer_steps.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["before", "after"]);
    }

    #[test]
    fn a_slow_request_gets_one_line_with_the_time_left_unexplained() {
        let ms = Duration::from_millis;
        let steps: Steps = vec![("cursor list", ms(6000)), ("catch-up", ms(6300)), ("search", ms(400))];
        assert_eq!(slow_line("find_conversation", ms(1999), ms(2000), &steps, &["cursor list"]), None);
        assert_eq!(
            slow_line("find_conversation", ms(18700), ms(2000), &steps, &["cursor list"]).as_deref(),
            Some("slow find_conversation: 18.70 s (cursor list 6.00 s, catch-up 6.30 s, search 0.40 s, other 12.00 s)")
        );
    }
}
