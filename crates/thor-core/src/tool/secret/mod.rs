//! The `secret` source: secrets of one session that the model can make and
//! use, but never read.
//!
//! The model refers to a secret by name. thor puts the value in at the last
//! moment (`${secret:name}` in written files and MCP arguments, an
//! environment variable for the shell) and takes it out of everything that
//! comes back (see [`Vault::scrub`]). There is no tool that returns a value.

pub mod generate;
pub mod vault;

pub use vault::{Info, Kept, Origin, SecretError, Vault, env_name};

use crate::events::EventKind;
use crate::tool::{CallCx, Meta, Outcome, Source, Tool};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::sync::Arc;

/// How to use a secret, told to the model whenever it gets a new one.
const HOW: &str = "Use it by reference: `${secret:NAME}` in fs.write / fs.edit content and in MCP tool arguments, or `\"secrets\": [\"NAME\"]` on a shell call to get it as the environment variable $THOR_SECRET_NAME (upper case). You cannot read the value, and it is removed from any tool output.";

/// A secret's value, on its way to the user's screen.
// No `Debug`: the value must not be logged.
pub struct Reveal {
    pub name: String,
    pub value: String,
}

/// What to say next to a revealed value.
pub const REVEAL_WARNING: &str = "Do not paste this into the message box: the model would see it.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Generate,
    Put,
    List,
    Delete,
    ShowUser,
}

struct Secret {
    meta: Meta,
    op: Op,
}

/// The secret tools.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    let name = json!({"type": "string", "description": "Name of the secret: letters, digits, _ or -"});
    let t = |id: &str, op: Op, description: &str, schema: Value| -> Arc<dyn Tool> {
        Arc::new(Secret { meta: Meta::new(id, description, schema, Source::Secret), op })
    };
    vec![
        t(
            "secret.generate",
            Op::Generate,
            "Generate a random secret (password, API key, token) and store it under a name for this session. Returns the name, length and entropy, never the value. Use it by reference: ${secret:NAME} in fs.write / fs.edit content and MCP tool arguments, or \"secrets\": [\"NAME\"] on a shell call.",
            json!({"type": "object", "properties": {
                "name": name,
                "length": {"type": "integer", "description": format!("Characters (default {})", generate::LENGTH_DEFAULT)},
                "alphabet": {"type": "string", "description": "alnum (default), alnum_symbols, hex, base64url, digits, lower, or the characters to draw from"},
                "replace": {"type": "boolean", "description": "Replace an existing secret of this name (default false)"}
            }, "required": ["name"]}),
        ),
        t(
            "secret.put",
            Op::Put,
            "Store a value you already have (e.g. a token a test server returned) as a secret of this session, so later tool output that contains it is hidden. Returns the name and length.",
            json!({"type": "object", "properties": {
                "name": name,
                "value": {"type": "string"},
                "replace": {"type": "boolean", "description": "Replace an existing secret of this name (default false)"}
            }, "required": ["name", "value"]}),
        ),
        t(
            "secret.list",
            Op::List,
            "List this session's secrets: names, how each was made, when, and which tools used it. Never values.",
            json!({"type": "object", "properties": {}}),
        ),
        t(
            "secret.delete",
            Op::Delete,
            "Delete a secret of this session.",
            json!({"type": "object", "properties": {"name": name}, "required": ["name"]}),
        ),
        t(
            "secret.show_user",
            Op::ShowUser,
            "Show a secret's value to the person at the screen (e.g. a generated test password they asked for). You are told that it was shown, never the value.",
            json!({"type": "object", "properties": {"name": name}, "required": ["name"]}),
        ),
    ]
}

/// What `secret.generate` would make: the alphabet's label and characters,
/// the length and the entropy in bits.
fn plan(input: &Value) -> Result<(String, Vec<char>, usize, u32), String> {
    let (label, chars) = generate::alphabet(input["alphabet"].as_str().unwrap_or(""))?;
    let length = match &input["length"] {
        Value::Null => generate::LENGTH_DEFAULT,
        v => v.as_u64().filter(|n| (1..=generate::LENGTH_MAX as u64).contains(n)).ok_or(format!("length must be between 1 and {}", generate::LENGTH_MAX))? as usize,
    };
    let bits = generate::bits(length, chars.len());
    Ok((label, chars, length, bits))
}

fn short_note(info: &Info) -> String {
    if info.short { format!("\n{}", vault::SHORT_WARNING) } else { String::new() }
}

impl Tool for Secret {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn subject(&self, input: &Value) -> String {
        input["name"].as_str().unwrap_or_default().to_owned()
    }

    fn summary(&self, input: &Value) -> String {
        let name = self.subject(input);
        match self.op {
            Op::Generate => match plan(input) {
                Ok((label, _, length, bits)) => format!("{name}  {length} characters, {label}, {bits} bits"),
                Err(_) => name,
            },
            Op::List => "secrets of this session".into(),
            _ => name,
        }
    }

    fn confirm(&self, input: &Value) -> Option<String> {
        let (_, _, _, bits) = plan(input).ok().filter(|_| self.op == Op::Generate)?;
        (bits < generate::WEAK_BITS).then(|| format!("only {bits} bits of entropy, easy to guess"))
    }

    fn public_input(&self, input: &Value) -> Value {
        let mut v = input.clone();
        if self.op == Op::Put
            && let Some(x) = v.get_mut("value")
        {
            *x = json!("[hidden]");
        }
        v
    }

    fn call<'a>(&'a self, cx: &'a mut CallCx<'_>, input: Value) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let (vault, session) = (cx.secrets, cx.session);
            let name = self.subject(&input);
            let replace = input["replace"].as_bool().unwrap_or(false);
            let how = || HOW.replace("NAME", &name).replace(&format!("$THOR_SECRET_{name}"), &format!("${}", env_name(&name)));
            let fail = |e: SecretError| match e {
                SecretError::Exists(n) => Outcome::err(format!("a secret named `{n}` already exists; pass \"replace\": true to replace it, or pick another name")),
                e => Outcome::err(e.to_string()),
            };
            match self.op {
                Op::Generate => {
                    let (label, chars, length, bits) = match plan(&input) {
                        Ok(p) => p,
                        Err(e) => return Outcome::err(e),
                    };
                    let value = match generate::generate(&chars, length) {
                        Ok(v) => v,
                        Err(e) => return Outcome::err(e),
                    };
                    match vault.set(session, &name, &value, Origin::Generated { alphabet: label.clone(), bits }, replace) {
                        Ok(info) => Outcome::ok(
                            format!("{name}: {length} characters, {bits} bits"),
                            format!("Generated secret `{name}`: {length} characters, alphabet {label}, {bits} bits of entropy. {}{}", how(), short_note(&info)),
                        ),
                        Err(e) => fail(e),
                    }
                }
                Op::Put => {
                    let Some(value) = input["value"].as_str() else { return Outcome::err("missing string argument `value`") };
                    match vault.set(session, &name, value, Origin::Model, replace) {
                        Ok(info) => Outcome::ok(
                            format!("{name}: {} characters", info.length),
                            format!("Stored secret `{name}` ({} characters). {}{}", info.length, how(), short_note(&info)),
                        ),
                        Err(e) => fail(e),
                    }
                }
                Op::List => {
                    let list = vault.list(session);
                    if list.is_empty() {
                        return Outcome::ok("no secrets", "No secrets in this session.");
                    }
                    let lines: Vec<String> = list.iter().map(Info::line).collect();
                    Outcome::ok(format!("{} secret{}", list.len(), if list.len() == 1 { "" } else { "s" }), lines.join("\n"))
                }
                Op::Delete => match vault.delete(session, &name) {
                    Ok(true) => Outcome::ok(format!("{name} deleted"), format!("Deleted secret `{name}`.")),
                    Ok(false) => Outcome::err(format!("no secret named `{name}` in this session")),
                    Err(e) => fail(e),
                },
                Op::ShowUser => {
                    let Some(value) = vault.reveal(session, &name) else {
                        return Outcome::err(format!("no secret named `{name}` in this session"));
                    };
                    if cx.host.reveal(Reveal { name: name.clone(), value }).await {
                        cx.host.emit(EventKind::SecretShown { call_id: cx.call_id.to_owned(), name: name.clone() });
                        Outcome::ok(format!("{name} shown to the user"), format!("The value of `{name}` was shown to the user on their screen."))
                    } else {
                        Outcome::failed(
                            "no screen to show it on",
                            format!("There is no screen here that only the user sees, so `{name}` was not shown. Tell the user to run `/secret show {name}` in the thor terminal or open the Secrets panel in the web UI."),
                        )
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{Rec, call_tool_in};
    use std::path::Path;

    fn tool(id: &str) -> Arc<dyn Tool> {
        tools().into_iter().find(|t| t.meta().id == id).unwrap()
    }

    async fn run(v: &Vault, id: &str, input: Value) -> Outcome {
        let mut host = Rec::new(crate::events::Decision::AllowOnce);
        call_tool_in(tool(id).as_ref(), input, Path::new("."), v, &mut host).await
    }

    #[tokio::test]
    async fn generates_without_returning_the_value() {
        let v = Vault::memory();
        let o = run(&v, "secret.generate", json!({"name": "db-password"})).await;
        assert!(o.ok, "{o:?}");
        let value = v.reveal("test", "db-password").unwrap();
        assert_eq!(value.len(), 32);
        assert!(!o.text().contains(&value) && !o.summary.contains(&value));
        assert!(o.text().contains("32 characters, alphabet alnum, 190 bits"), "{}", o.text());
        assert!(o.text().contains("${secret:db-password}") && o.text().contains("$THOR_SECRET_DB_PASSWORD"), "{}", o.text());

        // A second one of the same name needs `replace`.
        let again = run(&v, "secret.generate", json!({"name": "db-password"})).await;
        assert!(!again.ok && again.text().contains("already exists"));
        assert_eq!(v.reveal("test", "db-password").unwrap(), value);
        let o = run(&v, "secret.generate", json!({"name": "db-password", "length": 12, "alphabet": "hex", "replace": true})).await;
        assert!(o.ok && o.text().contains("48 bits"));
        let hex = v.reveal("test", "db-password").unwrap();
        assert!(hex.len() == 12 && hex.chars().all(|c| c.is_ascii_hexdigit()));

        for bad in [json!({"name": "x", "length": 0}), json!({"name": "x", "alphabet": "z"}), json!({"name": "has space"})] {
            assert!(!run(&v, "secret.generate", bad.clone()).await.ok, "{bad}");
        }
    }

    #[test]
    fn weak_secrets_ask_first_and_put_hides_its_value() {
        let g = tool("secret.generate");
        assert_eq!(g.confirm(&json!({"name": "pin", "length": 6, "alphabet": "digits"})).as_deref(), Some("only 19 bits of entropy, easy to guess"));
        assert_eq!(g.confirm(&json!({"name": "k"})), None);
        assert_eq!(g.summary(&json!({"name": "k", "length": 16, "alphabet": "hex"})), "k  16 characters, hex, 64 bits");
        let p = tool("secret.put");
        assert_eq!(p.confirm(&json!({"name": "pin", "value": "1"})), None);
        assert_eq!(p.public_input(&json!({"name": "t", "value": "abc"})), json!({"name": "t", "value": "[hidden]"}));
        assert_eq!(p.summary(&json!({"name": "t", "value": "abc"})), "t");
    }

    #[tokio::test]
    async fn puts_lists_and_deletes() {
        let v = Vault::memory();
        let o = run(&v, "secret.put", json!({"name": "tok", "value": "s3cr3t-value-123"})).await;
        assert!(o.ok && o.text().contains("Stored secret `tok` (16 characters)"), "{}", o.text());
        let o = run(&v, "secret.put", json!({"name": "pin", "value": "1234"})).await;
        assert!(o.text().contains("SHORT SECRET"), "{}", o.text());
        let o = run(&v, "secret.list", json!({})).await;
        assert_eq!(o.summary, "2 secrets");
        assert!(o.text().contains("tok  16 characters  put by the model") && !o.text().contains("s3cr3t"), "{}", o.text());
        assert!(run(&v, "secret.delete", json!({"name": "tok"})).await.ok);
        assert!(!run(&v, "secret.delete", json!({"name": "tok"})).await.ok);
        assert_eq!(v.count("test"), 1);
    }

    #[tokio::test]
    async fn shows_the_user_only_where_there_is_a_screen() {
        let v = Vault::memory();
        v.set("test", "pw", "s3cr3t-value-123", Origin::User, false).unwrap();
        // No screen: the model is told to send the user to /secret show.
        let mut host = Rec::new(crate::events::Decision::AllowOnce);
        let o = call_tool_in(tool("secret.show_user").as_ref(), json!({"name": "pw"}), Path::new("."), &v, &mut host).await;
        assert!(!o.ok && o.text().contains("/secret show pw") && !o.text().contains("s3cr3t"));
        assert!(host.revealed.is_empty());

        // With one: the user gets the value, the model and the log do not.
        host.screen = true;
        let o = call_tool_in(tool("secret.show_user").as_ref(), json!({"name": "pw"}), Path::new("."), &v, &mut host).await;
        assert!(o.ok && !o.text().contains("s3cr3t"), "{o:?}");
        assert_eq!(host.revealed, [("pw".to_owned(), "s3cr3t-value-123".to_owned())]);
        assert!(matches!(host.events.last(), Some(EventKind::SecretShown { name, .. }) if name == "pw"));
        assert!(!format!("{:?}", host.events).contains("s3cr3t"));
        assert!(!run(&v, "secret.show_user", json!({"name": "nope"})).await.ok);
    }
}
