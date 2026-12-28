// VenvPort — keep a project's Python virtualenv in step with the
// `requirements.txt` in its checkout — comes from connectors-rs with its types,
// shared with unified-gitops; re-exported here so the ports layer still lists
// every interface the application depends on. MockVenv is its test double.
//
// Where a virtualenv lives is part of it (`VENVS_DIR`, `bin_dir`): OUTSIDE the
// checkouts (`<projects.dir>/.venvs/<project>`), since a pull hard-resets its
// checkout and would wipe one inside it.
pub use connectors_rs::venv::{
    MockVenv, VENVS_DIR, VenvError, VenvFuture, VenvOutcome, VenvPort, bin_dir,
};

// The reserved config key execution paths use to hand a venv's bin directory
// to the process adapters, which prepend it to the child's PATH — the same
// internal-contract channel `hosts_spec` and `scope` already travel through.
// Scripts see it inside SOURCE_CONFIG/ENDPOINT_CONFIG, which is harmless and
// tells them which environment they run in.
pub const VENV_BIN_CONFIG_KEY: &str = "python_venv_bin";
