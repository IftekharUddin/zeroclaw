//! Compare the inputs of a supervised model edit with the original installation.
//! A normal dirty write preserves unrelated changes. A changed endpoint or
//! selector, though, would give the next turn different behavior after restart.
use crate::schema::Config;
use crate::secrets::SecretStore;
use anyhow::{Context, Result, ensure};

impl Config {
    /// Check the persisted inputs to one direct agent selection, under the
    /// existing config writer. Do not resolve external credentials on read.
    pub async fn check_model_edit_base(&self, alias: &str, target: &str) -> Result<()> {
        ensure!(
            !self.prop_is_env_overridden(&format!("agents.{alias}.model_provider")),
            "cannot change a model selection owned by the environment"
        );
        let raw = match tokio::fs::read_to_string(&self.config_path).await {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.loaded_from.is_none() => {
                return Ok(());
            }
            Err(e) => return Err(e).context("cannot verify current model settings on disk"),
        };
        let mut source = Box::new(self.clone());
        let (alias, target) = (alias.to_owned(), target.to_owned());
        tokio::task::spawn_blocking(move || {
            let mut disk = Box::new(crate::migration::migrate_to_current(&raw)?);
            ensure!(
                disk.agent(&alias).map(|a| &a.model_provider)
                    == source.agent(&alias).map(|a| &a.model_provider),
                "agent selection changed on disk, reload before editing"
            );
            // Unwind environment injection first, then restore op:// references.
            // Compare these references literally, without executing a subprocess.
            let overrides = std::mem::take(&mut source.pre_override_snapshots);
            let external = std::mem::take(&mut source.onepassword_reference_snapshots);
            for (path, original) in overrides.into_iter().chain(external) {
                if path.starts_with("providers.models.") || path.starts_with("model_routes.") {
                    source.set_prop(&path, &original)?;
                }
            }
            let root = source.config_path.parent().context("missing config directory")?;
            let store = SecretStore::new(root, disk.secrets.encrypt);
            let decode = |text: &mut String| -> Result<()> {
                if SecretStore::is_encrypted(text) && !SecretStore::is_onepassword_ref(text) {
                    *text = store.decrypt(text)?;
                }
                Ok(())
            };
            let mut pending = vec![target];
            for route in &mut disk.model_routes {
                if let Some(value) = &mut route.api_key {
                    decode(value)?;
                }
                pending.push(route.model_provider.clone());
            }
            ensure!(serde_json::to_value(&disk.model_routes)? == serde_json::to_value(&source.model_routes)?,
                "model routes changed on disk, reload before editing");
            // Route construction also uses the target's transitive fallbacks.
            // Ignore unrelated profiles, even when they have changed on disk.
            let mut visited = std::collections::HashSet::new();
            let saved = &mut disk.providers.models;
            while let Some(key) = pending.pop() {
                let resolve = |c: &crate::providers::ModelProviders| {
                    c.find_by_name(key.trim()).map(|(family, name, _)| (family, name))
                };
                let resolved = resolve(saved);
                ensure!(resolved == resolve(&source.providers.models),
                    "provider reference changed on disk, reload before editing");
                let Some((family, name)) = resolved else {continue};
                if !visited.insert((family, name.clone())) {continue}
                let profile = saved.ensure(family, &name).context("missing provider profile")?;
                pending.extend(profile.fallback.iter().map(ToString::to_string));
                // A normal load decrypts every `#[secret]` field of the typed
                // slot. Take the list from the schema, not from a copy here.
                macro_rules! unchanged {
                    ($(($field:ident, $kind:literal, $ty:ident)),+ $(,)?) => {
                        match family {
                            $($kind => {
                                let mut stored = serde_json::to_value(saved.$field.get(&name))?;
                                let secrets = crate::schema::$ty::secret_field_terminals();
                                decode_secrets(&mut stored, &secrets, &decode)?;
                                stored == serde_json::to_value(source.providers.models.$field.get(&name))?
                            })+
                            _ => false,
                        }
                    };
                }
                ensure!(crate::for_each_model_provider_slot!(unchanged),
                    "provider settings changed on disk, reload before editing");
            }
            Ok(())
        }).await.context("checking model edit inputs")?
    }
}

/// Decode each string under the named top-level fields of one saved profile.
/// A typed slot flattens its base profile, so every `#[secret]` field is a
/// top-level key. Other fields, such as free-form provider JSON, stay literal.
fn decode_secrets(
    profile: &mut serde_json::Value,
    secrets: &[&str],
    decode: &dyn Fn(&mut String) -> Result<()>,
) -> Result<()> {
    fn strings(
        value: &mut serde_json::Value,
        decode: &dyn Fn(&mut String) -> Result<()>,
    ) -> Result<()> {
        match value {
            serde_json::Value::String(text) => decode(text),
            serde_json::Value::Array(items) => {
                items.iter_mut().try_for_each(|item| strings(item, decode))
            }
            serde_json::Value::Object(entries) => entries
                .values_mut()
                .try_for_each(|entry| strings(entry, decode)),
            _ => Ok(()),
        }
    }
    for (key, value) in profile.as_object_mut().into_iter().flatten() {
        if secrets.contains(&key.as_str()) {
            strings(value, decode)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INPUT: &str = r#"schema_version = 4
[providers.models.custom.a]
model = "enc:literal-model-name"
uri = "http://127.0.0.1:9001"
[providers.models.custom.b]
model = "test-model"
uri = "http://127.0.0.1:9002"
[agents.research]
model_provider = "custom.a"
[agents.support]
model_provider = "custom.a"
"#;

    fn committed(folder: &tempfile::TempDir, input: &str) -> Config {
        let path = folder.path().join("config.toml");
        std::fs::write(&path, input).unwrap();
        let mut cfg = crate::migration::migrate_to_current(input).unwrap();
        cfg.config_path = path.clone();
        cfg.loaded_from = Some(path);
        cfg
    }

    #[tokio::test]
    async fn guard_distinguishes_drift_from_an_unrelated_agent_edit() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = committed(&dir, INPUT);
        let changed = INPUT.replace(
            "[agents.support]\nmodel_provider = \"custom.a\"",
            "[agents.support]\nmodel_provider = \"custom.b\"",
        );
        std::fs::write(&cfg.config_path, &changed).unwrap();
        cfg.check_model_edit_base("research", "custom.b")
            .await
            .unwrap();
        assert!(
            cfg.check_model_edit_base("support", "custom.b")
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&cfg.config_path).unwrap(), changed);
        let moved = INPUT.replace("9002", "9003");
        std::fs::write(&cfg.config_path, &moved).unwrap();
        cfg.check_model_edit_base("research", "custom.a")
            .await
            .unwrap();
        assert!(
            cfg.check_model_edit_base("research", "custom.b")
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&cfg.config_path).unwrap(), moved);
    }

    #[tokio::test]
    async fn guard_refuses_a_changed_fallback_behind_the_requested_profile() {
        let dir = tempfile::tempdir().unwrap();
        let input = INPUT.replace(
            "[providers.models.custom.a]",
            "[providers.models.custom.a]\nfallback = [\"custom.b\"]",
        );
        let cfg = committed(&dir, &input);
        cfg.check_model_edit_base("research", "custom.a")
            .await
            .unwrap();
        std::fs::write(&cfg.config_path, input.replace("9002", "9012")).unwrap();
        assert!(
            cfg.check_model_edit_base("research", "custom.a")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn guard_compares_encrypted_headers_and_routes_without_external_lookups() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path(), true);
        let protected = store.encrypt("fixture").unwrap();
        let input = format!(
            r#"{INPUT}
[providers.models.custom.a.extra_headers]
X-Test = "{protected}"
[[model_routes]]
hint = "quick"
model_provider = "custom.b"
model = "test-model"
api_key = "{protected}"
"#
        );
        let mut cfg = committed(&dir, &input);
        cfg.providers
            .models
            .custom
            .get_mut("a")
            .unwrap()
            .base
            .extra_headers
            .insert("X-Test".into(), "fixture".into());
        cfg.model_routes[0].api_key = Some("fixture".into());
        cfg.check_model_edit_base("research", "custom.a")
            .await
            .unwrap();
        cfg.model_routes[0].api_key = Some("different".into());
        assert!(
            cfg.check_model_edit_base("research", "custom.b")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn guard_compares_encrypted_family_secrets_after_a_normal_load() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path(), true);
        let file = |refresh: &str, secret: &str, credit: &str| {
            let sealed = |text: &str| store.encrypt(text).unwrap();
            format!(
                r#"{INPUT}
[providers.models.qwen.oauth]
model = "test-model"
oauth_client_id = "enc:literal-client-id"
oauth_refresh_token = "{qwen}"
[providers.models.minimax.oauth]
model = "test-model"
oauth_refresh_token = "{minimax}"
[providers.models.gemini.oauth]
model = "test-model"
oauth_client_id = "{id}"
oauth_client_secret = "{secret}"
[providers.models.openrouter.credit]
model = "test-model"
api_key = "{key}"
management_api_key = "{credit}"
"#,
                qwen = sealed(refresh),
                minimax = sealed("minimax-refresh"),
                id = sealed("client-id"),
                secret = sealed(secret),
                key = sealed("inference-key"),
                credit = sealed(credit),
            )
        };
        let mut cfg = committed(&dir, &file("qwen-refresh", "client-secret", "credit-key"));
        // The daemon load decrypts every `#[secret]` field this way.
        cfg.decrypt_secrets(&store).unwrap();
        let targets = [
            "qwen.oauth",
            "minimax.oauth",
            "gemini.oauth",
            "openrouter.credit",
        ];
        for target in targets {
            cfg.check_model_edit_base("research", target).await.unwrap();
        }
        // The same credentials under fresh ciphertext are not drift.
        let resealed = file("qwen-refresh", "client-secret", "credit-key");
        std::fs::write(&cfg.config_path, resealed).unwrap();
        for target in targets {
            cfg.check_model_edit_base("research", target).await.unwrap();
        }
        for (changed, drifted) in [
            (file("rotated", "client-secret", "credit-key"), "qwen.oauth"),
            (
                file("qwen-refresh", "rotated", "credit-key"),
                "gemini.oauth",
            ),
            (
                file("qwen-refresh", "client-secret", "rotated"),
                "openrouter.credit",
            ),
        ] {
            std::fs::write(&cfg.config_path, changed).unwrap();
            for target in targets {
                let checked = cfg.check_model_edit_base("research", target).await;
                assert_eq!(checked.is_err(), target == drifted, "{target}");
            }
        }
    }

    #[tokio::test]
    async fn guard_checks_original_references_and_rejects_environment_owned_agent() {
        let dir = tempfile::tempdir().unwrap();
        let input = INPUT.replace(
            "model = \"test-model\"",
            "model = \"test-model\"\napi_key = \"op://test/fixture/key\"",
        );
        let mut cfg = committed(&dir, &input);
        let key = "providers.models.custom.b.api_key";
        cfg.onepassword_reference_snapshots
            .insert(key.into(), "op://test/fixture/key".into());
        cfg.pre_override_snapshots
            .insert(key.into(), "before-injection".into());
        cfg.set_prop(key, "injected").unwrap();
        cfg.check_model_edit_base("research", "custom.b")
            .await
            .unwrap();
        cfg.env_overridden_paths
            .insert("agents.research.model_provider".into());
        assert!(
            cfg.check_model_edit_base("research", "custom.b")
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&cfg.config_path).unwrap(), input);
    }
}
