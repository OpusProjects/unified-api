use connectors_rs::Failure;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use tracing::{debug, warn};

use crate::adapters::out::script::{failure_message, script};
use crate::domain::dataset::Dataset;
use crate::ports::connector::{ConnectorError, ConnectorPort, ConnectorResult};

pub struct ProcessConnector;

impl Default for ProcessConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessConnector {
    pub fn new() -> Self {
        Self
    }
}

impl ConnectorPort for ProcessConnector {
    // Box::pin() wraps the async block in Pin<Box<dyn Future>>
    // to satisfy the trait signature.
    // Inside the Box::pin, the async code is identical to before.
    fn execute(
        &self,
        script_path: &str,
        args: &[String],
        config: &HashMap<String, String>,
        credentials: &HashMap<String, String>,
    ) -> Pin<Box<dyn Future<Output = ConnectorResult> + Send + '_>> {
        // We clone the data so the async block owns it
        // (the async block can live longer than the input references)
        let script_path = script_path.to_string();
        let args = args.to_vec();
        let config = config.clone();
        let credentials = credentials.clone();

        Box::pin(async move {
            // We serialize the config to JSON to pass it as an env var
            let config_json = serde_json::to_string(&config).map_err(|e| ConnectorError {
                message: format!("Failed to serialize config: {}", e),
                stderr: String::new(),
                exit_code: None,
            })?;

            // The script gets SOURCE_CONFIG (the configuration as JSON) and each
            // credential field as CREDENTIAL_<KEY>=<VALUE>, e.g.
            // CREDENTIAL_USERNAME=admin, CREDENTIAL_PASSWORD=secret
            if !credentials.is_empty() {
                let cred_keys: Vec<&String> = credentials.keys().collect();
                debug!(keys = ?cred_keys, "Injecting credentials");
            }
            let output = script(&script_path, &args, &config)
                .variable("SOURCE_CONFIG", config_json)
                .credentials(&credentials)
                .run()
                .await
                .map_err(|e| ConnectorError {
                    message: failure_message("Script", &script_path, &e),
                    exit_code: match e.failure {
                        Failure::Exit(code) => code,
                        _ => None,
                    },
                    stderr: e.stderr,
                })?;
            let stderr = output.stderr;

            // stdout is Ansible dynamic inventory JSON, converted to a Dataset
            let stdout = String::from_utf8_lossy(&output.stdout);
            let dataset = parse_dataset(&stdout, &script_path, stderr)?;

            Ok(dataset.into())
        }) // closes async move
    } // closes fn execute
} // closes impl ConnectorPort

// A script prints what `inventory.py --list` prints — the format every
// Ansible inventory author already knows — and it is converted here.
fn parse_dataset(
    stdout: &str,
    script_path: &str,
    stderr: String,
) -> Result<Dataset, ConnectorError> {
    let value: serde_json::Value = serde_json::from_str(stdout).map_err(|e| ConnectorError {
        message: format!("Failed to parse script output as JSON: {}", e),
        stderr: stderr.clone(),
        exit_code: Some(0),
    })?;

    let (dataset, warnings) =
        Dataset::from_ansible_inventory(value).map_err(|e| ConnectorError {
            message: format!("Failed to convert Ansible inventory output: {}", e),
            stderr,
            exit_code: Some(0),
        })?;

    // The domain reports what it dropped/assumed; the adapter logs it
    for warning in warnings {
        warn!(script = %script_path, "{}", warning);
    }

    Ok(dataset)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The fixture prints its whole environment as one host's vars, so the
    // test sees exactly what a real connector script would.
    #[tokio::test]
    async fn a_script_sees_its_credentials_but_not_the_parents_secrets() {
        // set_var is `unsafe` in edition 2024 because other threads may read
        // the environment concurrently; a uniquely named test variable keeps
        // this harmless. It stands in for another source's credential or an
        // API-key secret living in the service's environment.
        unsafe { std::env::set_var("UNIFIED_API_TEST_OTHER_SECRET", "leaked") };

        let mut credentials = HashMap::new();
        credentials.insert("username".to_string(), "admin".to_string());

        let output = ProcessConnector::new()
            .execute(
                "tests/adapters/out/connectors/env_probe.py",
                &[],
                &HashMap::new(),
                &credentials,
            )
            .await
            .expect("the probe connector should succeed");

        let vars = &output.dataset.hostvars["probe"];
        assert_eq!(vars["CREDENTIAL_USERNAME"], "admin");
        assert!(vars.contains_key("SOURCE_CONFIG"));
        assert!(
            !vars.contains_key("UNIFIED_API_TEST_OTHER_SECRET"),
            "the script saw an environment variable that is not its own"
        );
    }
}
