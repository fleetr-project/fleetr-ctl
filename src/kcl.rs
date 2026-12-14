//! KCL manifest evaluation (decision: docs/poc-kcl.md in the integration repo).
//!
//! The only place that touches the KCL evaluator, so a switch to Nickel changes
//! this file alone. Source text in, canonical objects (with `kind`) or a located
//! error out; no files are read here.

use crate::Error;
use kcl_api::gpyrpc::{Argument, ExecProgramArgs};
use kcl_api::service::service_impl::KclServiceImpl as API;
use serde_json::Value;

/// Name of the generated schema file inside the evaluated package.
const SCHEMA_FILE: &str = "fleetr.k";

/// Directory part of the name the evaluator sees; never exists on disk.
const VIRTUAL_DIR: &str = "/fleetr-virtual-manifest";

/// Evaluate `code` (named `filename` in error locations) together with the
/// generated `fleetr.k`, whose schemas are in scope without an import.
/// `defines` are `NAME=VALUE` pairs readable with `option("NAME")`.
///
/// Every top-level value that is an object with a `kind`, or a list of such
/// objects, is returned; other top-level values (helpers) are ignored. A list
/// with some but not all items having a `kind`, or a manifest yielding no
/// objects, is an error.
// shortcut: fleetr.k joins the manifest's package instead of being importable
// (`import fleetr`), since the embedded loader resolves imports from disk; add
// an on-disk package once manifests span several files.
pub fn eval(filename: &str, code: &str, defines: &[String]) -> Result<Vec<Value>, Error> {
    // hypothesis (verified by the `real_path` tests): when the name given to the
    // evaluator exists on disk it is resolved as a real file and the supplied
    // text is not evaluated, giving an empty result. Evaluate under a name that
    // cannot exist and put the real name back into error locations.
    let virtual_name = format!("{VIRTUAL_DIR}/manifest.k");
    // The schema file name is not given to the evaluator either: a `fleetr.k`
    // in the working directory would otherwise replace the generated schema.
    let virtual_schema = format!("{VIRTUAL_DIR}/{SCHEMA_FILE}");
    let relabel = |msg: String| {
        msg.replace(&virtual_name, filename)
            .replace(&virtual_schema, SCHEMA_FILE)
            .trim()
            .to_string()
    };
    let mut args = Vec::new();
    for d in defines {
        let (name, value) = d
            .split_once('=')
            .ok_or_else(|| Error::Manifest(format!("-D {d:?}: expected NAME=VALUE")))?;
        args.push(Argument {
            name: name.to_string(),
            value: value.to_string(),
        });
    }
    let exec = ExecProgramArgs {
        k_filename_list: vec![virtual_schema.clone(), virtual_name.clone()],
        k_code_list: vec![fleetr_schema::generate(), code.to_string()],
        args,
        disable_none: true,
        ..Default::default()
    };
    // A type error comes back as `Err`, a failed `check:` as `Ok` with a message;
    // both are failures.
    let result = match API::default().exec_program(&exec) {
        Err(e) => return Err(Error::Manifest(relabel(format!("{e:#}")))),
        Ok(r) if !r.err_message.is_empty() => return Err(Error::Manifest(relabel(r.err_message))),
        Ok(r) => r,
    };
    let top: Value = serde_json::from_str(&result.json_result)
        .map_err(|e| Error::Manifest(format!("KCL produced unreadable JSON: {e}")))?;
    let mut objs = Vec::new();
    for (key, v) in top.as_object().into_iter().flatten() {
        match v {
            Value::Object(o) if o.contains_key("kind") => objs.push(v.clone()),
            // A list with any `kind` is a list of manifests: every item needs one,
            // otherwise part of it would be dropped silently.
            Value::Array(items) if items.iter().any(|i| i.get("kind").is_some()) => {
                if let Some(idx) = items.iter().position(|i| i.get("kind").is_none()) {
                    return Err(Error::Manifest(format!(
                        "top-level list `{key}`: item {idx} has no `kind`, but other items do"
                    )));
                }
                objs.extend(items.iter().cloned())
            }
            _ => {}
        }
    }
    if objs.is_empty() {
        return Err(Error::Manifest(
            "KCL manifest has no objects with a kind".to_string(),
        ));
    }
    // `db` plus `items = [db, api]` names the same object twice.
    let mut unique: Vec<Value> = Vec::new();
    for o in objs {
        if !unique.contains(&o) {
            unique.push(o);
        }
    }
    Ok(unique)
}
