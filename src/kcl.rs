//! KCL manifest evaluation (decision: docs/poc-kcl.md in the integration repo).
//!
//! The only place that touches the KCL evaluator, so a switch to Nickel changes
//! this file alone. Manifest source (one text, several texts, or real files)
//! in, canonical objects (with `kind`) or a located error out.
//!
//! A manifest may `import fleetr` and use `fleetr.Deployment` etc. The embedded
//! loader resolves imports from disk only, so the generated schema is
//! materialised as an on-disk package (`fleetr/fleetr.k` plus a fixed
//! `kcl.mod`, in a cache directory keyed by the schema hash) and handed to the
//! evaluator as an external package. A manifest with no `import fleetr` keeps
//! working the old way: the schema joins its package in memory and its names
//! are in scope unqualified. Several files evaluate as one program: top-level
//! names are shared, and each file that needs schema names imports `fleetr`
//! itself (KCL imports are per file). A manifest evaluated under its real
//! path (see [`eval_named_files`]) may also import sibling packages beside it
//! (`import helper` with `helper/helper.k` next to the manifest), in the
//! import form.

use crate::Error;
use kcl_api::gpyrpc::{Argument, ExecProgramArgs, ExternalPkg};
use kcl_api::service::service_impl::KclServiceImpl as API;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Name of the generated schema file inside the evaluated package.
const SCHEMA_FILE: &str = "fleetr.k";

/// Directory part of the name the evaluator sees for in-memory sources; never
/// exists on disk.
const VIRTUAL_DIR: &str = "/fleetr-virtual-manifest";

/// Package name the evaluator derives from [`VIRTUAL_DIR`]'s last component;
/// like the directory itself, it must never reach the user.
const VIRTUAL_PACKAGE: &str = "fleetr-virtual-manifest";

/// Fixed `kcl.mod` for the materialised package (the layout the language
/// server needs for completion; see docs/kcl-ergonomics.md in fleetr-schema).
const KCL_MOD: &str =
    "[package]\nname = \"manifests\"\nedition = \"v0.13.3\"\nversion = \"0.0.1\"\n";

/// One manifest source: the name error locations should carry, its text, and
/// the real path when it came from disk (real paths let sibling imports
/// resolve relative to the manifest, as the evaluator does for files).
struct Source {
    display: String,
    code: String,
    path: Option<PathBuf>,
}

/// Evaluate `code` (named `filename` in error locations). `defines` are
/// `NAME=VALUE` pairs readable with `option("NAME")`.
pub fn eval(filename: &str, code: &str, defines: &[String]) -> Result<Vec<Value>, Error> {
    eval_sources(&[(filename, code)], defines)
}

/// Evaluate several manifest texts as one program; each is named in error
/// locations by the name paired with it.
pub fn eval_sources(sources: &[(&str, &str)], defines: &[String]) -> Result<Vec<Value>, Error> {
    let sources: Vec<Source> = sources
        .iter()
        .map(|(name, code)| Source {
            display: name.to_string(),
            code: code.to_string(),
            path: None,
        })
        .collect();
    eval_program(&sources, defines)
}

/// Evaluate manifest texts whose real paths are known, as one program. The
/// supplied text is what gets evaluated (the caller owns reading it); the
/// path names the file in error locations and anchors imports of sibling
/// packages beside the manifest, which the evaluator resolves from disk.
pub fn eval_named_files(
    sources: &[(&Path, &str)],
    defines: &[String],
) -> Result<Vec<Value>, Error> {
    let sources: Vec<Source> = sources
        .iter()
        .map(|(path, code)| Source {
            display: path.display().to_string(),
            code: code.to_string(),
            path: Some(path.to_path_buf()),
        })
        .collect();
    eval_program(&sources, defines)
}

/// Evaluate real manifest files by path as one program. Error locations name
/// the files as given, and imports of sibling packages resolve relative to
/// each manifest file.
pub fn eval_files(paths: &[&Path], defines: &[String]) -> Result<Vec<Value>, Error> {
    let mut sources = Vec::new();
    for path in paths {
        let code = std::fs::read_to_string(path)
            .map_err(|e| Error::Manifest(format!("{}: {e}", path.display())))?;
        sources.push(Source {
            display: path.display().to_string(),
            code,
            path: Some(path.to_path_buf()),
        });
    }
    eval_program(&sources, defines)
}

/// True when `code` has a top-level `import fleetr` (also `import fleetr as f`).
/// Line-based: a commented-out import does not count, but an import-looking
/// line inside a multi-line string would; that only switches the manifest to
/// the import form, where unqualified schema names then fail loudly instead of
/// evaluating wrongly.
fn imports_fleetr(code: &str) -> bool {
    code.lines().any(|line| {
        let mut tokens = line.split_whitespace();
        tokens.next() == Some("import")
            && tokens.next().is_some_and(|t| {
                let t = t.trim_end_matches(';');
                t == "fleetr" || t.starts_with("fleetr.")
            })
    })
}

/// KCL system modules (`STANDARD_SYSTEM_MODULES` in kcl-sema, kcl
/// v0.13.3). They resolve in the un-imported form too, so an error naming
/// one is never an unresolved sibling import: `import math` followed by
/// `math.nope` fails with the same "attribute ... not found in 'module
/// 'math''" wording as an unresolved sibling, and must not get the hint.
/// A sibling package shadowing one of these names cannot be reached by a
/// plain import anyway; a relative import (`.math`) still counts below.
const SYSTEM_MODULES: [&str; 16] = [
    "base32",
    "base64",
    "collection",
    "crypto",
    "datetime",
    "duration",
    "file",
    "json",
    "manifests",
    "math",
    "net",
    "regex",
    "runtime",
    "template",
    "units",
    "yaml",
];

/// Import targets that can only be sibling packages, as written (`helper`,
/// `helper.sub`, `.helper`): everything except `fleetr` itself and the
/// system modules above. Line-based like [`imports_fleetr`]: a
/// commented-out import does not count.
fn other_imports(code: &str) -> Vec<String> {
    code.lines()
        .filter_map(|line| {
            let mut tokens = line.split_whitespace();
            if tokens.next() != Some("import") {
                return None;
            }
            let target = tokens.next()?.trim_end_matches(';');
            let top = target.split('.').next().unwrap_or("");
            let sibling =
                target.starts_with('.') || (top != "fleetr" && !SYSTEM_MODULES.contains(&top));
            sibling.then(|| target.to_string())
        })
        .collect()
}

/// Hint appended when a sibling import cannot resolve in the un-imported
/// form (see the `shortcut:` in [`eval_program`]).
const SIBLING_IMPORT_HINT: &str = concat!(
    "hint: sibling package imports require the manifest to also `import fleetr`; ",
    "add `import fleetr` to switch to the form where sibling packages resolve ",
    "beside the manifest"
);

/// True when `msg` is the evaluator failing to resolve one of `imports`,
/// rather than an unrelated failure (a type error, a failed `check:`) in a
/// manifest that happens to import something. The evaluator's wording is
/// matched loosely, but the import target must be named in the message.
fn is_unresolved_import(msg: &str, imports: &[String]) -> bool {
    const RESOLUTION_FAILURES: [&str; 9] = [
        "cannotfindmodule",
        "cannot find",
        "not found",
        "failed to load",
        "no such file",
        "does not exist",
        "unresolved",
        "module not found",
        "cannot resolve",
    ];
    let lower = msg.to_lowercase();
    RESOLUTION_FAILURES.iter().any(|p| lower.contains(p))
        && imports.iter().any(|target| {
            // `.helper` and `helper.sub` are named by their top-level package.
            let top = target
                .trim_start_matches('.')
                .split('.')
                .next()
                .unwrap_or("");
            !top.is_empty() && msg.contains(top)
        })
}

/// Append [`SIBLING_IMPORT_HINT`] to an un-imported-form evaluation error
/// when it is an unresolved sibling import; otherwise return it unchanged.
/// The original error text is kept, ahead of the hint.
fn with_sibling_hint(msg: String, imports: &[String]) -> String {
    if is_unresolved_import(&msg, imports) {
        format!("{msg}\n{SIBLING_IMPORT_HINT}")
    } else {
        msg
    }
}

/// FNV-1a hash, stable across runs and releases (unlike `DefaultHasher`), so
/// the cache directory name only changes when the schema does.
fn schema_hash(schema: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in schema.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Write `body` to `path` unless it already holds exactly that, via a
/// unique temporary file and rename so concurrent evaluations never see a
/// half-written package.
fn write_if_changed(path: &Path, body: &str) -> Result<(), Error> {
    if std::fs::read_to_string(path).is_ok_and(|old| old == body) {
        return Ok(());
    }
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{n}", std::process::id()));
    std::fs::write(&tmp, body)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Error::Manifest(format!(
                "cannot materialise the fleetr KCL package at {}: {e}",
                path.display()
            ))
        })
}

/// Materialise `<cache>/fleetr/kcl-<schema hash>/{kcl.mod,fleetr/fleetr.k}` and
/// return its root. The cache base is `$XDG_CACHE_HOME`, else `$HOME/.cache`,
/// else the system temp directory.
fn package_dir(schema: &str) -> Result<PathBuf, Error> {
    let base = match std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => match std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            Some(home) => PathBuf::from(home).join(".cache"),
            None => std::env::temp_dir(),
        },
    };
    let root = base
        .join("fleetr")
        .join(format!("kcl-{:016x}", schema_hash(schema)));
    std::fs::create_dir_all(root.join("fleetr")).map_err(|e| {
        Error::Manifest(format!(
            "cannot materialise the fleetr KCL package at {}: {e}",
            root.display()
        ))
    })?;
    write_if_changed(&root.join("kcl.mod"), KCL_MOD)?;
    write_if_changed(&root.join("fleetr").join(SCHEMA_FILE), schema)?;
    Ok(root)
}

/// Append relabels for the package forms the evaluator derives from
/// [`VIRTUAL_DIR`], beyond the virtual file names themselves. A relative
/// sibling import (`.helper`) in the un-imported form fails naming the
/// virtual package: `pkgpath .fleetr-virtual-manifest.helper`,
/// `Cannot find the module .helper from fleetr-virtual-manifest/helper`,
/// `module '.fleetr-virtual-manifest.helper'`. Stripping the virtual
/// package prefix leaves the import as the user wrote it (`.helper`,
/// `helper`); a bare mention of the package becomes `manifest`. Call this
/// after the virtual file relabels, which must match first.
fn push_virtual_package_relabels(relabels: &mut Vec<(String, String)>) {
    for (from, to) in [
        (format!("{VIRTUAL_DIR}/"), String::new()),
        (format!("{VIRTUAL_PACKAGE}/"), String::new()),
        (format!(".{VIRTUAL_PACKAGE}."), ".".to_string()),
        (format!("{VIRTUAL_PACKAGE}."), String::new()),
        (format!(".{VIRTUAL_PACKAGE}"), ".".to_string()),
        (VIRTUAL_PACKAGE.to_string(), "manifest".to_string()),
    ] {
        relabels.push((from, to));
    }
}

fn eval_program(sources: &[Source], defines: &[String]) -> Result<Vec<Value>, Error> {
    if sources.is_empty() {
        return Err(Error::Manifest(
            "KCL manifest has no files to evaluate".to_string(),
        ));
    }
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
    let schema = fleetr_schema::generate();
    // Relabel evaluator-internal names back to the manifest's own names.
    let mut relabels: Vec<(String, String)> = Vec::new();
    let mut exec = ExecProgramArgs {
        args,
        disable_none: true,
        ..Default::default()
    };
    let imported = sources.iter().any(|s| imports_fleetr(&s.code));
    // Sibling imports only fail to resolve in the un-imported form; in the
    // import form a missing sibling is a plain missing package, no hint.
    let sibling_imports: Vec<String> = if imported {
        Vec::new()
    } else {
        sources
            .iter()
            .flat_map(|s| other_imports(&s.code))
            .collect()
    };
    if imported {
        // Import form: the schema lives on disk as package `fleetr`. Passing it
        // as an external package (not only `work_dir`) is what lets a manifest
        // outside the package directory import it: the loader otherwise looks
        // for `fleetr/` beside the manifest file (probed against kcl v0.13.3).
        let root = package_dir(&schema)?;
        exec.work_dir = root.display().to_string();
        exec.external_pkgs = vec![ExternalPkg {
            pkg_name: "fleetr".to_string(),
            pkg_path: root.join("fleetr").display().to_string(),
        }];
        if sources.iter().all(|s| s.path.is_some()) {
            // Real paths with supplied text: sibling imports resolve
            // relative to each manifest, and the supplied text is evaluated
            // even when it differs from disk (probed against kcl v0.13.3;
            // the caller owns reading). The evaluator anchors a relative
            // filename at `work_dir` (the schema package cache), not the
            // process cwd, so `-f main.k` would miss its sibling packages:
            // absolutise before handing it over, and relabel the absolute
            // form back so error locations name the file as given.
            for s in sources {
                let path = s.path.as_deref().expect("checked above");
                let absolute = std::path::absolute(path)
                    .map_err(|e| Error::Manifest(format!("{}: {e}", s.display)))?;
                let name = absolute.display().to_string();
                if name != s.display {
                    relabels.push((name.clone(), s.display.clone()));
                }
                exec.k_filename_list.push(name);
                exec.k_code_list.push(s.code.clone());
            }
        } else {
            for (i, s) in sources.iter().enumerate() {
                let virtual_name = format!("{VIRTUAL_DIR}/{i}.k");
                relabels.push((virtual_name.clone(), s.display.clone()));
                exec.k_filename_list.push(virtual_name);
                exec.k_code_list.push(s.code.clone());
            }
            push_virtual_package_relabels(&mut relabels);
        }
    } else {
        // Un-imported form: the schema joins the manifest's package in memory.
        // shortcut: sibling package imports do not resolve in this form (the
        // virtual names have no directory to resolve against, and giving the
        // evaluator the real path alongside the virtual schema evaluates to
        // an empty program, probed against kcl v0.13.3); manifests that import
        // sibling packages also `import fleetr`. Revisit if the evaluator
        // learns to anchor in-memory sources at a directory.
        // hypothesis (verified by the `real_path` tests): when the name given
        // to the evaluator exists on disk it is resolved as a real file and
        // the supplied text is not evaluated, giving an empty result.
        // Evaluate under names that cannot exist and put the real names back
        // into error locations. The schema file name is virtual too: a
        // `fleetr.k` in the working directory would otherwise replace the
        // generated schema.
        let virtual_schema = format!("{VIRTUAL_DIR}/{SCHEMA_FILE}");
        relabels.push((virtual_schema.clone(), SCHEMA_FILE.to_string()));
        exec.k_filename_list.push(virtual_schema);
        exec.k_code_list.push(schema);
        for (i, s) in sources.iter().enumerate() {
            let virtual_name = format!("{VIRTUAL_DIR}/{i}.k");
            relabels.push((virtual_name.clone(), s.display.clone()));
            exec.k_filename_list.push(virtual_name);
            exec.k_code_list.push(s.code.clone());
        }
        push_virtual_package_relabels(&mut relabels);
    }
    let relabel = |msg: String| {
        let mut msg = msg;
        for (from, to) in &relabels {
            msg = msg.replace(from, to);
        }
        msg.trim().to_string()
    };
    // A type error comes back as `Err`, a failed `check:` as `Ok` with a message;
    // both are failures.
    let result = match API::default().exec_program(&exec) {
        Err(e) => {
            return Err(Error::Manifest(with_sibling_hint(
                relabel(format!("{e:#}")),
                &sibling_imports,
            )))
        }
        Ok(r) if !r.err_message.is_empty() => {
            return Err(Error::Manifest(with_sibling_hint(
                relabel(r.err_message),
                &sibling_imports,
            )))
        }
        Ok(r) => r,
    };
    collect_objects(&result.json_result)
}

/// Every top-level value that is an object with a `kind`, or a list of such
/// objects; other top-level values (helpers) are ignored. A list with some but
/// not all items having a `kind`, or a manifest yielding no objects, is an
/// error.
fn collect_objects(json_result: &str) -> Result<Vec<Value>, Error> {
    let top: Value = serde_json::from_str(json_result)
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
