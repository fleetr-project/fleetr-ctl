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
//! # ADDR=IDENTITY, tried in order; a single string works too. IDENTITY is the
//! # certificate identity the server must present.
//! server = ["10.0.0.1:7000=node-1", "10.0.0.2:7000=node-2"]
//! creds = "/etc/fleetr/creds"     # directory made by `fleetr pki init` (ca.der, <identity>.leaf)
//! identity = "admin"              # certificate identity used to talk to the servers
//! ```
//!
//! The meaning of each field is the one the `fleetr` binary gives `--server`,
//! `--creds` and `--identity`. `identity` defaults to [`DEFAULT_IDENTITY`]. There is
//! no `actor` setting: the audit actor of a write is the certificate identity, which
//! the server stamps from the mTLS client certificate, so a self-declared actor could
//! never reach the live audit log (fleetr-project/fleetr#73). A stale `actor` key is
//! an unknown-key error, not silently ignored.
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

/// The certificate identity used to talk to the servers when none is configured.
pub const DEFAULT_IDENTITY: &str = "admin";

/// Connection settings given on the command line. An unset field is `None` or empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    pub server: Vec<String>,
    pub creds: Option<String>,
    pub identity: Option<String>,
    pub context: Option<String>,
}

/// The effective connection settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Servers as `ADDR=IDENTITY`; empty when nothing configured any.
    pub server: Vec<String>,
    /// Credentials directory (made by `fleetr pki init`); a path only.
    pub creds: Option<String>,
    /// Certificate identity name; [`DEFAULT_IDENTITY`] when unset.
    pub identity: String,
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
    /// A server entry is not `ADDR=IDENTITY` with a socket address; `source` says
    /// whether it came from a flag, the environment or the config file.
    BadServer { source: &'static str, value: String },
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
            ConfigError::BadServer { source, value } => write!(
                f,
                "config: bad server `{value}` from {source}: expected ADDR=IDENTITY, \
                 for example 127.0.0.1:7000=node-1"
            ),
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

/// Split `ADDR=IDENTITY` (for example `127.0.0.1:7000=node-1`), validating that ADDR
/// is a socket address and IDENTITY is non-empty. The same shape the binary's
/// `--server` flag takes.
pub fn parse_server(s: &str) -> Result<(std::net::SocketAddr, String), String> {
    let (addr, name) = s.split_once('=').ok_or("expected ADDR=IDENTITY")?;
    if name.trim().is_empty() {
        return Err("empty IDENTITY".into());
    }
    let addr = addr.parse().map_err(|e| format!("bad address: {e}"))?;
    Ok((addr, name.to_string()))
}

impl Settings {
    /// The servers as parsed `(addr, identity)` pairs, in order. [`resolve`] has
    /// already validated them, so this cannot fail for resolved settings.
    pub fn servers(&self) -> Vec<(std::net::SocketAddr, String)> {
        self.server
            .iter()
            .filter_map(|s| parse_server(s).ok())
            .collect()
    }

    /// Put the resolved certificate identity on `cli` as the audit actor, so the
    /// in-process path records the same actor the live server stamps from the mTLS
    /// client certificate.
    pub fn apply_to(&self, cli: &mut crate::Cli) {
        cli.actor = Some(self.identity.clone());
    }
}

fn parse_file(text: &str) -> Result<File, ConfigError> {
    toml::from_str(text).map_err(|e| {
        // Not `e.to_string()`: that quotes the offending source line, which could
        // echo a value someone mistakenly put in the file.
        let line = e
            .span()
            .map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1);
        ConfigError::Malformed(match line {
            Some(l) => format!("line {l}: {}", e.message()),
            None => e.message().to_string(),
        })
    })
}

/// Combine flags, environment and config text into the effective settings.
/// `config` is `None` when there is no config file.
pub fn resolve(
    flags: &Flags,
    env: &BTreeMap<String, String>,
    config: Option<&str>,
) -> Result<Settings, ConfigError> {
    let file: File = match config {
        Some(text) => parse_file(text)?,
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
    let (server, server_source) = if !flags.server.is_empty() {
        (flags.server.clone(), "flag")
    } else if !env_server.is_empty() {
        (env_server, "environment")
    } else {
        let v = match ctx.and_then(|(_, c)| c.server.as_ref()) {
            Some(OneOrMany::One(s)) => vec![s.clone()],
            Some(OneOrMany::Many(v)) => v.clone(),
            None => Vec::new(),
        };
        (v, "config file")
    };
    for s in &server {
        parse_server(s).map_err(|_| ConfigError::BadServer {
            source: server_source,
            value: s.clone(),
        })?;
    }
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
        )
        .unwrap_or_else(|| DEFAULT_IDENTITY.to_string()),
        context: ctx.map(|(n, _)| n.to_string()),
    })
}

/// Render `ctl config view`: the file path, the current context (marked `*` in the
/// list) and each context's known fields. Only known fields are printed, so nothing
/// else in the file can leak into the output. `text` is `None` when no file exists.
pub fn view(path: &str, text: Option<&str>) -> Result<String, ConfigError> {
    let mut out = format!("config file: {path}\n");
    let Some(text) = text else {
        out += "(no config file)\ncurrent-context: (none)\ncontexts: (none)\n";
        return Ok(out);
    };
    let file = parse_file(text)?;
    let current = non_empty(file.current_context.as_deref());
    out += &format!("current-context: {}\n", current.unwrap_or("(none)"));
    if file.contexts.is_empty() {
        out += "contexts: (none)\n";
        return Ok(out);
    }
    out += "contexts:\n";
    for (name, ctx) in &file.contexts {
        let mark = if Some(name.as_str()) == current {
            "*"
        } else {
            " "
        };
        out += &format!("{mark} {name}\n");
        let server = match &ctx.server {
            Some(OneOrMany::One(s)) => s.clone(),
            Some(OneOrMany::Many(v)) => v.join(", "),
            None => "-".into(),
        };
        out += &format!("    server: {server}\n");
        out += &format!("    creds: {}\n", ctx.creds.as_deref().unwrap_or("-"));
        out += &format!("    identity: {}\n", ctx.identity.as_deref().unwrap_or("-"));
    }
    Ok(out)
}

/// The new config text for `ctl config use-context <name>`: only the top-level
/// `current-context` line is rewritten (inserted at the top when absent); the rest
/// of the file, comments included, is preserved byte-for-byte. The caller writes the
/// result back; on error nothing is returned, so the file stays unchanged. The
/// edited text is re-parsed before it is returned: a line edit cannot see every
/// TOML shape (a multiline string value spans lines), so anything that does not
/// parse back to the requested context is an error instead of a corrupt file.
pub fn use_context(text: &str, name: &str) -> Result<String, ConfigError> {
    let file = parse_file(text)?;
    if !file.contexts.contains_key(name) {
        return Err(ConfigError::UnknownContext {
            name: name.to_string(),
            available: file.contexts.keys().cloned().collect(),
        });
    }
    // A leading byte-order mark is kept at the very start of the file and hidden
    // from the line scan, which would otherwise miss a first-line assignment and
    // insert a duplicate key after it.
    let (bom, text) = match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    };
    let assignment = format!("current-context = \"{}\"", escape_basic_string(name));
    let mut out = String::with_capacity(text.len() + assignment.len() + 1);
    out += bom;
    let mut rest = text;
    let edited = loop {
        if rest.is_empty() {
            break None;
        }
        let (line, next) = match rest.find('\n') {
            Some(i) => (&rest[..=i], &rest[i + 1..]),
            None => (rest, ""),
        };
        let body = line.trim_end_matches(['\n', '\r']);
        let ending = &line[body.len()..];
        if body.trim_start().starts_with('[') {
            break None; // table header: a top-level key can no longer follow
        }
        if is_current_context_line(body) {
            out += &assignment;
            if let Some(comment) = trailing_comment(body) {
                out += " ";
                out += comment;
            }
            out += ending;
            out += next;
            break Some(out);
        }
        out += line;
        rest = next;
    };
    // No top-level `current-context` line: insert one at the top (after the BOM).
    let out = edited.unwrap_or_else(|| format!("{bom}{assignment}\n{text}"));
    match parse_file(&out) {
        Ok(check) if check.current_context.as_deref() == Some(name) => Ok(out),
        _ => Err(ConfigError::Malformed(
            "could not edit the current-context line safely; edit the file by hand".into(),
        )),
    }
}

/// True for a top-level `current-context = ...` line (bare or quoted key), not a
/// comment and not a longer key that merely starts with the same text.
fn is_current_context_line(body: &str) -> bool {
    let s = body.trim_start();
    let s = match s
        .strip_prefix("current-context")
        .or_else(|| s.strip_prefix("\"current-context\""))
        .or_else(|| s.strip_prefix("'current-context'"))
    {
        Some(rest) => rest.trim_start(),
        None => return false,
    };
    s.starts_with('=')
}

/// The `# ...` comment after the value on an assignment line, if any. A `#` inside
/// the quoted value does not count.
fn trailing_comment(body: &str) -> Option<&str> {
    let mut in_string = false;
    let mut escaped = false;
    for (i, c) in body.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            '#' if !in_string => return Some(body[i..].trim_end()),
            _ => {}
        }
    }
    None
}

fn escape_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            '\n' => out += "\\n",
            '\r' => out += "\\r",
            '\t' => out += "\\t",
            c if (c as u32) < 0x20 => out += &format!("\\u{:04X}", c as u32),
            c => out.push(c),
        }
    }
    out
}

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
server = ["127.0.0.1:1=n1", "127.0.0.1:2=n2"]
creds = "lab-creds"
identity = "lab-id"

[contexts.prod]
server = "127.0.0.1:3=n3"
creds = "prod-creds"
"#;

    #[test]
    fn no_inputs_gives_defaults() {
        let s = resolve(&Flags::default(), &env(&[]), None).unwrap();
        assert_eq!(
            s,
            Settings {
                server: vec![],
                creds: None,
                identity: "admin".into(),
                context: None
            }
        );
    }

    #[test]
    fn env_only_operation_without_flags_or_file() {
        let e = env(&[
            ("FLEETR_SERVER", "127.0.0.1:1=a, 127.0.0.1:2=b"),
            ("FLEETR_CREDS", "c-dir"),
            ("FLEETR_IDENTITY", "ident"),
        ]);
        let s = resolve(&Flags::default(), &e, None).unwrap();
        assert_eq!(s.server, ["127.0.0.1:1=a", "127.0.0.1:2=b"]);
        assert_eq!(s.creds.as_deref(), Some("c-dir"));
        assert_eq!(s.identity, "ident");
    }

    #[test]
    fn config_file_only_uses_current_context() {
        let s = resolve(&Flags::default(), &env(&[]), Some(CFG)).unwrap();
        assert_eq!(s.server, ["127.0.0.1:1=n1", "127.0.0.1:2=n2"]);
        assert_eq!(s.creds.as_deref(), Some("lab-creds"));
        assert_eq!(s.identity, "lab-id");
        assert_eq!(s.context.as_deref(), Some("lab"));
    }

    #[test]
    fn precedence_is_per_field_flag_then_env_then_config() {
        let flags = Flags {
            creds: Some("flag-dir".into()),
            ..Flags::default()
        };
        let e = env(&[
            ("FLEETR_CREDS", "env-dir"),
            ("FLEETR_SERVER", "127.0.0.1:9=envn"),
            ("FLEETR_IDENTITY", "env-id"),
        ]);
        let s = resolve(&flags, &e, Some(CFG)).unwrap();
        assert_eq!(
            s.creds.as_deref(),
            Some("flag-dir"),
            "flag beats env and file"
        );
        assert_eq!(s.server, ["127.0.0.1:9=envn"], "env beats file");
        assert_eq!(s.identity, "env-id", "env beats file for identity too");
        let s = resolve(&flags, &env(&[]), Some(CFG)).unwrap();
        assert_eq!(s.identity, "lab-id", "file fills what flags and env leave");

        let flags = Flags {
            server: vec!["127.0.0.1:5=flagn".into()],
            ..Flags::default()
        };
        let s = resolve(&flags, &e, Some(CFG)).unwrap();
        assert_eq!(
            s.server,
            ["127.0.0.1:5=flagn"],
            "flag server beats env server"
        );
        assert_eq!(s.creds.as_deref(), Some("env-dir"));
    }

    #[test]
    fn context_flag_beats_env_beats_current_context() {
        let s = resolve(
            &Flags::default(),
            &env(&[("FLEETR_CONTEXT", "prod")]),
            Some(CFG),
        )
        .unwrap();
        assert_eq!(s.server, ["127.0.0.1:3=n3"]);
        assert_eq!(
            s.identity, "admin",
            "fields are not inherited from current-context; the default applies"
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
        let unknown = "[contexts.lab]\nserver = \"127.0.0.1:1=a\"\ntoken = \"secret\"\n";
        let msg = resolve(&Flags::default(), &env(&[]), Some(unknown))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("token") && msg.contains("line 3"), "{msg}");
        assert!(!msg.contains("secret"), "values must not be echoed: {msg}");

        // A stale `actor` key (removed: the audit actor is the certificate identity)
        // is an unknown-key error, never silently ignored.
        let stale = "[contexts.lab]\nactor = \"labuser\"\n";
        let msg = resolve(&Flags::default(), &env(&[]), Some(stale))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("actor"), "{msg}");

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
        assert_eq!(s.creds.as_deref(), Some("lab-creds"));
        assert_eq!(s.server, ["127.0.0.1:1=n1", "127.0.0.1:2=n2"]);
    }

    #[test]
    fn bad_server_shape_is_a_located_error_per_source() {
        for bad in ["127.0.0.1:1", "nonsense=n", "127.0.0.1:1=", "=n"] {
            let flags = Flags {
                server: vec![bad.into()],
                ..Flags::default()
            };
            assert!(
                matches!(
                    resolve(&flags, &env(&[]), None),
                    Err(ConfigError::BadServer { source: "flag", .. })
                ),
                "{bad}"
            );
        }
        let e = env(&[("FLEETR_SERVER", "10.0.0.1:7000")]);
        let msg = resolve(&Flags::default(), &e, None)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("environment") && msg.contains("ADDR=IDENTITY"),
            "{msg}"
        );
        let cfg = "[contexts.a]\nserver = [\"127.0.0.1:1=ok\", \"oops\"]\n";
        let flags = Flags {
            context: Some("a".into()),
            ..Flags::default()
        };
        let msg = resolve(&flags, &env(&[]), Some(cfg))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("config file") && msg.contains("oops"), "{msg}");
        // An invalid config server is not reached when a flag overrides it.
        let flags = Flags {
            context: Some("a".into()),
            server: vec!["127.0.0.1:2=fine".into()],
            ..Flags::default()
        };
        assert!(resolve(&flags, &env(&[]), Some(cfg)).is_ok());
    }

    #[test]
    fn servers_helper_parses_in_order() {
        let s = resolve(&Flags::default(), &env(&[]), Some(CFG)).unwrap();
        let v = s.servers();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].0.to_string(), "127.0.0.1:1");
        assert_eq!(v[1].1, "n2");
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

    #[test]
    fn use_context_preserves_comments_and_other_keys_byte_for_byte() {
        let text = "# my fleetr config\ncurrent-context = \"lab\" # the lab cluster\n\n[contexts.lab]\nserver = \"127.0.0.1:1=n1\" # keep me\n\n[contexts.prod]\nserver = \"127.0.0.1:3=n3\"\nidentity = \"prod-id\"\n";
        let out = use_context(text, "prod").unwrap();
        let expected = "# my fleetr config\ncurrent-context = \"prod\" # the lab cluster\n\n[contexts.lab]\nserver = \"127.0.0.1:1=n1\" # keep me\n\n[contexts.prod]\nserver = \"127.0.0.1:3=n3\"\nidentity = \"prod-id\"\n";
        assert_eq!(out, expected);
        // And the result really resolves to the new context.
        let s = resolve(&Flags::default(), &env(&[]), Some(&out)).unwrap();
        assert_eq!(s.context.as_deref(), Some("prod"));
        assert_eq!(s.identity, "prod-id");
    }

    #[test]
    fn use_context_inserts_current_context_at_the_top_when_absent() {
        let text = "# only contexts so far\n[contexts.lab]\nserver = \"127.0.0.1:1=n1\"\n";
        let out = use_context(text, "lab").unwrap();
        assert_eq!(out, format!("current-context = \"lab\"\n{text}"));
        // A commented-out or in-table line is not the top-level key.
        let text = "# current-context = \"prod\"\n[contexts.lab]\n";
        let out = use_context(text, "lab").unwrap();
        assert_eq!(out, format!("current-context = \"lab\"\n{text}"));
    }

    #[test]
    fn use_context_unknown_name_errors_and_names_the_known_contexts() {
        let err = use_context(CFG, "staging").unwrap_err();
        assert_eq!(
            err,
            ConfigError::UnknownContext {
                name: "staging".into(),
                available: vec!["lab".into(), "prod".into()]
            }
        );
        // A malformed file is an error too, never rewritten.
        assert!(matches!(
            use_context("[contexts.lab]\ntoken = \"x\"\n", "lab"),
            Err(ConfigError::Malformed(_))
        ));
    }

    #[test]
    fn use_context_handles_a_bom_without_duplicating_the_key() {
        // The BOM hides the first line from a naive scan; inserting a second
        // `current-context` after it would corrupt the file.
        let text = "\u{feff}current-context = \"lab\"\n[contexts.lab]\n[contexts.prod]\n";
        let out = use_context(text, "prod").unwrap();
        assert_eq!(
            out,
            "\u{feff}current-context = \"prod\"\n[contexts.lab]\n[contexts.prod]\n"
        );
        let s = resolve(&Flags::default(), &env(&[]), Some(&out)).unwrap();
        assert_eq!(s.context.as_deref(), Some("prod"));
        // Absent key: the inserted line goes after the BOM, not before it.
        let text = "\u{feff}[contexts.lab]\n";
        let out = use_context(text, "lab").unwrap();
        assert_eq!(out, "\u{feff}current-context = \"lab\"\n[contexts.lab]\n");
        let s = resolve(&Flags::default(), &env(&[]), Some(&out)).unwrap();
        assert_eq!(s.context.as_deref(), Some("lab"));
    }

    #[test]
    fn use_context_multiline_string_value_errors_instead_of_corrupting() {
        // Rewriting only the first line would leave a dangling `lab"""` line.
        // The re-parse guard must turn that into an error, never `Ok` with
        // malformed output the caller would write over the file.
        let text = "current-context = \"\"\"\nlab\"\"\"\n[contexts.lab]\n[contexts.prod]\n";
        let err = use_context(text, "prod").unwrap_err();
        assert!(
            err.to_string().contains("safely"),
            "error says the edit is unsafe: {err}"
        );
    }

    #[test]
    fn view_marks_the_current_context_and_prints_only_known_fields() {
        let out = view("/home/u/.config/fleetr/config.toml", Some(CFG)).unwrap();
        assert!(
            out.contains("config file: /home/u/.config/fleetr/config.toml\n"),
            "{out}"
        );
        assert!(out.contains("current-context: lab\n"), "{out}");
        assert!(out.contains("* lab\n"), "current context is marked: {out}");
        assert!(out.contains("  prod\n"), "other contexts unmarked: {out}");
        assert!(
            out.contains("server: 127.0.0.1:1=n1, 127.0.0.1:2=n2\n"),
            "{out}"
        );
        assert!(out.contains("identity: lab-id\n"), "{out}");
        assert!(
            out.contains("identity: -\n"),
            "unset identity shown as -: {out}"
        );
    }

    #[test]
    fn view_without_a_file_or_contexts_says_so() {
        let out = view("/x/config.toml", None).unwrap();
        assert!(out.contains("config file: /x/config.toml\n"), "{out}");
        assert!(out.contains("(no config file)"), "{out}");
        let out = view("/x/config.toml", Some("# empty\n")).unwrap();
        assert!(out.contains("current-context: (none)\n"), "{out}");
        assert!(out.contains("contexts: (none)\n"), "{out}");
    }
}
