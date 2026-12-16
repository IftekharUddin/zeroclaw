//! Add a native agent without applying installation-wide onboarding defaults.
use super::*;
use crate::principal_gate::{authorize_whole_config_write, require_config_operator};
use std::io::Write;
use zeroclaw_config::schema::Config;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Proposal {
    name: String,
    personality: String,
    instructions: String,
    model_provider: String,
    risk_profile: String,
    runtime_profile: String,
    channels: Vec<String>,
}

impl Proposal {
    fn stage(&self, config: &mut Config) -> Result<(), &'static str> {
        let alias = &self.name;
        if alias.is_empty()
            || alias.len() > 64
            || !alias.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !alias
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            || alias.eq_ignore_ascii_case("default")
            || config.agents.keys().any(|a| a.eq_ignore_ascii_case(alias))
            || self.personality.trim().is_empty()
            || [&self.personality, &self.instructions].iter().any(|s| {
                s.contains('\0')
                    || s.chars().count() > zeroclaw_runtime::agent::personality::MAX_FILE_CHARS
            })
        {
            return Err("Invalid profile or unavailable agent alias");
        }
        let choices = zeroclaw_runtime::quickstart::snapshot_state(config);
        if !choices.model_providers.contains(&self.model_provider)
            || !choices.risk_profiles.contains(&self.risk_profile)
            || !choices.runtime_profiles.contains(&self.runtime_profile)
            || self.channels.iter().enumerate().any(|(i, c)| {
                !choices.unassigned_channels.contains(c) || self.channels[..i].contains(c)
            })
        {
            return Err("A selected binding is unavailable. Review settings again.");
        }
        if !zeroclaw_config::alias_refs::create_map_key_checked(config, "agents", alias)
            .map_err(|_| "Invalid agent alias")?
        {
            return Err("Agent already exists");
        }
        config.mark_dirty(&format!("agents.{alias}"));
        let channels = serde_json::to_string(&self.channels).map_err(|_| "Invalid channels")?;
        for (field, value) in [
            ("model_provider", &self.model_provider),
            ("risk_profile", &self.risk_profile),
            ("runtime_profile", &self.runtime_profile),
            ("channels", &channels),
        ] {
            config
                .set_prop_persistent(&format!("agents.{alias}.{field}"), value)
                .map_err(|_| "Invalid agent setting")?;
        }
        Ok(())
    }

    fn install(&self, dir: &std::path::Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        for (file, text) in [
            ("IDENTITY.md", &self.name),
            ("SOUL.md", &self.personality),
            ("AGENTS.md", &self.instructions),
        ] {
            if !text.trim().is_empty() {
                std::fs::File::create_new(dir.join(file))?.write_all(text.as_bytes())?;
            }
        }
        Ok(())
    }
}

pub(crate) async fn handle(
    State(state): State<AppState>,
    principal: RequestPrincipal,
    Json(proposal): Json<Proposal>,
) -> Response {
    let guard = match state.begin_config_commit().await {
        Ok(g) => g,
        Err(e) => return error_response(config_commit_admission_error(e)),
    };
    if let Err(e) = require_config_operator(&principal, &guard) {
        return e.into_response();
    }
    let authorization =
        match authorize_whole_config_write(&principal, &[Verb::Create, Verb::Update], &guard) {
            Ok(auth) => auth,
            Err(e) => return e.into_response(),
        };
    let mut working = guard.current_config();
    if let Err(message) = proposal.stage(&mut working) {
        return (StatusCode::CONFLICT, message).into_response();
    }
    let reservation = match state
        .agent_lifecycle
        .reserve_config_mutation(proposal.name.clone())
    {
        Ok(r) => r,
        Err(_) => return (StatusCode::CONFLICT, "Agent busy").into_response(),
    };
    let dir = working.agent_workspace_dir(&proposal.name);
    if dir.parent().is_none_or(
        |path| !matches!(path.symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound),
    ) {
        return (
            StatusCode::CONFLICT,
            "Existing agent data. Choose a new alias.",
        )
            .into_response();
    }
    // Finish both operations even if the browser disconnects during publication.
    let task =
        zeroclaw_runtime::live_config_authority::spawn_agent_lifecycle_job(Box::pin(async move {
            let _retained = match persist_and_swap_retaining(
                &state,
                authorization,
                working,
                guard,
                vec![reservation],
                vec![],
            )
            .await
            {
                Ok(held) => held,
                Err(response) => return response,
            };
            let installed = proposal.install(&dir).is_ok();
            Json(serde_json::json!({"alias":proposal.name,"profile_installed":installed}))
                .into_response()
        }));
    match task.await {
        Ok(response) => response,
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Check the roster before retrying",
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn proposal() -> Proposal {
        Proposal {
            name: "reviewer".into(),
            personality: "Precise".into(),
            instructions: "Check assumptions".into(),
            model_provider: "openai.fixture".into(),
            risk_profile: "safe".into(),
            runtime_profile: "small".into(),
            channels: vec![],
        }
    }
    #[test]
    fn only_new_agent_changes_and_stale_choices_fail() {
        let mut config = Config::default();
        for (path, key) in [
            ("providers.models.openai", "fixture"),
            ("risk_profiles", "safe"),
            ("runtime_profiles", "small"),
        ] {
            config.create_map_key(path, key).unwrap();
        }
        config.dirty_paths.clear();
        let mut request = proposal();
        request.channels.push("missing.owner".into());
        assert!(request.stage(&mut config).is_err());
        request.channels.clear();
        request.name = "default".into();
        assert!(request.stage(&mut config).is_err());
        assert!(config.dirty_paths.is_empty());
        proposal().stage(&mut config).unwrap();
        assert!(
            config
                .dirty_paths
                .iter()
                .all(|p| p.starts_with("agents.reviewer"))
        );
        assert!(proposal().stage(&mut config).is_err());
    }
    #[test]
    fn profile_install_never_replaces_existing_content() {
        let dir = tempfile::tempdir().unwrap();
        proposal().install(dir.path()).unwrap();
        assert!(proposal().install(dir.path()).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("SOUL.md")).unwrap(),
            "Precise"
        );
    }
}
