use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use connectors_rs::Failure;

use crate::adapters::out::script::{failure_message, script};
use crate::domain::dataset::Dataset;
use crate::ports::enricher::{EnricherError, EnricherPort, EnricherResult};

pub struct ProcessEnricher;

impl Default for ProcessEnricher {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessEnricher {
    pub fn new() -> Self {
        Self
    }
}

impl EnricherPort for ProcessEnricher {
    fn execute(
        &self,
        script_path: &str,
        args: &[String],
        config: &HashMap<String, String>,
        current_dataset: Arc<Dataset>,
    ) -> Pin<Box<dyn Future<Output = EnricherResult> + Send + '_>> {
        let script_path = script_path.to_string();
        let args = args.to_vec();
        let config = config.clone();
        // No clone of the dataset: the Arc is moved into the async block, which
        // shares the cache's copy instead of duplicating it

        Box::pin(async move {
            // Propagate a serialization failure instead of silently sending the
            // script an empty stdin (which would look like an empty dataset).
            let dataset_json =
                serde_json::to_string(&*current_dataset).map_err(|e| EnricherError {
                    message: format!("Failed to serialize dataset: {}", e),
                })?;

            let config_json = serde_json::to_string(&config).map_err(|e| EnricherError {
                message: format!("Failed to serialize config: {}", e),
            })?;

            // The enricher receives:
            // - SOURCE_CONFIG as env var (same as the connector)
            // - The current dataset via stdin (JSON). A script that stops
            //   reading before the end is fine: it needed only part of it.
            let output = script(&script_path, &args, &config)
                .variable("SOURCE_CONFIG", config_json)
                .input(dataset_json)
                .run()
                .await
                .map_err(|e| {
                    let mut message = failure_message("Enricher", &script_path, &e);
                    if matches!(e.failure, Failure::Exit(_)) {
                        message = format!("{message}: {}", e.stderr);
                    }
                    EnricherError { message }
                })?;

            let stdout = String::from_utf8_lossy(&output.stdout);
            let result: Dataset = serde_json::from_str(&stdout).map_err(|e| EnricherError {
                message: format!("Failed to parse enricher output: {}", e),
            })?;

            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dataset::HostVars;
    use std::sync::Arc;
    use std::time::Duration;

    // Bigger than a pipe buffer once serialized, so writing it to a child that
    // is not reading actually blocks.
    fn dataset_larger_than_a_pipe_buffer() -> Dataset {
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

        Dataset {
            hostvars,
            groups: HashMap::new(),
            remove_hosts: Vec::new(),
        }
    }

    // A script that writes past a pipe buffer before reading its stdin used to
    // wedge the run: both sides blocked on a full pipe, and nothing moved until
    // the enricher's `timeout_seconds` (300 by default) expired.
    //
    // The timeout here is the test's own, so a regression fails in seconds
    // rather than hanging the suite.
    #[tokio::test]
    async fn a_script_that_talks_before_it_listens_does_not_deadlock() {
        let dataset = Arc::new(dataset_larger_than_a_pipe_buffer());
        assert!(
            serde_json::to_string(&*dataset).unwrap().len() > 64 * 1024,
            "the fixture must be bigger than a pipe buffer or it proves nothing"
        );

        let enricher = ProcessEnricher::new();
        let run = enricher.execute(
            "tests/adapters/out/enrichers/chatty.py",
            &[],
            &HashMap::new(),
            Arc::clone(&dataset),
        );

        let result = tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("the enricher deadlocked writing stdin while the script wrote stderr");

        let partial = result.expect("the chatty enricher should succeed");
        assert_eq!(partial.hostvars.len(), 2000);
        assert_eq!(partial.hostvars["host00000.example.com"]["chatty"], true);
        // and it carried through what it was given
        assert_eq!(
            partial.hostvars["host00000.example.com"]["datacenter"],
            "dc1"
        );
    }
}
