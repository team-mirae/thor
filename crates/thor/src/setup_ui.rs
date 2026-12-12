//! `thor setup` and `thor endpoint …`: add, remove and edit endpoints in
//! `thor.toml` from inside thor, instead of hand-editing TOML.

use crate::auth_ui;
use std::path::{Path, PathBuf};
use thor_core::config::{Config, Endpoint, Protocol};
use thor_core::setup::{self, NewEndpoint, Preset, PRESETS};
use thor_core::term::Painter;

pub fn parse_protocol(s: &str) -> anyhow::Result<Protocol> {
    match s.to_ascii_lowercase().as_str() {
        "anthropic" => Ok(Protocol::Anthropic),
        "openai" => Ok(Protocol::Openai),
        _ => anyhow::bail!("unknown protocol `{s}`: use anthropic or openai"),
    }
}

/// Where edits go: `$THOR_CONFIG` if set (even before the file exists), else the
/// loaded config, else `~/.config/thor/thor.toml`. The read-only fallback
/// `/etc/thor/thord.toml` is never written.
pub fn target_path(loaded: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(env) = thor_core::config::thor_config_env() {
        return Ok(env);
    }
    match loaded {
        Some(p) if p != Path::new(thor_core::config::SYSTEM_PATH) => Ok(p.to_path_buf()),
        _ => setup::user_config_path().ok_or_else(|| anyhow::anyhow!("no home directory; set THOR_CONFIG")),
    }
}

/// Interactive: pick a provider, name it, save its key, pick a model.
/// Returns the new endpoint's name, or None if cancelled.
pub async fn wizard(p: Painter, cfg: Option<&Config>, path: &Path) -> anyhow::Result<Option<String>> {
    let labels: Vec<String> = PRESETS
        .iter()
        .map(|pr| if pr.base_url.is_empty() { pr.label.to_owned() } else { format!("{:<36} {}", pr.label, p.dim(pr.base_url)) })
        .collect();
    let Some(i) = block(|| auth_ui::pick(p, "Add a provider", &labels, 0))? else { return cancelled(p) };
    let preset: Preset = PRESETS[i];

    let base = if preset.name.is_empty() { "custom" } else { preset.name };
    let Some(name) = block(|| auth_ui::read_text(p, "Endpoint name", "users pick it by this name", &setup::free_name(cfg, base)))? else {
        return cancelled(p);
    };
    let name = name.trim().to_owned();

    let initial = if preset.base_url.is_empty() { "https://" } else { preset.base_url };
    let Some(url) = block(|| auth_ui::read_text(p, "Base URL", "http:// or https://", initial))? else { return cancelled(p) };
    let url = url.trim().trim_end_matches('/').to_owned();

    let mut ep = Endpoint::new(&name, &url, preset.protocol);
    if !preset.key_env.is_empty() {
        ep.api_key_env = Some(preset.key_env.to_owned());
    }
    ep.key_required = preset.key_required;
    // Validate early so a bad URL or name doesn't cost the user their key entry.
    check(cfg, &ep)?;

    if ep.key_required && ep.api_key().is_none() {
        let hint = format!("saved per user in ~/.local/share/thor/auth.json · or set {}", ep.key_env());
        match block(|| auth_ui::read_secret(p, &format!("API key for {name}"), &hint))? {
            Some(k) => {
                let at = thor_core::auth::set(&name, k.trim())?;
                eprintln!("{}", p.dim(&format!("  key saved in {}", at.display())));
            }
            None => eprintln!("{}", p.dim(&format!("  no key saved · add one later with thor auth set {name}"))),
        }
    }

    let model = pick_model(p, &ep, preset.model).await?;
    let Some(model) = model else { return cancelled(p) };
    let make_default = match cfg {
        None => true,
        Some(c) if c.endpoints.is_empty() => true,
        Some(_) => {
            let rows = ["Yes, make it the default".to_owned(), "No".to_owned()];
            matches!(block(|| auth_ui::pick(p, &format!("Make {name} the default endpoint?"), &rows, 1))?, Some(0))
        }
    };
    let new = NewEndpoint {
        name: name.clone(),
        base_url: url,
        protocol: preset.protocol,
        model: (!model.is_empty()).then_some(model),
        models: vec![],
        api_key_env: ep.api_key_env.clone(),
        key_required: ep.key_required,
    };
    setup::add_endpoint(path, &new, make_default)?;
    eprintln!("{}", p.dim(&format!("  added {name} to {}{}", path.display(), if make_default { " as the default" } else { "" })));
    Ok(Some(name))
}

/// Offer the endpoint's model list; fall back to typing one.
pub async fn pick_model(p: Painter, ep: &Endpoint, suggested: &str) -> anyhow::Result<Option<String>> {
    eprintln!("{}", p.dim("  fetching models…"));
    match thor_core::provider::list_models(&thor_core::http_client(), ep).await {
        Ok(mut ids) if !ids.is_empty() => {
            ids.sort();
            let start = ids.iter().position(|m| m == suggested).unwrap_or(0);
            let mut rows = ids.clone();
            rows.push(p.dim("type a model id…"));
            match block(|| auth_ui::pick(p, "Model", &rows, start))? {
                Some(i) if i < ids.len() => return Ok(Some(ids[i].clone())),
                Some(_) => {}
                None => return Ok(None),
            }
        }
        Ok(_) => {}
        Err(e) => eprintln!("{}", p.dim(&format!("  could not list models: {}", thor_core::truncate(&e.to_string(), 160)))),
    }
    let initial = if suggested.is_empty() { ep.model().to_owned() } else { suggested.to_owned() };
    Ok(block(|| auth_ui::read_text(p, "Model", "the id the endpoint expects", &initial))?.map(|m| m.trim().to_owned()))
}

/// Would this endpoint load next to the existing ones?
fn check(cfg: Option<&Config>, ep: &Endpoint) -> anyhow::Result<()> {
    if ep.name.is_empty() {
        anyhow::bail!("endpoint name must not be empty");
    }
    if !(ep.base_url.starts_with("https://") || ep.base_url.starts_with("http://")) || ep.base_url.ends_with("//") {
        anyhow::bail!("base_url must start with http:// or https://");
    }
    if cfg.is_some_and(|c| c.names().any(|n| n == ep.name)) {
        anyhow::bail!("an endpoint named `{}` already exists", ep.name);
    }
    Ok(())
}

/// Print the models an endpoint offers.
pub async fn print_models(p: Painter, ep: &Endpoint) -> anyhow::Result<()> {
    let ids = thor_core::provider::list_models(&thor_core::http_client(), ep).await?;
    if ids.is_empty() {
        eprintln!("{}", p.dim("  the endpoint listed no models"));
    }
    for id in ids {
        let mark = if id == ep.model() { "*" } else { " " };
        println!("{mark} {id}");
    }
    Ok(())
}

fn cancelled(p: Painter) -> anyhow::Result<Option<String>> {
    eprintln!("{}", p.dim("  cancelled"));
    Ok(None)
}

fn block<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_protocols() {
        assert!(matches!(parse_protocol("Anthropic").unwrap(), Protocol::Anthropic));
        assert!(matches!(parse_protocol("openai").unwrap(), Protocol::Openai));
        assert!(parse_protocol("grpc").is_err());
    }

    #[test]
    fn check_rejects_bad_urls_names_and_duplicates() {
        let cfg = Config::from_toml("[[endpoint]]\nname = \"a\"\nbase_url = \"https://x\"\nprotocol = \"openai\"\n").unwrap();
        assert!(check(Some(&cfg), &Endpoint::new("b", "https://y", Protocol::Openai)).is_ok());
        assert!(check(Some(&cfg), &Endpoint::new("a", "https://y", Protocol::Openai)).is_err());
        assert!(check(None, &Endpoint::new("b", "ftp://y", Protocol::Openai)).is_err());
        assert!(check(None, &Endpoint::new("", "https://y", Protocol::Openai)).is_err());
    }
}
