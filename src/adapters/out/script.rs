use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use connectors_rs::{Failure, Script, ScriptError};

use crate::ports::venv::VENV_BIN_CONFIG_KEY;

// A script as this service runs every one of them, connectors, enrichers and
// output transformers alike. connectors-rs does the running: a scrubbed
// environment (the script never sees the service's API-key secrets or another
// source's credentials), arguments that no shell reads, stdout and stderr
// drained while stdin is still being written, and the script stopped with
// everything it started when its future is dropped.
//
// That last one is what a timeout does here: the use cases bound each run by
// its `timeout_seconds`, so the script itself has no limit of its own. Nor has
// what it prints: how large an inventory is, is for its source to say.
//
// `config` is read for the project's virtualenv only (see
// ports::venv::VENV_BIN_CONFIG_KEY): its bin/ goes first on the PATH, so a
// `#!/usr/bin/env python3` shebang resolves to the venv's interpreter while
// scripts in other languages see no difference.
pub(crate) fn script(path: &str, args: &[String], config: &HashMap<String, String>) -> Script {
    let script = Script::new(path)
        .args(args)
        .timeout(Duration::MAX)
        .max_output(usize::MAX)
        // The errors show all a script wrote, not only its last line
        .whole_stderr();
    let bin = config.get(VENV_BIN_CONFIG_KEY);
    match bin.and_then(|bin| Path::new(bin).parent()) {
        Some(venv) => script.venv(venv),
        None => script,
    }
}

// What went wrong, in this service's words. `who` starts the sentence:
// "Script", "Enricher" or "Output script".
pub(crate) fn failure_message(who: &str, path: &str, error: &ScriptError) -> String {
    match &error.failure {
        Failure::Start { why, .. } => {
            format!("Failed to execute {} '{path}': {why}", who.to_lowercase())
        }
        Failure::Exit(code) => format!("{who} '{path}' failed with exit code {code:?}"),
        Failure::TooLong(limit) => {
            format!("{who} '{path}' was stopped after printing more than {limit} bytes")
        }
        Failure::Timeout(limit) => {
            format!("{who} '{path}' timed out after {}s", limit.as_secs())
        }
    }
}
