// SPDX-License-Identifier: AGPL-3.0-or-later

//! Run-link resolution for `/watches?watch=W&run=N`: a watch in the local
//! snapshot opens directly; a watch missing from a stale snapshot goes through
//! the owner-scoped server lookup and opens only when that lookup succeeds.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

#[tokio::test]
async fn a_watch_in_the_local_snapshot_opens_without_a_server_lookup() {
    let called = Arc::new(AtomicBool::new(false));
    let called_in_lookup = called.clone();
    let result = resolve_linked_run("watch-1".to_string(), 7, true, move |_, _| async move {
        called_in_lookup.store(true, Ordering::SeqCst);
        Ok::<(), ServerFnError>(())
    })
    .await;

    assert!(result.is_ok());
    assert!(!called.load(Ordering::SeqCst), "a local watch must not wait on the server lookup");
}

#[tokio::test]
async fn a_watch_missing_from_a_stale_snapshot_opens_through_the_owner_scoped_lookup() {
    let called = Arc::new(AtomicBool::new(false));
    let called_in_lookup = called.clone();
    let result = resolve_linked_run("watch-1".to_string(), 7, false, move |watch_id, run_id| async move {
        assert_eq!(watch_id, "watch-1");
        assert_eq!(run_id, 7);
        called_in_lookup.store(true, Ordering::SeqCst);
        Ok::<(), ServerFnError>(())
    })
    .await;

    assert!(result.is_ok(), "the owner-scoped lookup found the run and opened it");
    assert!(called.load(Ordering::SeqCst), "a stale local snapshot must ask the server");
}

#[tokio::test]
async fn a_missing_or_unowned_run_is_not_opened() {
    let result = resolve_linked_run("watch-1".to_string(), 7, false, |_, _| async {
        Err::<(), _>(ServerFnError::new("Execution not found"))
    })
    .await;

    assert!(result.is_err(), "a refused lookup must not open the run modal");
}

/// The component wiring must hand stale-cache watches to the owner-scoped
/// server lookup; testing only the helper would miss the Effect bypassing it.
#[test]
fn the_deep_link_effect_resolves_stale_watches_through_the_owner_scoped_lookup() {
    let source = include_str!("watches_page.rs");
    let effect_start = source
        .find("let followed_run_link = RwSignal::new(false);")
        .expect("the deep-link effect exists");
    let effect_end = source[effect_start..]
        .find("// Executions list")
        .map(|offset| effect_start + offset)
        .expect("the deep-link effect ends before the executions list");
    let effect = &source[effect_start..effect_end];

    assert!(effect.contains("local_watch_contains(&watches_signal.get(), &watch_id)"));
    assert!(
        effect.contains("resolve_linked_run(watch_id.clone(), run_id, in_local_list, get_watch_execution)"),
        "a watch missing from the local snapshot must resolve through get_watch_execution"
    );
    assert!(
        effect.contains("toast_error(\"That run is not available. It may have been deleted.\")"),
        "a refused or missing run must show the generic unavailable message"
    );
    assert!(
        effect.contains("set_show_execution_log.try_set(true)"),
        "a resolved run must open the execution modal"
    );
}
