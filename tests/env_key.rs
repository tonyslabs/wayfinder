//! GEMINI_API_KEY is taken out of the environment before anything else runs, so no program
//! Wayfinder starts gets it. Alone in its own test binary: changing the environment is only safe
//! while no other thread reads it.

use std::process::Command;

#[test]
fn the_key_is_not_inherited_by_child_processes() {
    const KEY: &str = "test-key-0123456789abcdef";
    // SAFETY: the only test of this binary, and it has started no thread.
    unsafe {
        std::env::set_var("GEMINI_API_KEY", KEY);
        wayfinder::gemini::take_env_key();
    }
    let child = Command::new("env").output().unwrap();
    assert!(child.status.success());
    let seen = String::from_utf8_lossy(&child.stdout);
    assert!(!seen.contains(KEY) && !seen.contains("GEMINI_API_KEY"));
    // Wayfinder itself still has it, and does not show it.
    let key = wayfinder::gemini::load_key().unwrap();
    assert!(!format!("{key:?}").contains(KEY));
}
