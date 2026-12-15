//! Connection settings: where the server is and which credentials to use.
//!
//! Precedence, highest first, applied per field (not all-or-nothing):
//! explicit flags, then environment (`FLEETR_SERVER`, `FLEETR_CREDS`,
//! `FLEETR_IDENTITY`, `FLEETR_CONTEXT`, `FLEETR_CONFIG`), then the selected
//! context of the config file, then built-in defaults.
//!
//! The config file is TOML. It holds addresses and file paths only, never secrets:
//!
//! ```toml
//! current-context = "lab"
//!
//! [contexts.lab]
//! server = ["10.0.0.1:7000", "10.0.0.2:7000"]   # a single string works too
//! creds = "/etc/fleetr/admin.pem"
//! identity = "/etc/fleetr/ca.pem"
//! actor = "riya"                                # default for `--as`
//! ```
//!
//! Sans-IO: [`resolve`] is a pure function of the flags, an environment map and the
//! config text. The `fleetr` binary supplies the real environment and reads the file
//! at [`config_path`]. A missing file at a default path is fine; a missing file at an
//! explicit path (`--config` or `FLEETR_CONFIG`) is an error for the binary to report.
//! Credential contents are never read or printed here, only paths.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

/// The actor recorded in the audit log when none is configured.
pub const DEFAULT_ACTOR: &str = "anonymous";

/// Connection settings given on the command line. An unset field is `None` or empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    pub server: Vec<String>,
    pub creds: Option<String>,
    pub identity: Option<String>,
    pub actor: Option<String>,
    pub context: Option<String>,
}

/// The effective connection settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Server addresses; empty when nothing configured any.
    pub server: Vec<String>,
    pub creds: Option<String>,
    pub identity: Option<String>,
    pub actor: String,
    /// The context the file-level values came from, if any.
    pub context: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// The config text is malformed or has an unknown key; the message names the
    /// key and its line.
    Malformed(String),
    /// A context was asked for (by flag, env or `current-context`) that is not defined.
    UnknownContext {
        name: String,
        available: Vec<String>,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Malformed(m) => write!(f, "config: {m}"),
            ConfigError::UnknownContext { name, available } if available.is_empty() => {
                write!(
                    f,
                    "config: unknown context `{name}` (no contexts are defined)"
                )
            }
            ConfigError::UnknownContext { name, available } => write!(
                f,
                "config: unknown context `{name}` (available: {})",
                available.join(", ")
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ContextConfig {
    server: Option<OneOrMany>,
    creds: Option<String>,
    identity: Option<String>,
    actor: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct File {
    current_context: Option<String>,
    #[serde(default)]
    contexts: BTreeMap<String, ContextConfig>,
}

/// Where the config file lives and whether the user named it explicitly.
/// Order: `--config`, `FLEETR_CONFIG`, `$XDG_CONFIG_HOME/fleetr/config.toml`,
/// `$HOME/.config/fleetr/config.toml`. `None` when no location can be derived.
pub fn config_path(flag: Option<&str>, env: &BTreeMap<String, String>) -> Option<(PathBuf, bool)> {
    if let Some(p) = non_empty(flag) {
        return Some((PathBuf::from(p), true));
    }
    if let Some(p) = env_var(env, "FLEETR_CONFIG") {
        return Some((PathBuf::from(p), true));
    }
    let base = match env_var(env, "XDG_CONFIG_HOME") {
        Some(x) => PathBuf::from(x),
        None => PathBuf::from(env_var(env, "HOME")?).join(".config"),
    };
    Some((base.join("fleetr").join("config.toml"), false))
}

fn non_empty(v: Option<&str>) -> Option<&str> {
    v.filter(|s| !s.trim().is_empty())
}

fn env_var<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    non_empty(env.get(key).map(String::as_str))
}

/// Combine flags, environment and config text into the effective settings.
/// `config` is `None` when there is no config file.
pub fn resolve(
    flags: &Flags,
    env: &BTreeMap<String, String>,
    config: Option<&str>,
) -> Result<Settings, ConfigError> {
    let file: File = match config {
        Some(text) => toml::from_str(text).map_err(|e| {
            // Not `e.to_string()`: that quotes the offending source line, which could
            // echo a value someone mistakenly put in the file.
            let line = e
                .span()
                .map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1);
            ConfigError::Malformed(match line {
                Some(l) => format!("line {l}: {}", e.message()),
                None => e.message().to_string(),
            })
        })?,
        None => File::default(),
    };

    let requested = non_empty(flags.context.as_deref())
        .or_else(|| env_var(env, "FLEETR_CONTEXT"))
        .or_else(|| non_empty(file.current_context.as_deref()));
    let ctx = match requested {
        Some(name) => Some((
            name,
            file.contexts
                .get(name)
                .ok_or_else(|| ConfigError::UnknownContext {
                    name: name.to_string(),
                    available: file.contexts.keys().cloned().collect(),
                })?,
        )),
        None => None,
    };

    let env_server: Vec<String> = env_var(env, "FLEETR_SERVER")
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let server = if !flags.server.is_empty() {
        flags.server.clone()
    } else if !env_server.is_empty() {
        env_server
    } else {
        match ctx.and_then(|(_, c)| c.server.as_ref()) {
            Some(OneOrMany::One(s)) => vec![s.clone()],
            Some(OneOrMany::Many(v)) => v.clone(),
            None => Vec::new(),
        }
    };
    let pick = |flag: &Option<String>, key: &str, from_ctx: Option<&String>| {
        non_empty(flag.as_deref())
            .or_else(|| env_var(env, key))
            .or_else(|| non_empty(from_ctx.map(String::as_str)))
            .map(String::from)
    };
    Ok(Settings {
        server,
        creds: pick(
            &flags.creds,
            "FLEETR_CREDS",
            ctx.and_then(|(_, c)| c.creds.as_ref()),
        ),
        identity: pick(
            &flags.identity,
            "FLEETR_IDENTITY",
            ctx.and_then(|(_, c)| c.identity.as_ref()),
        ),
        // No environment variable for the actor: it is an audit claim, so it should
        // be a deliberate flag or a per-context setting.
        actor: non_empty(flags.actor.as_deref())
            .or_else(|| non_empty(ctx.and_then(|(_, c)| c.actor.as_deref())))
            .unwrap_or(DEFAULT_ACTOR)
            .to_string(),
        context: ctx.map(|(n, _)| n.to_string()),
    })
}

// shortcut: no `ctl config view` / `use-context` subcommands; editing the TOML file
// with a TOML writer would drop the user's comments. Revisit with a comment-preserving
// editor (e.g. toml_edit) once contexts are in daily use.

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    const CFG: &str = r#"
current-context = "lab"

[contexts.lab]
server = ["l1:1", "l2:2"]
creds = "lab.pem"
identity = "lab-ca.pem"
actor = "labuser"

[contexts.prod]
server = "p1:1"
creds = "prod.pem"
"#;

    #[test]
    fn no_inputs_gives_defaults() {
        let s = resolve(&Flags::default(), &env(&[]), None).unwrap();
        assert_eq!(
            s,
            Settings {
                server: vec![],
                creds: None,
                identity: None,
                actor: "anonymous".into(),
                context: None
            }
        );
    }

    #[test]
    fn env_only_operation_without_flags_or_file() {
        let e = env(&[
            ("FLEETR_SERVER", "a:1, b:2"),
            ("FLEETR_CREDS", "c.pem"),
            ("FLEETR_IDENTITY", "ca.pem"),
        ]);
        let s = resolve(&Flags::default(), &e, None).unwrap();
        assert_eq!(s.server, ["a:1", "b:2"]);
        assert_eq!(s.creds.as_deref(), Some("c.pem"));
        assert_eq!(s.identity.as_deref(), Some("ca.pem"));
    }

    #[test]
    fn config_file_only_uses_current_context() {
        let s = resolve(&Flags::default(), &env(&[]), Some(CFG)).unwrap();
        assert_eq!(s.server, ["l1:1", "l2:2"]);
        assert_eq!(s.creds.as_deref(), Some("lab.pem"));
        assert_eq!(s.actor, "labuser");
        assert_eq!(s.context.as_deref(), Some("lab"));
    }

    #[test]
    fn precedence_is_per_field_flag_then_env_then_config() {
        let flags = Flags {
            creds: Some("flag.pem".into()),
            ..Flags::default()
        };
        let e = env(&[("FLEETR_CREDS", "env.pem"), ("FLEETR_SERVER", "env:9")]);
        let s = resolve(&flags, &e, Some(CFG)).unwrap();
        assert_eq!(
            s.creds.as_deref(),
            Some("flag.pem"),
            "flag beats env and file"
        );
        assert_eq!(s.server, ["env:9"], "env beats file");
        assert_eq!(
            s.identity.as_deref(),
            Some("lab-ca.pem"),
            "file fills the rest"
        );

        let flags = Flags {
            server: vec!["flag:1".into()],
            ..Flags::default()
        };
        let s = resolve(&flags, &e, Some(CFG)).unwrap();
        assert_eq!(s.server, ["flag:1"], "flag server beats env server");
        assert_eq!(s.creds.as_deref(), Some("env.pem"));
    }

    #[test]
    fn context_flag_beats_env_beats_current_context() {
        let s = resolve(
            &Flags::default(),
            &env(&[("FLEETR_CONTEXT", "prod")]),
            Some(CFG),
        )
        .unwrap();
        assert_eq!(s.server, ["p1:1"]);
        assert_eq!(
            s.actor, "anonymous",
            "prod sets no actor, and lab's must not leak"
        );
        assert_eq!(
            s.identity, None,
            "fields are not inherited from current-context"
        );
        let flags = Flags {
            context: Some("lab".into()),
            ..Flags::default()
        };
        let s = resolve(&flags, &env(&[("FLEETR_CONTEXT", "prod")]), Some(CFG)).unwrap();
        assert_eq!(s.context.as_deref(), Some("lab"));
    }

    #[test]
    fn unknown_context_lists_the_available_ones() {
        let flags = Flags {
            context: Some("staging".into()),
            ..Flags::default()
        };
        let err = resolve(&flags, &env(&[]), Some(CFG)).unwrap_err();
        assert_eq!(
            err,
            ConfigError::UnknownContext {
                name: "staging".into(),
                available: vec!["lab".into(), "prod".into()]
            }
        );
        assert_eq!(
            err.to_string(),
            "config: unknown context `staging` (available: lab, prod)"
        );
        // A context asked for with no config file at all is also an error.
        let e = env(&[("FLEETR_CONTEXT", "lab")]);
        assert!(matches!(
            resolve(&Flags::default(), &e, None),
            Err(ConfigError::UnknownContext { .. })
        ));
        // A dangling current-context is an error too.
        let bad = "current-context = \"nope\"\n[contexts.a]\n";
        assert!(resolve(&Flags::default(), &env(&[]), Some(bad)).is_err());
    }

    #[test]
    fn unknown_keys_and_malformed_text_are_located_errors() {
        let unknown = "[contexts.lab]\nserver = \"a:1\"\ntoken = \"secret\"\n";
        let msg = resolve(&Flags::default(), &env(&[]), Some(unknown))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("token") && msg.contains("line 3"), "{msg}");
        assert!(!msg.contains("secret"), "values must not be echoed: {msg}");

        let top = "colour = 1\n";
        let msg = resolve(&Flags::default(), &env(&[]), Some(top))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("colour"), "{msg}");

        let broken = "current-context = \n";
        assert!(matches!(
            resolve(&Flags::default(), &env(&[]), Some(broken)),
            Err(ConfigError::Malformed(_))
        ));
    }

    #[test]
    fn empty_values_count_as_unset() {
        let e = env(&[("FLEETR_CREDS", ""), ("FLEETR_SERVER", " , ")]);
        let s = resolve(&Flags::default(), &e, Some(CFG)).unwrap();
        // Empty env values must not shadow the config file.
        assert_eq!(s.creds.as_deref(), Some("lab.pem"));
        assert_eq!(s.server, ["l1:1", "l2:2"]);
    }

    #[test]
    fn config_path_order_and_explicitness() {
        let e = env(&[
            ("FLEETR_CONFIG", "/e.toml"),
            ("XDG_CONFIG_HOME", "/x"),
            ("HOME", "/h"),
        ]);
        assert_eq!(
            config_path(Some("/f.toml"), &e),
            Some(("/f.toml".into(), true))
        );
        assert_eq!(config_path(None, &e), Some(("/e.toml".into(), true)));
        let e = env(&[("XDG_CONFIG_HOME", "/x"), ("HOME", "/h")]);
        assert_eq!(
            config_path(None, &e),
            Some(("/x/fleetr/config.toml".into(), false))
        );
        let e = env(&[("HOME", "/h")]);
        assert_eq!(
            config_path(None, &e),
            Some(("/h/.config/fleetr/config.toml".into(), false))
        );
        assert_eq!(config_path(None, &env(&[])), None);
    }
}
