use crate::domain::host_changes::HostChanges;

// How the periodic work goes, why it fails and what its last runs did. The
// registry and its types come from projects-rs, shared with unified-gitops and
// generic over what a service adds to each run; the aliases fix that to
// SyncDetail, so the rest of the service names them without it.
//
// Keyed by whatever the owning registry tracks: source ids for syncs, enricher
// ids for enrichment runs, project ids for git pulls, and a single well-known
// key for the cache snapshot task. One registry instance per kind (see
// AppState), so the id spaces cannot collide.
//
// It lives outside the cache on purpose: the interesting case is a source with
// NO cache entry — one that has never synced successfully — and a registry
// keyed independently keeps that record instead of having nowhere to put it.
pub use projects_rs::{HISTORY, RunOrigin, RunTrigger, SyncHealth};

pub type SyncHealthRegistry = projects_rs::SyncHealthRegistry<SyncDetail>;
pub type RunRecord = projects_rs::RunRecord<SyncDetail>;

// What a sync adds to its row in the history. A pull has none of it, and
// leaves the default.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncDetail {
    /// What a sync covered: "full", "host:a,b" or "group:x"
    pub scope: Option<String>,
    pub hosts: Option<usize>,
    pub groups: Option<usize>,
    /// Which hosts a sync that worked added and removed; None when it changed
    /// neither, and when there was nothing to compare against (the source's
    /// first data, or a failed run)
    pub changes: Option<HostChanges>,
}
