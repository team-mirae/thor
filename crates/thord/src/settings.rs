//! Defaults saved in `thor.toml`, edited from the web UI: the default
//! endpoint, and each endpoint's default model, effort and fast mode. Edits go
//! through `thor_core::setup` (comments and layout of the file are kept), then
//! the config is re-read: sessions created afterwards (here, or by `thor` and
//! `thor acp` on their next start) use the new defaults; running sessions
//! keep theirs.

use crate::{App, Shared, err};
use axum::Json;
use axum::extract::{Path as UrlPath, State as AxState};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use thor_core::config::{Config, Endpoint};
use thor_core::setup::{self, EditError};

/// One endpoint's defaults.
fn endpoint_view(e: &Endpoint) -> Value {
    json!({
        "name": e.name,
        "protocol": e.protocol,
        "base_url": e.base_url,
        "model": e.model(),
        "effort": e.effort,
        "fast": e.fast,
        "effort_levels": e.effort_levels(),
        "fast_supported": e.fast_supported(),
    })
}

/// `GET /api/settings`.
pub fn view(cfg: &Config, path: &Path) -> Value {
    json!({
        "config_path": path.display().to_string(),
        "default_endpoint": cfg.pick(None).ok().map(|e| e.name.clone()),
        "endpoints": cfg.endpoints.iter().map(endpoint_view).collect::<Vec<_>>(),
    })
}

/// A rejected edit: status and message.
type Rejected = (StatusCode, String);

fn edit_err(e: EditError) -> Rejected {
    match e {
        EditError::Missing(_) => (StatusCode::NOT_FOUND, e.to_string()),
        e => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Save `default_endpoint`; it must be a configured endpoint.
pub fn save_default(path: &Path, cfg: &Config, name: &str) -> Result<(), Rejected> {
    if cfg.endpoint(name).is_err() {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("unknown endpoint `{name}`"),
        ));
    }
    setup::set_default(path, name).map_err(edit_err)
}

/// `PUT /api/endpoints/:name`: only the fields present change. `effort:
/// null` removes the effort (the model decides).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointPatch {
    pub model: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub effort: Option<Option<String>>,
    pub fast: Option<bool>,
}

/// A field that may be null: absent is `None`, `null` is `Some(None)`.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

/// Save an endpoint's defaults. Checked against what the endpoint offers
/// (with the new model, if it changes) before anything is written.
pub fn save_endpoint(
    path: &Path,
    cfg: &Config,
    name: &str,
    patch: &EndpointPatch,
) -> Result<(), Rejected> {
    let mut ep = cfg
        .endpoint(name)
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))?
        .clone();
    if let Some(m) = &patch.model {
        let m = m.trim();
        if m.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "model is empty".into()));
        }
        ep.model = Some(m.to_owned());
    }
    if let Some(Some(e)) = &patch.effort {
        let levels = ep.effort_levels();
        if levels.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("{name} has no effort setting"),
            ));
        }
        if !levels.contains(&e.as_str()) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("effort must be one of {}", levels.join(", ")),
            ));
        }
    }
    if patch.fast == Some(true) && !ep.fast_supported() {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("{name} ({}) has no fast mode", ep.model()),
        ));
    }
    if let Some(m) = &patch.model {
        setup::set_model(path, name, m.trim()).map_err(edit_err)?;
    }
    if let Some(e) = &patch.effort {
        setup::set_effort(path, name, e.as_deref()).map_err(edit_err)?;
    }
    if let Some(f) = patch.fast {
        setup::set_fast(path, name, f).map_err(edit_err)?;
    }
    Ok(())
}

/// Re-read the config after an edit and answer with the saved settings.
fn reload(app: &App) -> Response {
    match Config::load(Some(&app.cfg_path)) {
        Ok((cfg, _)) => {
            let mut v = view(&cfg, &app.cfg_path);
            v["saved_at"] = json!(thor_core::now_rfc3339());
            *app.cfg.write().unwrap_or_else(|e| e.into_inner()) = cfg;
            Json(v).into_response()
        }
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("saved, but the config no longer loads: {e}"),
        ),
    }
}

pub async fn get_settings(AxState(app): AxState<Shared>) -> Json<Value> {
    Json(view(&app.cfg(), &app.cfg_path))
}

#[derive(Deserialize)]
pub struct SettingsBody {
    default_endpoint: String,
}

pub async fn put_settings(
    AxState(app): AxState<Shared>,
    Json(body): Json<SettingsBody>,
) -> Response {
    let saved = save_default(&app.cfg_path, &app.cfg(), &body.default_endpoint);
    match saved {
        Ok(()) => reload(&app),
        Err((code, m)) => err(code, m),
    }
}

pub async fn put_endpoint(
    AxState(app): AxState<Shared>,
    UrlPath(name): UrlPath<String>,
    Json(patch): Json<EndpointPatch>,
) -> Response {
    let saved = save_endpoint(&app.cfg_path, &app.cfg(), &name, &patch);
    match saved {
        Ok(()) => reload(&app),
        Err((code, m)) => err(code, m),
    }
}

/// `GET /api/endpoints/:name/models`: the models the endpoint offers.
pub async fn endpoint_models(
    AxState(app): AxState<Shared>,
    UrlPath(name): UrlPath<String>,
) -> Response {
    let ep = match app.cfg().endpoint(&name) {
        Ok(ep) => ep.clone(),
        Err(e) => return err(StatusCode::NOT_FOUND, e.to_string()),
    };
    match thor_core::provider::list_models(&app.http, &ep).await {
        Ok(models) => Json(json!({ "models": models })).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_toml(tag: &str, text: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "thord-settings-{tag}-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("thor.toml");
        std::fs::write(&p, text).unwrap();
        p
    }

    const TOML: &str = r#"# my config
default_endpoint = "local"

[[endpoint]]
name = "local"
base_url = "http://127.0.0.1:11434/v1"
protocol = "openai"
model = "qwen"
key_required = false

[[endpoint]]
name = "anthropic"
base_url = "https://api.anthropic.com"
protocol = "anthropic"
model = "claude-sonnet-5-5"
"#;

    fn load(p: &Path) -> Config {
        Config::load(Some(p)).unwrap().0
    }

    #[test]
    fn saves_defaults_to_thor_toml() {
        let p = temp_toml("save", TOML);
        let cfg = load(&p);
        let v = view(&cfg, &p);
        assert_eq!(v["default_endpoint"], "local");
        assert_eq!(v["endpoints"][0]["effort_levels"], json!([]));
        assert_eq!(v["endpoints"][1]["effort_levels"][0], "low");

        save_default(&p, &cfg, "anthropic").unwrap();
        let patch: EndpointPatch = serde_json::from_value(
            json!({"model": "claude-opus-5-5", "effort": "high", "fast": true}),
        )
        .unwrap();
        save_endpoint(&p, &cfg, "anthropic", &patch).unwrap();
        let cfg = load(&p);
        let v = view(&cfg, &p);
        assert_eq!(v["default_endpoint"], "anthropic");
        assert_eq!(v["endpoints"][1]["model"], "claude-opus-5-5");
        assert_eq!(v["endpoints"][1]["effort"], "high");
        assert_eq!(v["endpoints"][1]["fast"], true);
        // The user's comments survive.
        assert!(
            std::fs::read_to_string(&p)
                .unwrap()
                .starts_with("# my config")
        );

        // `effort: null` removes it; absent fields stay.
        let patch: EndpointPatch = serde_json::from_value(json!({"effort": null})).unwrap();
        save_endpoint(&p, &cfg, "anthropic", &patch).unwrap();
        let cfg = load(&p);
        assert_eq!(cfg.endpoint("anthropic").unwrap().effort, None);
        assert!(cfg.endpoint("anthropic").unwrap().fast);
        std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }

    #[test]
    fn refuses_what_the_endpoint_does_not_offer() {
        let p = temp_toml("refuse", TOML);
        let cfg = load(&p);
        let code = |r: Result<(), Rejected>| r.unwrap_err().0;
        assert_eq!(
            code(save_default(&p, &cfg, "nope")),
            StatusCode::BAD_REQUEST
        );
        let effort: EndpointPatch = serde_json::from_value(json!({"effort": "high"})).unwrap();
        assert_eq!(
            code(save_endpoint(&p, &cfg, "local", &effort)),
            StatusCode::BAD_REQUEST
        );
        let bad: EndpointPatch = serde_json::from_value(json!({"effort": "ludicrous"})).unwrap();
        assert_eq!(
            code(save_endpoint(&p, &cfg, "anthropic", &bad)),
            StatusCode::BAD_REQUEST
        );
        // Sonnet has no fast mode.
        let fast: EndpointPatch = serde_json::from_value(json!({"fast": true})).unwrap();
        assert_eq!(
            code(save_endpoint(&p, &cfg, "anthropic", &fast)),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            code(save_endpoint(&p, &cfg, "gone", &EndpointPatch::default())),
            StatusCode::NOT_FOUND
        );
        assert!(serde_json::from_value::<EndpointPatch>(json!({"colour": "red"})).is_err());
        // Nothing was written.
        assert_eq!(std::fs::read_to_string(&p).unwrap(), TOML);
        std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }
}
