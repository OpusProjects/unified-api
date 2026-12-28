// Credential and CredentialType live in secrets-rs (the crate every
// secrets adapter reads them from, shared with unified-gitops); this module
// re-exports them so the rest of the service keeps naming
// `crate::domain::credential::Credential`.
pub use secrets_rs::credential::{Credential, CredentialType, delivery_id, ids_where};

// What this service checks about a credential when it loads its
// configuration: what secrets-rs refuses for any service, and the deprecated
// forms only this one still reads. A trait because Credential is a type from
// another crate: Rust only lets a crate add inherent methods to its own types,
// so the service's rules arrive as an extension trait instead — bring
// `CredentialRules` into scope and `credential.errors(id)` works as before.
pub trait CredentialRules {
    fn errors(&self, id: &str) -> Vec<String>;
    fn deprecation(&self, id: &str) -> Option<String>;
}

impl CredentialRules for Credential {
    // What the item says that cannot mean anything: two env forms at once, or
    // secret_keys with nowhere to read them from.
    fn errors(&self, id: &str) -> Vec<String> {
        let mut errors = self.connection_errors(id);
        if self.credential_type == CredentialType::Vault {
            return errors;
        }
        if !self.env_vars.is_empty() && self.env_prefix.is_some() {
            errors.push(format!(
                "Credential '{id}' sets both env_vars and env_prefix — keep env_vars, \
                 which names each variable in full"
            ));
        }
        errors.extend(self.one_place_errors(id));
        errors
    }

    // The deprecated env form, and the env_vars that replace it, written out.
    fn deprecation(&self, id: &str) -> Option<String> {
        if self.vault_path.is_some() && self.vault.is_none() {
            return Some(format!(
                "credential '{id}': a vault_path without `vault:` reads from config.yaml's \
                 secrets.vault, which is deprecated and will be refused in a later release; \
                 declare the Vault as a `type: vault` credential and write vault: <its name>"
            ));
        }
        let prefix = self.env_prefix.as_ref()?;
        if self.vault_path.is_some() || !self.env_vars.is_empty() {
            return None;
        }
        let mut pairs: Vec<String> = self
            .secret_keys
            .iter()
            .map(|(field, suffix)| format!("{field}: {prefix}_{suffix}"))
            .collect();
        pairs.sort();
        Some(format!(
            "credential '{id}': env_prefix + secret_keys is deprecated and will be refused \
             in a later release; write env_vars: {{{}}}",
            pairs.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credential(yaml: &str) -> Credential {
        serde_saphyr::from_str(yaml).unwrap()
    }

    #[test]
    fn env_vars_are_spelled_as_the_resolver_reads_them() {
        let c = credential(
            "name: x\ntype: username_password\nenv_prefix: D42\nsecret_keys:\n  username: USER\n  password: PASS\n",
        );
        assert_eq!(c.backend(), "env");
        assert_eq!(c.env_var_names(), vec!["D42_PASS", "D42_USER"]);
        assert_eq!(
            c.deprecation("cred-d42").unwrap(),
            "credential 'cred-d42': env_prefix + secret_keys is deprecated and will be \
             refused in a later release; write env_vars: {password: D42_PASS, username: D42_USER}"
        );
    }

    #[test]
    fn env_vars_name_each_variable_in_full() {
        let c = credential(
            "name: x\ntype: username_password\nenv_vars:\n  username: D42_USER\n  password: D42_PASS\n",
        );
        assert_eq!(c.backend(), "env");
        assert_eq!(c.env_var_names(), vec!["D42_PASS", "D42_USER"]);
        assert_eq!(c.declared_fields(), vec!["password", "username"]);
        assert!(c.deprecation("cred-d42").is_none());
        assert!(c.errors("cred-d42").is_empty());
    }

    // One credential reads from one place: env_vars beside a file or a Vault
    // path used to load with one side silently never read.
    #[test]
    fn env_vars_beside_a_file_or_a_vault_path_are_refused() {
        let c = credential(
            "name: x\ntype: token\nenv_vars:\n  token: T\nsecret_file: /run/x.json\nvault_path: a/b\n",
        );
        let errors = c.errors("cred-x");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("sets vault_path beside env_vars")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("sets secret_file beside env_vars")),
            "{errors:?}"
        );
    }

    #[test]
    fn the_older_forms_read_from_one_place_too() {
        let c = credential(
            "name: x\ntype: token\nvault_path: a/b\nenv_prefix: GH\nsecret_file: /f.json\nsecret_keys:\n  token: TOKEN\n",
        );
        let errors = c.errors("cred-x");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("reads from vault_path and env_prefix and secret_file")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_vault_with_a_zero_timeout_is_refused() {
        let c = credential(
            "name: v\ntype: vault\naddress: https://v\nenv_vars:\n  token: T\ntimeout_seconds: 0\n",
        );
        assert!(
            c.errors("cred-v")
                .iter()
                .any(|e| e.contains("timeout_seconds 0"))
        );
    }

    #[test]
    fn two_env_forms_at_once_are_refused() {
        let c = credential(
            "name: x\ntype: token\nenv_vars:\n  token: GH_TOKEN\nenv_prefix: GH\nsecret_keys:\n  token: TOKEN\n",
        );
        let errors = c.errors("cred-gh");
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("both env_vars and env_prefix"));
        assert!(errors[1].contains("secret_keys beside env_vars"));
    }

    #[test]
    fn a_vault_path_wins_and_reads_no_env_vars() {
        let c = credential(
            "name: x\ntype: token\nvault_path: pcd/github\nenv_prefix: GH\nsecret_keys:\n  token: TOKEN\n",
        );
        assert_eq!(c.backend(), "vault");
        assert!(c.env_var_names().is_empty());
    }
}
