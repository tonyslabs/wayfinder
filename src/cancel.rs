//! Letting go of an answer that cannot be stopped.
//!
//! A model's answer, or a transcription, comes from a call that waits for as long as the other end
//! takes, up to minutes. When the user drops the request (Esc, or the name or the hotkey for a
//! new one) nothing is left waiting: the call goes on alone and what it brings is thrown away.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use anyhow::{Context, Result, bail};

/// How often the wait looks at whether the request was dropped.
const CHECK: Duration = Duration::from_millis(30);

/// Runs `work` on a thread of its own and waits for its result, or until `cancel` is set: then it
/// is an error at once, and a late result is dropped. Who asked tells the two apart by the flag.
/// Nothing starts when `cancel` is already set. `work` gets a flag of its own, set when it is
/// left behind, to send nothing more: `cancel` may be cleared for the next request by then.
pub fn unless_cancelled<T: Send + 'static>(
    cancel: &AtomicBool,
    work: impl FnOnce(&AtomicBool) -> Result<T> + Send + 'static,
) -> Result<T> {
    if cancel.load(Ordering::Relaxed) {
        bail!("the request was cancelled");
    }
    let dropped = Arc::new(AtomicBool::new(false));
    let theirs = dropped.clone();
    let (done, result) = mpsc::channel();
    std::thread::Builder::new()
        .name("answer".into())
        .spawn(move || {
            let _ = done.send(work(&theirs));
        })
        .context("starting a thread for the answer")?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            dropped.store(true, Ordering::Relaxed);
            bail!("the request was cancelled");
        }
        match result.recv_timeout(CHECK) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("the answer broke off"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn nothing_starts_for_a_request_already_dropped() {
        let cancel = AtomicBool::new(true);
        let ran = Arc::new(AtomicBool::new(false));
        let inside = ran.clone();
        let result = unless_cancelled(&cancel, move |_| {
            inside.store(true, Ordering::Relaxed);
            Ok(())
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(result.is_err() && !ran.load(Ordering::Relaxed));
    }

    #[test]
    fn what_is_left_behind_is_told_even_after_the_flag_is_cleared() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (told, hear) = mpsc::channel();
        let user = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            user.store(true, Ordering::Relaxed);
        });
        let _ = unless_cancelled(&cancel, move |dropped| {
            std::thread::sleep(Duration::from_millis(400));
            let _ = told.send(dropped.load(Ordering::Relaxed));
            Ok(())
        });
        cancel.store(false, Ordering::Relaxed);
        assert!(hear.recv_timeout(Duration::from_secs(10)).unwrap());
    }

    #[test]
    fn an_answer_in_time_is_the_answer() {
        let cancel = AtomicBool::new(false);
        assert_eq!(unless_cancelled(&cancel, |_| Ok(84)).unwrap(), 84);
        let failed = unless_cancelled::<()>(&cancel, |_| bail!("no model")).unwrap_err();
        assert_eq!(failed.to_string(), "no model");
    }

    #[test]
    fn a_dropped_request_does_not_wait_for_its_answer() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (answer, slow) = mpsc::channel::<()>();
        let user = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            user.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        // An answer that would only come once this test is over.
        let result = unless_cancelled(&cancel, move |_| {
            let _ = slow.recv_timeout(Duration::from_secs(60));
            Ok("late")
        });
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
        drop(answer);
    }

    #[test]
    fn an_answer_that_breaks_off_is_an_error() {
        let cancel = AtomicBool::new(false);
        assert!(
            unless_cancelled::<()>(&cancel, |_| std::panic::resume_unwind(Box::new(()))).is_err()
        );
    }
}
