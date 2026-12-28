//! A turn that a usage limit cut short is not over while an account failover can still carry
//! it on: its row keeps reading `Running` until the failover has been tried.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use crate::server::AppState;
use crate::session::Status;

/// How long a hold lasts with no failover running and no further turn.
const GRACE: Duration = Duration::from_secs(60);

/// Held sessions, each with the number of its hold so a late timer never ends a newer one.
static HELD: LazyLock<Mutex<(u64, HashMap<String, u64>)>> = LazyLock::new(Mutex::default);

fn held_map() -> MutexGuard<'static, (u64, HashMap<String, u64>)> {
    HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn is_held(id: &str) -> bool {
    held_map().1.contains_key(id)
}

/// Whether the row of `id` is to stay as it is instead of moving to `target`. The restart a
/// failover runs passes through `Starting` and `Idle`, and the stop itself projects `Error`;
/// the turn it continues ends the hold, as does any status a user or a prompt set.
pub(crate) fn absorbs(id: &str, target: Status) -> bool {
    let mut held = held_map();
    if !held.1.contains_key(id) {
        return false;
    }
    if matches!(target, Status::Idle | Status::Starting | Status::Error) {
        return true;
    }
    held.1.remove(id);
    false
}

/// The status a committed row shows: a restart writes its own `Starting` and `Idle`, which a
/// held row keeps out.
pub(crate) fn shown(id: &str, before: Status, committed: Status) -> Status {
    let mut held = held_map();
    if committed == Status::Stopped {
        held.1.remove(id);
    }
    if matches!(committed, Status::Starting | Status::Idle) && held.1.contains_key(id) {
        before
    } else {
        committed
    }
}

/// Ends a hold that no turn followed, and moves the row to where the session ended up.
pub(crate) async fn release(state: &Arc<AppState>, id: &str) {
    let projected =
        crate::server::acp_events::folded_sidebar_status(&state.session_service, id).await;
    let mut instances = state.instances.write().await;
    if held_map().1.remove(id).is_none() {
        return;
    }
    if let (Some(row), Some(projected)) = (instances.iter_mut().find(|row| row.id == id), projected)
    {
        crate::server::acp_events::apply_status_intent(
            row,
            crate::server::acp_events::StatusPolicy::Authoritative,
            projected,
            &state.status_tx,
        );
    }
}

/// Holds `id` until its turn continues, [`release`] is called, or no failover has run for it
/// for [`GRACE`].
pub(crate) fn hold(state: &Arc<AppState>, id: &str) {
    let number = {
        let mut held = held_map();
        held.0 += 1;
        let number = held.0;
        held.1.insert(id.to_owned(), number);
        number
    };
    let state = Arc::clone(state);
    let id = id.to_owned();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = state.shutdown.cancelled() => return,
                _ = tokio::time::sleep(GRACE) => {}
            }
            if held_map().1.get(&id) != Some(&number) {
                return;
            }
            if !crate::server::acp_reconciler::failover_in_flight(&id) {
                release(&state, &id).await;
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stop_written_past_the_status_intents_ends_the_hold() {
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        hold(&state, "stopped-while-held");
        let stopped = shown("stopped-while-held", Status::Running, Status::Stopped);
        assert_eq!(stopped, Status::Stopped);
        let restarted = shown("stopped-while-held", Status::Stopped, Status::Starting);
        assert_eq!(restarted, Status::Starting);
    }
}
