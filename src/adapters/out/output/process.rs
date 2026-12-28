use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use connectors_rs::Failure;

use crate::adapters::out::script::{failure_message, script};
use crate::domain::dataset::Dataset;
use crate::ports::output::{OutputError, OutputPort, OutputResult};

pub struct ProcessOutput;

impl Default for ProcessOutput {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessOutput {
    pub fn new() -> Self {
        Self
    }
}

impl OutputPort for ProcessOutput {
    fn execute(
        &self,
        script_path: &str,
        args: &[String],
        config: &HashMap<String, String>,
        params: &serde_json::Value,
        datasets: &HashMap<String, Arc<Dataset>>,
    ) -> Pin<Box<dyn Future<Output = OutputResult> + Send + '_>> {
        let script_path = script_path.to_string();
        let args = args.to_vec();
        let config = config.clone();
        let params = params.clone();
        // Cloning a map of Arcs only bumps reference counts — the datasets
        // themselves are shared with the cache, not copied
        let datasets = datasets.clone();

        Box::pin(async move {
            // Propagate a serialization failure instead of silently sending the
            // script an empty stdin (which would look like "no data").
            let datasets_json = serde_json::to_string(&datasets).map_err(|e| OutputError {
                message: format!("Failed to serialize datasets: {}", e),
            })?;

            let config_json = serde_json::to_string(&config).map_err(|e| OutputError {
                message: format!("Failed to serialize config: {}", e),
            })?;

            let params_json = serde_json::to_string(&params).map_err(|e| OutputError {
                message: format!("Failed to serialize params: {}", e),
            })?;

            // The datasets go in through stdin, the settings as env vars. A
            // script that stops reading before the end is fine: it needed only
            // part of them.
            let output = script(&script_path, &args, &config)
                .variable("ENDPOINT_CONFIG", config_json)
                .variable("ENDPOINT_PARAMS", params_json)
                .input(datasets_json)
                .run()
                .await
                .map_err(|e| {
                    let mut message = failure_message("Output script", &script_path, &e);
                    if matches!(e.failure, Failure::Exit(_)) {
                        message = format!("{message}: {}", e.stderr);
                    }
                    OutputError { message }
                })?;

            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            Ok(stdout)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dataset::HostVars;
    use std::time::Duration;

    // Bigger than a pipe buffer once serialized, so handing it to a child that
    // is not reading actually blocks.
    fn datasets_larger_than_a_pipe_buffer() -> HashMap<String, Arc<Dataset>> {
        let hostvars: HashMap<String, HostVars> = (0..2000)
            .map(|i| {
                let vars: HostVars = [
                    ("role".to_string(), serde_json::json!("some-service-role")),
                    ("datacenter".to_string(), serde_json::json!("dc1")),
                ]
                .into_iter()
                .collect();
                (format!("host{:05}.example.com", i), vars)
            })
            .collect();

        [(
            "src-a".to_string(),
            Arc::new(Dataset {
                hostvars,
                groups: HashMap::new(),
                remove_hosts: Vec::new(),
            }),
        )]
        .into_iter()
        .collect()
    }

    // The endpoint counterpart of the enricher's deadlock: a transformer that
    // writes past a pipe buffer before reading its stdin used to wedge the run
    // until `timeout_seconds`, which answers the HTTP caller with a 504 for a
    // script that was working perfectly.
    #[tokio::test]
    async fn a_script_that_talks_before_it_listens_does_not_deadlock() {
        let datasets = datasets_larger_than_a_pipe_buffer();
        assert!(
            serde_json::to_string(&datasets).unwrap().len() > 64 * 1024,
            "the fixture must be bigger than a pipe buffer or it proves nothing"
        );

        let output = ProcessOutput::new();
        let run = output.execute(
            "tests/adapters/out/output/chatty.py",
            &[],
            &HashMap::new(),
            &serde_json::json!({}),
            &datasets,
        );

        let result = tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("the endpoint deadlocked writing stdin while the script wrote stderr");

        let rendered = result.expect("the chatty transformer should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["hosts"].as_array().unwrap().len(), 2000);
    }
}
