use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use ssh_rs::{
    ConnectError, End, Endpoint, HostKeys, KnownHosts, Login, Piece, Secret, Session, read_key,
    stream_command, under_sh,
};
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout_at};
use tracing::{debug, error, info, warn};

use crate::domain::dataset::{Dataset, Group, HostVars};
use crate::domain::source::HostSpec;
use crate::ports::connector::{ConnectorError, ConnectorOutput, ConnectorPort, ConnectorResult};

// The first part of the name of the file a streamed script is written to on
// the host, so that people there know whose it is.
const SCRIPT_FILE_NAME: &str = "unified-api";

// How much of what a command wrote to stderr is kept: its end, which is where
// the reason of a failure usually is. A fleet of chatty scripts must not hold
// it all in memory.
const STDERR_KEPT: usize = 4 * 1024;

// Gathers from a fleet over SSH. Signing in, checking host keys and running a
// command are the `ssh-rs` crate's, shared with other services; what is here is
// this service's: which hosts, how many at a time, what runs on them, and what
// their output becomes.
pub struct SshConnector;

impl Default for SshConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl SshConnector {
    pub fn new() -> Self {
        Self
    }
}

impl ConnectorPort for SshConnector {
    fn execute(
        &self,
        script_path: &str,
        // The SSH connector aggregates per-host outputs into the Dataset
        // itself — there is no single stdout to convert.
        args: &[String],
        config: &HashMap<String, String>,
        credentials: &HashMap<String, String>,
    ) -> Pin<Box<dyn Future<Output = ConnectorResult> + Send + '_>> {
        let script_path = script_path.to_string();
        let args = args.to_vec();
        let config = config.clone();
        let credentials = credentials.clone();

        Box::pin(async move {
            let hosts = narrow_to_scope(parse_hosts(&config)?, &config)?;
            let port: u16 = config
                .get("port")
                .and_then(|p| p.parse().ok())
                .unwrap_or(22);
            let concurrency: usize = config
                .get("concurrency")
                .and_then(|c| c.parse().ok())
                .unwrap_or(50);
            let timeout_secs: u64 = config
                .get("ssh_connect_timeout_seconds")
                .and_then(|t| t.parse().ok())
                .unwrap_or(30);
            let plan = plan(&script_path, &args, &config).await?;
            let legacy_algorithms = config
                .get("ssh_legacy_algorithms")
                .is_some_and(|v| v == "true");

            // Parsed once per sync, shared across the fan-out. Re-read on
            // every sync ON PURPOSE: rotating a host key means editing the
            // file, and that must not require a restart. An unreadable file
            // fails the whole sync — silently gathering nothing (every host
            // refused as unknown) would look like a fleet-wide outage, and
            // silently verifying nothing would betray the setting.
            let host_keys = match config.get("ssh_known_hosts") {
                Some(path) => match tokio::fs::read_to_string(path).await {
                    Ok(content) => HostKeys::Known(Arc::new(KnownHosts::parse(&content))),
                    Err(e) => {
                        return Err(ConnectorError {
                            message: format!("Cannot read ssh_known_hosts '{}': {}", path, e),
                            stderr: String::new(),
                            exit_code: None,
                        });
                    }
                },
                None => {
                    warn!(
                        "SSH host keys are NOT verified for this sync — any server \
                         answering on the port is trusted; set ssh_known_hosts on the \
                         source to pin them"
                    );
                    HostKeys::AcceptAny
                }
            };

            let username = credentials
                .get("USERNAME")
                .or_else(|| credentials.get("username"))
                .cloned()
                .unwrap_or_else(|| "root".to_string());

            let key_path = credentials
                .get("SSH_KEY_PATH")
                .or_else(|| credentials.get("ssh_key_path"))
                .cloned();

            let key_data = if let Some(path) = &key_path {
                match tokio::fs::read_to_string(path).await {
                    Ok(data) => data,
                    Err(e) => {
                        return Err(ConnectorError {
                            message: format!("Cannot read SSH key at '{}': {}", path, e),
                            stderr: String::new(),
                            exit_code: None,
                        });
                    }
                }
            } else {
                return Err(ConnectorError {
                    message: "No SSH key path provided (need SSH_KEY_PATH in credentials)".into(),
                    stderr: String::new(),
                    exit_code: None,
                });
            };

            let private_key = read_key(&key_data, None).map_err(|e| ConnectorError {
                message: format!("Failed to decode SSH private key: {}", e),
                stderr: String::new(),
                exit_code: None,
            })?;

            info!(
                hosts = hosts.len(),
                concurrency,
                what = plan.what,
                "SSH connector starting"
            );
            let facts = plan.facts;
            // Everything the hosts have in common, shared across the fan-out:
            // a task only adds the address it dials.
            let gather = Arc::new(Gather {
                endpoint: Endpoint {
                    address: String::new(),
                    port,
                    login: Login {
                        user: username,
                        secret: Secret::Key(private_key),
                    },
                    host_keys,
                    legacy_algorithms,
                    // No signs of life asked for: a connection that was cut
                    // without a word is bounded by the per-host limit.
                    keepalive: None,
                },
                limit: Duration::from_secs(timeout_secs),
                command: plan.command,
                stdin: plan.stdin,
            });
            let semaphore = Arc::new(Semaphore::new(concurrency));

            // A JoinSet rather than loose `tokio::spawn` handles: dropping it
            // aborts whatever is still running, and dropping it is exactly what
            // the source-level `timeout_seconds` does to this whole future.
            //
            // Detached tasks kept gathering after the sync had given up on them.
            // On a large fleet that is thousands of SSH sessions still being
            // opened against a datacenter for a result nobody will read — the
            // opposite of what a timeout is for.
            let mut tasks = tokio::task::JoinSet::new();
            for spec in hosts {
                let sem = Arc::clone(&semaphore);
                let gather = Arc::clone(&gather);

                tasks.spawn(async move {
                    // acquire() only errors if the semaphore is closed, which
                    // never happens here (it lives for the whole fan-out); skip
                    // the host rather than panic the task if that ever changes.
                    let Ok(_permit) = sem.acquire().await else {
                        warn!(host = %spec.name, "semaphore closed, skipping host");
                        return (spec.name, None);
                    };
                    let output = gather.host(&spec).await;
                    (spec.name, output)
                });
            }

            let mut hostvars: HashMap<String, HostVars> = HashMap::new();
            let mut reachable: Vec<String> = Vec::new();
            let mut failed: Vec<String> = Vec::new();

            while let Some(result) = tasks.join_next().await {
                match result {
                    Ok((host, Some(output))) => {
                        let vars = if facts {
                            parse_facts_output(&output)
                        } else {
                            parse_host_output(&output, &host)
                        };
                        reachable.push(host.clone());
                        hostvars.insert(host, vars);
                    }
                    Ok((host, None)) => failed.push(host),
                    Err(e) => {
                        error!(error = %e, "Task join error");
                    }
                }
            }

            // Sorted because results now arrive in COMPLETION order rather than
            // spawn order, and a group whose member list reshuffles on every
            // sync would change the dataset's ETag without the data changing.
            reachable.sort();

            let mut groups: HashMap<String, Group> = HashMap::new();
            groups.insert(
                "ssh_gathered".to_string(),
                Group {
                    hosts: reachable.clone(),
                    children: Vec::new(),
                    vars: None,
                },
            );

            // Auto-groups from fact keys (like Ansible keyed_groups):
            // a group per top-level key containing hosts that have it.
            let mut key_groups: HashMap<String, Vec<String>> = HashMap::new();
            for (host, vars) in &hostvars {
                for key in vars.keys() {
                    key_groups
                        .entry(key.clone())
                        .or_default()
                        .push(host.clone());
                }
            }
            for (name, mut hosts) in key_groups {
                hosts.sort();
                groups.insert(
                    name,
                    Group {
                        hosts,
                        children: Vec::new(),
                        vars: None,
                    },
                );
            }

            // The summary that names the troublemakers: one line to find the
            // hosts that dragged (or dropped out of) the collection.
            if failed.is_empty() {
                info!(gathered = reachable.len(), "SSH connector finished");
            } else {
                failed.sort();
                warn!(
                    gathered = reachable.len(),
                    failed = failed.len(),
                    failed_hosts = ?failed,
                    "SSH connector finished with unreachable hosts"
                );
            }

            Ok(ConnectorOutput {
                dataset: Dataset {
                    hostvars,
                    groups,
                    remove_hosts: Vec::new(),
                },
                ages: None,
                advertised_scope: None,
                // Named here so a full sync can keep their last-known data
                // rather than dropping them for a failure that is ours, not
                // theirs: one saturated batch of workers took every host in it
                // out of the inventory until the next run.
                unreachable: failed,
            })
        })
    }
}

fn parse_hosts(config: &HashMap<String, String>) -> Result<Vec<HostSpec>, ConnectorError> {
    // hosts_spec: JSON list of {name, addresses} — injected by the
    // application layer when the source uses hosts_from_source
    if let Some(spec_json) = config.get("hosts_spec") {
        let specs: Vec<HostSpec> = serde_json::from_str(spec_json).map_err(|e| ConnectorError {
            message: format!("invalid hosts_spec JSON: {}", e),
            stderr: String::new(),
            exit_code: None,
        })?;
        if specs.is_empty() {
            return Err(ConnectorError {
                message: "hosts_spec resolved to zero hosts".into(),
                stderr: String::new(),
                exit_code: None,
            });
        }
        return Ok(specs);
    }

    // Static form: comma-separated hostnames; each host's only candidate
    // address is its own name
    let hosts_str = config.get("hosts").ok_or_else(|| ConnectorError {
        message: "SSH connector requires 'hosts' in config".into(),
        stderr: String::new(),
        exit_code: None,
    })?;

    let hosts: Vec<HostSpec> = hosts_str
        .split(',')
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .map(|h| HostSpec {
            addresses: vec![h.clone()],
            name: h,
        })
        .collect();

    if hosts.is_empty() {
        return Err(ConnectorError {
            message: "No hosts provided in config".into(),
            stderr: String::new(),
            exit_code: None,
        });
    }

    Ok(hosts)
}

// Narrow the host list to what a host-scoped sync asked for.
//
// The scope arrives in the config (application::sync puts `scope` and `target`
// there for every connector). This connector used to ignore it and read only
// `hosts`/`hosts_spec`, so a `POST /sync?host=one-box` opened an SSH session to
// every host in the datacenter and then kept a single one — the cost of a full
// gather for one host's worth of data.
//
// Group scope is deliberately not narrowed here: HostSpec carries a name and
// addresses, not group membership, so this connector has no way to tell which
// hosts belong to a group. A group-scoped sync still gathers everything and
// lets the cache apply the group slice.
fn narrow_to_scope(
    hosts: Vec<HostSpec>,
    config: &HashMap<String, String>,
) -> Result<Vec<HostSpec>, ConnectorError> {
    if config.get("scope").map(String::as_str) != Some("host") {
        return Ok(hosts);
    }

    let target = config.get("target").map(String::as_str).unwrap_or_default();
    let wanted: Vec<&str> = target
        .split(',')
        .map(|h| h.trim())
        .filter(|h| !h.is_empty())
        .collect();

    let narrowed: Vec<HostSpec> = hosts
        .into_iter()
        .filter(|h| wanted.contains(&h.name.as_str()))
        .collect();

    // Naming a host this source does not know about is a configuration or
    // consumer mistake, and gathering nothing would report a bland success.
    // The message names what was asked for, because the usual cause is a
    // hostname that differs between the inventory and the caller.
    if narrowed.is_empty() {
        return Err(ConnectorError {
            message: format!(
                "host scope '{}' matched none of this source's hosts",
                target
            ),
            stderr: String::new(),
            exit_code: None,
        });
    }

    Ok(narrowed)
}

// What one sync runs on every host, decided once from the connector's
// location (ports::connector::SSH_LOCATION_CONFIG_KEY):
// - host: every file the path matches there (one path matches itself) is
//   run if executable, read if not, and becomes a fact named after it
// - instance: the script file here, streamed to the host's interpreter
// - absent: the connector's own script, streamed the same way
struct Plan {
    command: String,
    // Written to the remote command's standard input, then closed.
    stdin: Option<Vec<u8>>,
    // Output is a stream of facts files (parse_facts_output), not one JSON.
    facts: bool,
    // For the log line.
    what: &'static str,
}

async fn plan(
    script_path: &str,
    args: &[String],
    config: &HashMap<String, String>,
) -> Result<Plan, ConnectorError> {
    let fail = |message: String| ConnectorError {
        message,
        stderr: String::new(),
        exit_code: None,
    };
    match config
        .get(crate::ports::connector::SSH_LOCATION_CONFIG_KEY)
        .map(String::as_str)
    {
        Some("host") => Ok(Plan {
            command: facts_command(script_path, args),
            stdin: None,
            facts: true,
            what: "files on each host",
        }),
        Some("instance") => {
            // Read at every sync, like a script connector's file: a push to
            // the project is live at the next run, no restart.
            let script = tokio::fs::read(script_path)
                .await
                .map_err(|e| fail(format!("Cannot read ssh script '{script_path}': {e}")))?;
            Ok(Plan {
                command: stream_command(SCRIPT_FILE_NAME, &script, args)
                    .map_err(|e| fail(format!("ssh script '{script_path}': {e}")))?,
                stdin: Some(script),
                facts: false,
                what: "a script streamed to each host",
            })
        }
        _ => {
            // Written in the item: the same as a file from here, without
            // the file.
            let script = script_path.as_bytes().to_vec();
            Ok(Plan {
                command: stream_command(SCRIPT_FILE_NAME, &script, args)
                    .map_err(|e| fail(format!("the connector's script: {e}")))?,
                stdin: Some(script),
                facts: false,
                what: "the connector's script, streamed to each host",
            })
        }
    }
}

// Every file matching `pattern` on the host (a plain path matches itself),
// the way Ansible reads local facts: an executable is run and its output
// used (with the connector's script_args, quoted), anything else is read. Each file is announced by a record separator (0x1e, which neither
// JSON nor INI carries) and its name without the extension, so a file that
// is not valid JSON spoils only its own fact. The pattern goes in unquoted,
// so the remote shell expands it; Connector::errors allowed only characters
// that shell reads as a path or a pattern.
fn facts_command(pattern: &str, args: &[String]) -> String {
    under_sh(
        &format!(
            r#"for f in {pattern}; do [ -f "$f" ] || continue; n=${{f##*/}}; m=${{n%.*}}; [ -n "$m" ] && n=$m; printf "\036%s\n" "$n"; if [ -x "$f" ]; then "$f" "$@" </dev/null 2>/dev/null; else cat "$f"; fi; echo; done"#
        ),
        args,
    )
}

// What one sync does on every host, whichever address answers.
struct Gather {
    // Its address is empty: each attempt fills in the one it dials.
    endpoint: Endpoint,
    // How long one address gets, for connecting AND running the command.
    limit: Duration,
    command: String,
    stdin: Option<Vec<u8>>,
}

impl Gather {
    // What the command printed on this host; None when it could not be
    // gathered, with the reason logged.
    //
    // Each candidate address is tried in order. A CONNECTION failure (timeout,
    // refused, DNS) moves to the next one; a refused key or sign-in does not,
    // since it is the same server answering. Nor does anything after that: the
    // command was sent, the host may be running it, and another address of the
    // same host would run it twice.
    //
    // The loop is here and not `Session::connect_first`, whose limit covers
    // only the connection: ssh_connect_timeout_seconds covers the command too,
    // and every failed attempt has its own line in the log.
    async fn host(&self, spec: &HostSpec) -> Option<String> {
        let started = Instant::now();
        let timeout_secs = self.limit.as_secs();
        for (attempt, address) in spec.addresses.iter().enumerate() {
            let deadline = Instant::now() + self.limit;
            let endpoint = Endpoint {
                address: address.clone(),
                ..self.endpoint.clone()
            };
            let session = match timeout_at(deadline, Session::connect(&endpoint, None)).await {
                Ok(Ok(session)) => session,
                Ok(Err(ConnectError::Unreachable(e))) => {
                    warn!(host = %spec.name, address = %address, attempt = attempt + 1, error = %e, "SSH connection failed");
                    continue;
                }
                Ok(Err(e)) => {
                    warn!(host = %spec.name, address = %address, error = %e, "SSH sign-in failed");
                    return None;
                }
                Err(_elapsed) => {
                    warn!(host = %spec.name, address = %address, attempt = attempt + 1, timeout_secs, "SSH connection timed out");
                    continue;
                }
            };
            return match timeout_at(deadline, self.run(&session, address)).await {
                Ok(Ok(output)) => {
                    debug!(
                        host = %spec.name,
                        address = %address,
                        duration_ms = started.elapsed().as_millis() as u64,
                        "Gathered successfully"
                    );
                    Some(output)
                }
                Ok(Err(e)) => {
                    warn!(host = %spec.name, address = %address, error = %e, "SSH execution failed");
                    None
                }
                Err(_elapsed) => {
                    warn!(host = %spec.name, address = %address, timeout_secs, "SSH execution timed out");
                    None
                }
            };
        }
        None
    }

    // Runs the command on a session and reads it to its end.
    //
    // stdout is kept whole, since it is the data. `Running::finish` would do,
    // but it has one limit for both outputs, and of stderr only the end is
    // worth keeping.
    async fn run(&self, session: &Session, address: &str) -> Result<String, String> {
        let mut running = session
            .start(&self.command, self.stdin.clone())
            .await
            .map_err(|e| format!("Exec on {address} failed: {e}"))?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        // The last piece is always an End. Without one nothing is known about
        // the command, which is what Lost means.
        let mut end = End::Lost;
        while let Some(piece) = running.next().await {
            match piece {
                Piece::Stdout(data) => stdout.extend_from_slice(&data),
                Piece::Stderr(data) => {
                    stderr.extend_from_slice(&data);
                    let excess = stderr.len().saturating_sub(STDERR_KEPT);
                    stderr.drain(..excess);
                }
                Piece::End(how) => end = how,
            }
        }
        finish_host_output(stdout, &stderr, end, address)
    }
}

// What a finished command amounts to. Separated from the reading so the rule
// can be tested without an SSH server.
//
// Whether it is a success depends on how it ended, never on stderr: a script
// that warns there and exits with 0 has gathered. What it wrote there is in
// the error of one that failed, and in the log at DEBUG otherwise.
fn finish_host_output(
    stdout: Vec<u8>,
    stderr: &[u8],
    end: End,
    host: &str,
) -> Result<String, String> {
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.trim();
    let failed = match end {
        End::Code(0) => None,
        End::Code(status) => Some(format!("Command on {host} exited with status {status}")),
        // The output may be cut anywhere, and half of it can still read as
        // facts: a host with a part of its data, and nothing that says so.
        End::Lost => Some(format!(
            "Connection to {host} was lost before the command ended"
        )),
        End::Refused => Some(format!("{host} refused to run the command")),
        // Some servers never say how a command ended. That was a success
        // before this was checked properly, and newly failing every host on
        // such a server would be worse than believing it: the channel was
        // closed in order, so the output is whole.
        End::NoStatus => None,
        // Counted as a success too, as it has always been, but said aloud:
        // the output of a killed command may not be all of it.
        End::Signal(signal) => {
            warn!(host = %host, signal = %signal, "the command was ended by a signal, its output may be incomplete");
            None
        }
    };
    match failed {
        // {:?} keeps it on one line of the log, whatever it holds
        Some(why) if !stderr.is_empty() => Err(format!("{why}, stderr: {stderr:?}")),
        Some(why) => Err(why),
        None => {
            if !stderr.is_empty() {
                debug!(host = %host, stderr = ?stderr, "the command wrote to stderr");
            }
            Ok(String::from_utf8_lossy(&stdout).into_owned())
        }
    }
}

// The facts files one host printed (facts_command): each one becomes a
// fact named after its file. JSON first, then INI (a section is an object of
// strings, keys lowercased, as Ansible's configparser reads them); a file
// that is neither becomes the same error string Ansible would put there,
// rather than dropping the host.
fn parse_facts_output(output: &str) -> HostVars {
    let mut vars = HashMap::new();
    for record in output.split('\u{1e}').skip(1) {
        let (name, content) = record.split_once('\n').unwrap_or((record, ""));
        if name.is_empty() {
            continue;
        }
        vars.insert(name.to_string(), parse_fact(content.trim()));
    }
    vars
}

fn parse_fact(content: &str) -> serde_json::Value {
    if let Ok(value) = serde_json::from_str(content) {
        return value;
    }
    parse_ini(content).unwrap_or_else(|| {
        serde_json::Value::String("error loading fact - please check content".to_string())
    })
}

fn parse_ini(content: &str) -> Option<serde_json::Value> {
    let mut sections = serde_json::Map::new();
    let mut current: Option<String> = None;
    for line in content.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            current = Some(section.trim().to_string());
            sections
                .entry(section.trim().to_string())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            continue;
        }
        // A key before any section, or a line that is not `key = value`:
        // not INI.
        let section = current.as_ref()?;
        let (key, value) = line.split_once(['=', ':'])?;
        if let Some(serde_json::Value::Object(map)) = sections.get_mut(section) {
            map.insert(
                key.trim().to_lowercase(),
                serde_json::Value::String(value.trim().to_string()),
            );
        }
    }
    (!sections.is_empty()).then_some(serde_json::Value::Object(sections))
}

fn parse_host_output(output: &str, host: &str) -> HostVars {
    match serde_json::from_str::<HostVars>(output) {
        Ok(vars) => vars,
        Err(e) => {
            warn!(host = %host, error = %e, "Failed to parse host output as JSON, storing as raw");
            let mut vars = HashMap::new();
            vars.insert(
                "raw_output".to_string(),
                serde_json::Value::String(output.to_string()),
            );
            vars.insert(
                "parse_error".to_string(),
                serde_json::Value::String(e.to_string()),
            );
            vars
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn parse_hosts_splits_trims_and_drops_empties() {
        let cfg = config(&[("hosts", " a.example , b.example ,, c.example ")]);
        let hosts = parse_hosts(&cfg).unwrap();
        let names: Vec<&str> = hosts.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, vec!["a.example", "b.example", "c.example"]);
        // static form: each host's only candidate is its own name
        assert_eq!(hosts[0].addresses, vec!["a.example".to_string()]);
    }

    #[test]
    fn parse_hosts_spec_json_takes_precedence() {
        let cfg = config(&[
            ("hosts", "ignored.example"),
            (
                "hosts_spec",
                r#"[{"name": "web01.example.com", "addresses": ["10.0.0.1", "web01.example.com"]}]"#,
            ),
        ]);
        let hosts = parse_hosts(&cfg).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].name, "web01.example.com");
        assert_eq!(
            hosts[0].addresses,
            vec!["10.0.0.1".to_string(), "web01.example.com".to_string()]
        );
    }

    #[test]
    fn parse_hosts_spec_invalid_json_is_an_error() {
        let cfg = config(&[("hosts_spec", "not json")]);
        assert!(
            parse_hosts(&cfg)
                .unwrap_err()
                .message
                .contains("hosts_spec")
        );
    }

    #[test]
    fn parse_hosts_errors_when_missing() {
        let err = parse_hosts(&config(&[])).unwrap_err();
        assert!(err.message.contains("requires 'hosts'"));
    }

    #[test]
    fn parse_hosts_errors_when_only_separators() {
        let err = parse_hosts(&config(&[("hosts", " , , ")])).unwrap_err();
        assert!(err.message.contains("No hosts"));
    }

    fn spec(name: &str) -> HostSpec {
        HostSpec {
            name: name.to_string(),
            addresses: vec![name.to_string()],
        }
    }

    #[test]
    fn narrow_to_scope_is_a_passthrough_without_host_scope() {
        let hosts = vec![spec("a.example"), spec("b.example")];
        // no scope at all
        assert_eq!(
            narrow_to_scope(hosts.clone(), &config(&[])).unwrap().len(),
            2
        );
        // a group scope is NOT narrowed here — HostSpec has no group membership
        let group = config(&[("scope", "group"), ("target", "web")]);
        assert_eq!(narrow_to_scope(hosts, &group).unwrap().len(), 2);
    }

    #[test]
    fn narrow_to_scope_keeps_only_the_targeted_host() {
        let hosts = vec![spec("a.example"), spec("b.example"), spec("c.example")];
        let cfg = config(&[("scope", "host"), ("target", "b.example")]);
        let narrowed = narrow_to_scope(hosts, &cfg).unwrap();
        assert_eq!(narrowed.len(), 1);
        assert_eq!(narrowed[0].name, "b.example");
    }

    #[test]
    fn narrow_to_scope_accepts_a_comma_separated_target() {
        let hosts = vec![spec("a.example"), spec("b.example"), spec("c.example")];
        let cfg = config(&[("scope", "host"), ("target", " c.example , a.example ")]);
        let names: Vec<String> = narrow_to_scope(hosts, &cfg)
            .unwrap()
            .into_iter()
            .map(|h| h.name)
            .collect();
        // the source's own order is preserved, not the target's
        assert_eq!(names, vec!["a.example", "c.example"]);
    }

    #[test]
    fn narrow_to_scope_preserves_the_candidate_addresses() {
        let hosts = vec![HostSpec {
            name: "web01.example.com".to_string(),
            addresses: vec!["10.0.0.1".to_string(), "web01.example.com".to_string()],
        }];
        let cfg = config(&[("scope", "host"), ("target", "web01.example.com")]);
        let narrowed = narrow_to_scope(hosts, &cfg).unwrap();
        assert_eq!(
            narrowed[0].addresses,
            vec!["10.0.0.1".to_string(), "web01.example.com".to_string()]
        );
    }

    #[test]
    fn narrow_to_scope_errors_when_the_target_is_unknown() {
        let hosts = vec![spec("a.example")];
        let cfg = config(&[("scope", "host"), ("target", "ghost.example")]);
        let err = narrow_to_scope(hosts, &cfg).unwrap_err();
        assert!(err.message.contains("ghost.example"), "{}", err.message);
        assert!(err.message.contains("matched none"), "{}", err.message);
    }

    // One finished command, without anything on stderr.
    fn finished(stdout: &[u8], end: End) -> Result<String, String> {
        finish_host_output(stdout.to_vec(), b"", end, "web01.example")
    }

    #[test]
    fn a_zero_exit_status_yields_the_output() {
        assert_eq!(finished(b"{\"a\": 1}", End::Code(0)).unwrap(), "{\"a\": 1}");
    }

    // The bug this rule exists for: the command failed, but it had written
    // something first. That output used to be returned and stored as the host's
    // facts, so a broken command became a host described by its own error text.
    #[test]
    fn a_failed_command_is_an_error_even_when_it_produced_output() {
        let error = finished(b"bash: /etc/ansible/facts.d: No such file", End::Code(127))
            .expect_err("a non-zero exit status must fail the host");
        assert_eq!(error, "Command on web01.example exited with status 127");
    }

    // The same for a connection that was cut: what had arrived is not the
    // host's data, even when it happens to be valid.
    #[test]
    fn a_lost_connection_and_a_refused_command_are_errors() {
        let lost = finished(b"{\"a\": 1}", End::Lost).unwrap_err();
        assert!(lost.contains("web01.example was lost"), "{lost}");
        let refused = finished(b"", End::Refused).unwrap_err();
        assert!(refused.contains("refused to run"), "{refused}");
    }

    // Some servers never send an exit status. Failing every host on one of those
    // would be a worse bug than the one this check fixes. A signal has always
    // counted the same.
    #[test]
    fn no_reported_exit_status_is_not_a_failure() {
        for end in [End::NoStatus, End::Signal("KILL".to_string())] {
            assert_eq!(finished(b"{\"a\": 1}", end).unwrap(), "{\"a\": 1}");
        }
    }

    // stderr explains a failure and never makes one.
    #[test]
    fn stderr_is_in_the_error_and_does_not_decide() {
        let with_stderr =
            |end| finish_host_output(b"{}".to_vec(), b"no such\nfile\n", end, "web01.example");
        assert_eq!(with_stderr(End::Code(0)).unwrap(), "{}");
        assert_eq!(
            with_stderr(End::Code(1)).unwrap_err(),
            r#"Command on web01.example exited with status 1, stderr: "no such\nfile""#
        );
    }

    #[test]
    fn output_that_is_not_utf8_is_kept_lossily_rather_than_failing() {
        assert!(finished(&[0x7b, 0xff, 0x7d], End::Code(0)).is_ok());
    }

    #[test]
    fn parse_host_output_parses_valid_json() {
        let vars = parse_host_output(r#"{"os": "linux", "cpus": 4}"#, "h1");
        assert_eq!(vars.get("os").unwrap(), "linux");
        assert_eq!(vars.get("cpus").unwrap(), 4);
    }

    #[test]
    fn parse_host_output_falls_back_to_raw_on_invalid_json() {
        let vars = parse_host_output("not json", "h1");
        assert_eq!(vars.get("raw_output").unwrap(), "not json");
        assert!(vars.contains_key("parse_error"));
    }

    #[test]
    fn facts_files_become_facts_named_after_their_file() {
        let output = "\u{1e}osinfo\n{\"id\": \"rhel\"}\n\n\u{1e}rack\n[location]\nRow = 4\n# comment\nslot: 12\n\n\u{1e}broken\nnot json or ini\n";
        let vars = parse_facts_output(output);
        assert_eq!(vars["osinfo"], serde_json::json!({"id": "rhel"}));
        // INI as Ansible reads it: sections of strings, keys lowercased.
        assert_eq!(
            vars["rack"],
            serde_json::json!({"location": {"row": "4", "slot": "12"}})
        );
        // One bad file spoils only its own fact.
        assert_eq!(vars["broken"], "error loading fact - please check content");
        assert_eq!(vars.len(), 3);
    }

    // Runs a remote command as an ssh server would, here: through /bin/sh
    // (standing in for the login shell), with `stdin` on its standard input
    // and temporary files under `tmp`. A `path` replaces the PATH.
    fn run_remote(
        command: &str,
        stdin: &[u8],
        tmp: &std::path::Path,
        path: Option<&std::path::Path>,
    ) -> (i32, String) {
        use std::io::Write;
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(command)
            .env("TMPDIR", tmp)
            .env("SHELL", "/bin/sh")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        if let Some(path) = path {
            cmd.env("PATH", path);
        }
        let mut child = cmd.spawn().unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let output = child.wait_with_output().unwrap();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )
    }

    #[test]
    fn a_host_without_mktemp_still_runs_the_script() {
        let tmp = tempfile::tempdir().unwrap();
        // A PATH with what the command needs, but no mktemp.
        let bin = tempfile::tempdir().unwrap();
        for tool in ["cat", "wc", "tr", "find", "id", "rm", "sh"] {
            let found = ["/usr/bin", "/bin"]
                .iter()
                .map(|d| std::path::Path::new(d).join(tool))
                .find(|p| p.exists())
                .unwrap();
            std::os::unix::fs::symlink(found, bin.path().join(tool)).unwrap();
        }
        let script = b"echo ran\n";
        let command = stream_command(SCRIPT_FILE_NAME, script, &[]).unwrap();
        let (code, out) = run_remote(&command, script, tmp.path(), Some(bin.path()));
        assert_eq!((code, out.as_str()), (0, "ran\n"));
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_day_old_leftover_is_removed_and_a_fresh_one_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("unified-api.stale1");
        let fresh = tmp.path().join("unified-api.running");
        std::fs::write(&old, "x").unwrap();
        std::fs::write(&fresh, "x").unwrap();
        let two_days = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86400);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(two_days)
            .unwrap();
        let script = b"echo ok\n";
        let (code, _) = run_remote(
            &stream_command(SCRIPT_FILE_NAME, script, &[]).unwrap(),
            script,
            tmp.path(),
            None,
        );
        assert_eq!(code, 0);
        assert!(!old.exists(), "a day-old leftover goes");
        assert!(fresh.exists(), "a run still going keeps its file");
    }

    #[test]
    fn the_facts_command_reads_every_matching_file() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("owner.fact"), "{\"team\": \"a\"}\n").unwrap();
        std::fs::write(dir.path().join(".local.fact"), "{\"x\": 1}\n").unwrap();
        std::fs::write(dir.path().join("README"), "not a fact\n").unwrap();
        // An executable fact gets the arguments, and an empty standard input.
        let exe = dir.path().join("args.fact");
        std::fs::write(
            &exe,
            "#!/bin/sh\ncat\nprintf '{\"args\": \"%s\"}\\n' \"$*\"\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let pattern = format!("{}/*.fact", dir.path().display());
        let (_, output) = run_remote(
            &facts_command(&pattern, &["--json".into()]),
            b"",
            tmp.path(),
            None,
        );
        let facts = parse_facts_output(&output);
        assert_eq!(facts["owner"], serde_json::json!({"team": "a"}));
        assert_eq!(facts["args"], serde_json::json!({"args": "--json"}));
        assert!(!facts.contains_key("README"));
        // A pattern skips dotfiles, as Ansible's glob does; named outright,
        // one whose name is only an extension keeps its name.
        assert!(!facts.contains_key(".local"));
        let local = format!("{}/.local.fact", dir.path().display());
        let (_, output) = run_remote(&facts_command(&local, &[]), b"", tmp.path(), None);
        let named = parse_facts_output(&output);
        assert_eq!(named[".local"], serde_json::json!({"x": 1}));
    }
}
