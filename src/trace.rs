//! Shows how long each step takes, if `AGENTREE_TRACE` is set.

use std::sync::OnceLock;
use std::time::Instant;

fn is_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("AGENTREE_TRACE").is_some_and(|value| !value.is_empty()))
}

/// Says why something was done.
pub fn note(text: impl FnOnce() -> String) {
    if is_on() {
        eprintln!("agentree:              {}", text());
    }
}

/// Runs a step and reports its duration.
pub fn step<T>(name: &str, work: impl FnOnce() -> T) -> T {
    if !is_on() {
        return work();
    }
    let start = Instant::now();
    let result = work();
    eprintln!("agentree: {:8.1} ms  {name}", start.elapsed().as_secs_f64() * 1000.0);
    result
}
