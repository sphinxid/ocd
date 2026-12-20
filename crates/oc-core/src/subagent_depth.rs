//! `SubagentDepth.reached` (`session/subagent-depth.ts`): the configured limit (`experimental.subagent_depth`, 2 by
//! default since 2.6.4) if another generation of children below a session would exceed it.

use oc_schema::types::SessionInfo;
use oc_storage::Database;

/// The limit if `parent`'s children would be too deep; `None` while they may start, or when an ancestor is gone.
pub fn reached(db: &Database, parent: &SessionInfo, entries: &[oc_config::schema::Entry]) -> Option<u64> {
    let limit = oc_config::fold::subagent_depth(entries);
    let mut current = parent.clone();
    for _ in 0..limit {
        let parent_id = current.parent_id.clone()?;
        current = db.session_get(&parent_id).ok().flatten()?;
    }
    Some(limit)
}
