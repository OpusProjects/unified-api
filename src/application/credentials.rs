use std::collections::HashMap;

use crate::domain::credential::{Credential, ids_where};
use crate::domain::ldap::LdapConfig;
use crate::domain::project::GitProject;
use crate::domain::source::Source;

// Resolves a list of credential_ids against the SecretsPort and combines
// all key-value pairs into a single HashMap, each field under two names:
// - `<id>_<field>` always (see `domain::credential::delivery_id`): `cred-vcenter-aa1`'s username is
//   `vcenter_aa1_username`, CREDENTIAL_VCENTER_AA1_USERNAME to a script, so a
//   source with one credential per site can tell them apart.
// - `<field>` only when no other of these credentials has that field. It used
//   to be every field, merged in order, and two credentials with a
//   `username` silently left the script one of them; now a shared field is
//   only reachable under its credential's id. The built-in consumers (ssh's
//   `username`, git's `token`, remote's `token`) take one credential and
//   keep reading the bare name.
//
// Receives &[String] (only the ids) and not an entire Source: it doesn't need more,
// and this way the scheduler doesn't have to fabricate a fake Source to call it.
//
// A resolution failure HALTS the use case and propagates to the caller. Previously it
// was swallowed with a warn! and continued with partial or empty credentials —
// the sync would later fail with a confusing connector error, or worse,
// "worked" without the expected authentication.
//
// It is secrets-rs's, shared with unified-gitops.
pub use secrets_rs::resolve_credentials;

// What names a credential in its configuration: the sources that pass it
// to their connector, the projects that clone with it, the directory
// login's service account, and — for a Vault — the credentials reading from
// it. Sorted, so a page and a diff of it are stable.
pub struct CredentialUsers {
    pub credentials: Vec<String>,
    pub sources: Vec<String>,
    pub projects: Vec<String>,
    pub ldap: bool,
}

pub fn users_of(
    credential_id: &str,
    credentials: &HashMap<String, Credential>,
    sources: &HashMap<String, Source>,
    projects: &HashMap<String, GitProject>,
    ldap: Option<&LdapConfig>,
) -> CredentialUsers {
    CredentialUsers {
        // A Vault's users are the credentials reading from it (their `vault:`).
        credentials: ids_where(credentials, |c| c.vault.as_deref() == Some(credential_id)),
        sources: ids_where(sources, |source| {
            source.credential_ids.iter().any(|c| c == credential_id)
        }),
        projects: ids_where(projects, |project| {
            project.credential_id() == Some(credential_id)
        }),
        ldap: ldap.is_some_and(|l| l.bind_credential == credential_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vaults_users_are_the_credentials_reading_from_it() {
        let credential = |yaml: &str| -> Credential { serde_saphyr::from_str(yaml).unwrap() };
        let credentials = HashMap::from([
            (
                "cred-vault".to_string(),
                credential("name: V\ntype: vault\naddress: https://v\nenv_vars:\n  token: T\n"),
            ),
            (
                "cred-d42".to_string(),
                credential("name: D\ntype: token\nvault: cred-vault\nvault_path: d42\n"),
            ),
        ]);
        let users = users_of(
            "cred-vault",
            &credentials,
            &HashMap::new(),
            &HashMap::new(),
            None,
        );
        assert_eq!(users.credentials, vec!["cred-d42"]);
    }
}
