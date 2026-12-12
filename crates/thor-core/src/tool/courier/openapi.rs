//! Import an OpenAPI 3 document (the format ChatGPT Actions use) as a
//! courier service: one route per operation.

use super::manifest::{Auth, Route, Service};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const METHODS: &[&str] = &["get", "post", "put", "patch", "delete", "head"];
/// How deep `$ref`s are followed (a schema that refers to itself stops here).
const DEPTH: usize = 12;

/// `v` with every `$ref` into the same document replaced by what it names.
fn resolve(doc: &Value, v: &Value, depth: usize) -> Value {
    match v {
        Value::Object(o) => {
            if let Some(target) = o.get("$ref").and_then(Value::as_str) {
                return match target.strip_prefix('#').and_then(|p| doc.pointer(p)) {
                    Some(found) if depth > 0 => resolve(doc, found, depth - 1),
                    _ => json!({}),
                };
            }
            Value::Object(o.iter().map(|(k, x)| (k.clone(), resolve(doc, x, depth))).collect())
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| resolve(doc, x, depth)).collect()),
        other => other.clone(),
    }
}

fn slug(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    let mut out = String::new();
    for c in s.trim_matches('_').chars() {
        if !(c == '_' && out.ends_with('_')) {
            out.push(c);
        }
    }
    out
}

fn first_line(s: &str, max: usize) -> String {
    let l = s.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim();
    if l.chars().count() > max { format!("{}…", l.chars().take(max - 1).collect::<String>()) } else { l.to_owned() }
}

/// The service an OpenAPI document describes, and notes about what could
/// not be carried over. `key` names the key the service's credential is
/// read from (`${key:<key>}`); `base` overrides the document's server.
pub fn import(doc: &Value, key: &str, base: Option<&str>) -> Result<(Service, Vec<String>), String> {
    if doc["openapi"].as_str().is_none_or(|v| !v.starts_with('3')) {
        return Err(match doc.get("swagger") {
            Some(_) => "this is a Swagger 2 document; convert it to OpenAPI 3 first".into(),
            None => "not an OpenAPI 3 document (no `openapi: 3.x` field)".into(),
        });
    }
    let mut notes = Vec::new();
    let base = match base.or(doc["servers"][0]["url"].as_str()) {
        Some(b) if b.starts_with("http://") || b.starts_with("https://") => b.trim_end_matches('/').to_owned(),
        Some(b) => return Err(format!("the server URL `{b}` is not absolute; pass --base https://…")),
        None => return Err("the document names no server; pass --base https://…".into()),
    };

    let mut auth = None;
    let schemes = doc["components"]["securitySchemes"].as_object().cloned().unwrap_or_default();
    for (name, s) in &schemes {
        let s = resolve(doc, s, DEPTH);
        let mapped = match (s["type"].as_str(), s["scheme"].as_str().map(str::to_ascii_lowercase).as_deref(), s["in"].as_str()) {
            (Some("http"), Some("bearer"), _) => Some(Auth { header: "Authorization".into(), value: format!("Bearer ${{key:{key}}}") }),
            (Some("apiKey"), _, Some("header")) => s["name"].as_str().map(|h| Auth { header: h.to_owned(), value: format!("${{key:{key}}}") }),
            _ => None,
        };
        match (mapped, &auth) {
            (Some(a), None) => {
                notes.push(format!("credential: header {} from the key `{key}` · save it with `thor auth set {key}`", a.header));
                auth = Some(a);
            }
            (Some(_), Some(_)) => notes.push(format!("security scheme `{name}` skipped: one credential per service")),
            (None, _) => notes.push(format!("security scheme `{name}` ({}) is not carried over; add the header by hand", s["type"].as_str().unwrap_or("?"))),
        }
    }

    let mut routes = Vec::new();
    let mut ids = std::collections::HashSet::new();
    for (path, item) in doc["paths"].as_object().into_iter().flatten() {
        let item = resolve(doc, item, DEPTH);
        for method in METHODS {
            let Some(op) = item.get(*method).filter(|o| o.is_object()) else { continue };
            let mut id = match op["operationId"].as_str().map(slug) {
                Some(id) if !id.is_empty() => id,
                _ => slug(&format!("{method}_{path}")),
            };
            if !ids.insert(id.clone()) {
                id = slug(&format!("{id}_{method}_{}", ids.len()));
                ids.insert(id.clone());
            }
            // Query parameters of the path and of the operation, as one object schema.
            let mut props = Map::new();
            let mut required = Vec::new();
            let params = item["parameters"].as_array().into_iter().flatten().chain(op["parameters"].as_array().into_iter().flatten());
            for p in params {
                let Some(name) = p["name"].as_str() else { continue };
                match p["in"].as_str() {
                    Some("query") => {
                        let mut schema = p.get("schema").cloned().unwrap_or_else(|| json!({"type": "string"}));
                        if let (Some(d), Some(o)) = (p["description"].as_str(), schema.as_object_mut()) {
                            o.entry("description").or_insert_with(|| json!(first_line(d, 200)));
                        }
                        props.insert(name.to_owned(), schema);
                        if p["required"].as_bool() == Some(true) {
                            required.push(json!(name));
                        }
                    }
                    Some("header") => notes.push(format!("{id}: header parameter `{name}` is not carried over")),
                    _ => {}
                }
            }
            let query_schema = (!props.is_empty()).then(|| json!({"type": "object", "properties": props, "required": required}));
            let body = &op["requestBody"]["content"];
            let body_schema = body["application/json"]["schema"].as_object().map(|s| Value::Object(s.clone()));
            if body_schema.is_none() && body.as_object().is_some_and(|c| !c.is_empty()) {
                notes.push(format!("{id}: its body is not JSON; send it as a string"));
            }
            let description = op["summary"].as_str().or(op["description"].as_str()).map(|d| first_line(d, 300)).unwrap_or_default();
            routes.push(Route { id, method: method.to_ascii_uppercase(), path: path.clone(), description, query_schema, body_schema });
        }
    }
    if routes.is_empty() {
        return Err("the document has no operations".into());
    }
    Ok((Service { base, auth, headers: BTreeMap::new(), routes }, notes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> Value {
        json!({
            "openapi": "3.1.0",
            "servers": [{"url": "https://api.example.com/v1/"}],
            "components": {
                "securitySchemes": {"key": {"type": "http", "scheme": "bearer"}, "oauth": {"type": "oauth2"}},
                "schemas": {
                    "Pet": {"type": "object", "properties": {"name": {"type": "string"}, "friend": {"$ref": "#/components/schemas/Pet"}}, "required": ["name"]}
                },
                "parameters": {"Limit": {"name": "limit", "in": "query", "schema": {"type": "integer"}, "description": "How many."}}
            },
            "paths": {
                "/pets": {
                    "parameters": [{"$ref": "#/components/parameters/Limit"}],
                    "get": {"operationId": "listPets", "summary": "List pets.", "parameters": [
                        {"name": "tag", "in": "query", "required": true, "schema": {"type": "string"}},
                        {"name": "X-Trace", "in": "header"}]},
                    "post": {"operationId": "create pet!", "description": "Add a pet.\nMore.", "requestBody": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/Pet"}}}}}
                },
                "/pets/{id}": {
                    "delete": {"summary": "Remove one."},
                    "put": {"operationId": "listPets", "requestBody": {"content": {"text/plain": {}}}}
                }
            }
        })
    }

    #[test]
    fn imports_operations_parameters_bodies_and_the_credential() {
        let (s, notes) = import(&doc(), "petstore", None).unwrap();
        assert_eq!(s.base, "https://api.example.com/v1");
        assert_eq!(s.auth, Some(Auth { header: "Authorization".into(), value: "Bearer ${key:petstore}".into() }));
        let by: BTreeMap<&str, &Route> = s.routes.iter().map(|r| (r.id.as_str(), r)).collect();
        let list = by["listPets"];
        assert_eq!((list.method.as_str(), list.path.as_str(), list.description.as_str()), ("GET", "/pets", "List pets."));
        let q = list.query_schema.as_ref().unwrap();
        assert_eq!(q["required"], json!(["tag"]));
        assert_eq!(q["properties"]["limit"], json!({"type": "integer", "description": "How many."}));
        let create = by["create_pet"];
        assert_eq!((create.method.as_str(), create.description.as_str()), ("POST", "Add a pet."));
        let body = create.body_schema.as_ref().unwrap();
        assert_eq!(body["required"], json!(["name"]));
        assert_eq!(body["properties"]["friend"]["properties"]["name"]["type"], "string", "references are resolved");
        assert!(!body.to_string().contains("$ref"), "a schema that refers to itself ends");
        // No operationId: named after the method and path. A repeated one is made unique.
        assert!(by.contains_key("delete_pets_id"), "{:?}", by.keys());
        assert_eq!(s.routes.iter().filter(|r| r.id == "listPets").count(), 1);
        assert_eq!(s.routes.len(), 4);
        let all = notes.join("\n");
        assert!(all.contains("thor auth set petstore") && all.contains("`oauth` (oauth2) is not carried over"), "{all}");
        assert!(all.contains("header parameter `X-Trace`") && all.contains("its body is not JSON"), "{all}");
        // What it makes is a valid manifest.
        let m = super::super::Manifest { services: [("petstore".to_owned(), s)].into(), ..Default::default() };
        m.check().unwrap();
        super::super::Manifest::from_toml(&m.to_toml().unwrap()).unwrap();
    }

    #[test]
    fn says_what_it_cannot_import() {
        assert!(import(&json!({"swagger": "2.0"}), "x", None).unwrap_err().contains("Swagger 2"));
        assert!(import(&json!({"hello": 1}), "x", None).unwrap_err().contains("not an OpenAPI 3"));
        let mut d = doc();
        d["servers"] = json!([{"url": "/v1"}]);
        assert!(import(&d, "x", None).unwrap_err().contains("--base"));
        assert_eq!(import(&d, "x", Some("https://real.example.com/")).unwrap().0.base, "https://real.example.com");
        d["paths"] = json!({});
        assert!(import(&d, "x", Some("https://real.example.com")).unwrap_err().contains("no operations"));
    }
}
