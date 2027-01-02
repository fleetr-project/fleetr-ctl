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
//! (`import helper` with `helper/helper.k` next to the manifest), in either
//! form. In the un-imported form that takes a temporary package directory
//! holding the schema and the manifest texts, with the manifest's directory
//! entries linked beside them (see `materialise_sibling_package`), as does a
//! manifest beside the editor-completion layout (a local `fleetr/` schema
//! copy next to it), whose copy must not duplicate the provided package. A caller
//! holding manifest texts rather than files can anchor them at the directory
//! their sibling packages live beside instead (see
//! [`eval_sources_anchored`]), which takes the same temporary package in
//! either form, as does an unanchored in-memory source whose name carries
//! a directory (`manifests/main.k`): that directory is where its sibling
//! packages live. Only a bare in-memory name (`main.k`, `buffer-1`) has no
//! directory to link or anchor at, so its sibling imports keep failing in
//! either form, with a hint to name it with its directory, anchor it, or
//! evaluate the manifest from its real path.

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
/// where sibling imports resolve: the real path when it came from disk, or
/// the anchor directory for an in-memory text evaluated as if it were a
/// manifest file beside that directory. At most one of the two is set.
struct Source {
    display: String,
    code: String,
    path: Option<PathBuf>,
    anchor: Option<PathBuf>,
}

/// The directory sibling imports of `source` resolve beside, as a path to
/// list and as the spelling error locations should carry for entries in it
/// (the anchor as given, or the directory part of the manifest path or
/// in-memory name as given). `None` only for an in-memory source whose
/// name carries no directory: there is nowhere its siblings could live.
fn sibling_dir(source: &Source) -> Option<(PathBuf, String)> {
    if let Some(anchor) = &source.anchor {
        let shown = anchor.display().to_string();
        return Some((anchor.clone(), shown.trim_end_matches('/').to_string()));
    }
    if let Some(path) = source.path.as_deref() {
        let dir = path.parent().unwrap_or(Path::new(""));
        let shown = Path::new(&source.display)
            .parent()
            .map(|d| d.display().to_string())
            .unwrap_or_default();
        return Some((dir.to_path_buf(), shown));
    }
    // Unanchored in-memory source: the directory in its name, if any, is
    // where its sibling packages live, so it anchors them exactly as an
    // explicit anchor would. A bare name has no directory part.
    let dir = Path::new(&source.display).parent()?;
    (!dir.as_os_str().is_empty()).then(|| (dir.to_path_buf(), dir.display().to_string()))
}

/// Evaluate `code` (named `filename` in error locations). `defines` are
/// `NAME=VALUE` pairs readable with `option("NAME")`.
pub fn eval(filename: &str, code: &str, defines: &[String]) -> Result<Vec<Value>, Error> {
    eval_sources(&[(filename, code)], defines)
}

/// Evaluate several manifest texts as one program; each is named in error
/// locations by the name paired with it. A name carrying a directory
/// (`manifests/main.k`) also anchors sibling package imports at that
/// directory, in both forms, exactly as [`eval_sources_anchored`] does;
/// the supplied text is evaluated, never a same-named file there. A bare
/// name has no directory to resolve siblings against.
pub fn eval_sources(sources: &[(&str, &str)], defines: &[String]) -> Result<Vec<Value>, Error> {
    let sources: Vec<Source> = sources
        .iter()
        .map(|(name, code)| Source {
            display: name.to_string(),
            code: code.to_string(),
            path: None,
            anchor: None,
        })
        .collect();
    eval_program(&sources, defines)
}

/// Evaluate several manifest texts as one program, as if they were manifest
/// files beside `anchor_dir`: sibling packages beside the anchor
/// (`import helper` with `helper/helper.k` in `anchor_dir`) resolve in both
/// the `import fleetr` and un-imported forms. The supplied texts are what
/// gets evaluated, never a same-named file in `anchor_dir`; error locations
/// keep the display names paired with each text, while errors inside a
/// sibling package name its real path under `anchor_dir` as given.
pub fn eval_sources_anchored(
    anchor_dir: &Path,
    sources: &[(&str, &str)],
    defines: &[String],
) -> Result<Vec<Value>, Error> {
    let sources: Vec<Source> = sources
        .iter()
        .map(|(name, code)| Source {
            display: name.to_string(),
            code: code.to_string(),
            path: None,
            anchor: Some(anchor_dir.to_path_buf()),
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
            anchor: None,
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
            anchor: None,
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

/// Hint appended when a sibling import cannot resolve because the source
/// has no real path to anchor it at (see the `shortcut:` in
/// [`eval_program`]).
const SIBLING_IMPORT_HINT: &str = concat!(
    "hint: sibling package imports resolve beside a manifest file on disk; ",
    "evaluate the manifest from its real path, anchor the in-memory source ",
    "at its directory, or name it with its directory (a bare in-memory ",
    "name has no directory to resolve against, in either form)"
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

/// Append [`SIBLING_IMPORT_HINT`] to an evaluation error when it is an
/// unresolved sibling import; otherwise return it unchanged.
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

/// Append relabels for the package forms the evaluator derives from a
/// package directory `dir` whose last component is `package`, beyond the
/// file names themselves. A relative sibling import (`.helper`) that fails
/// names the package: `pkgpath .fleetr-virtual-manifest.helper`,
/// `Cannot find the module .helper from fleetr-virtual-manifest/helper`,
/// `module '.fleetr-virtual-manifest.helper'`. Stripping the package
/// prefix leaves the import as the user wrote it (`.helper`, `helper`); a
/// bare mention of the package becomes `manifest`. Call this after the
/// file relabels, which must match first.
fn push_package_relabels(relabels: &mut Vec<(String, String)>, dir: &str, package: &str) {
    for (from, to) in [
        (format!("{dir}/"), String::new()),
        (format!("{package}/"), String::new()),
        (format!(".{package}."), ".".to_string()),
        (format!("{package}."), String::new()),
        (format!(".{package}"), ".".to_string()),
        (package.to_string(), "manifest".to_string()),
    ] {
        relabels.push((from, to));
    }
}

/// A temporary package directory, removed on drop (success and failure
/// alike). Removing it removes the symlinks inside it, never their targets.
struct TempPackage {
    root: PathBuf,
}

impl Drop for TempPackage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The name source `i` is written under in the temporary package. Indexed,
/// so two manifests sharing a basename (or one named `fleetr.k`) cannot
/// collide with each other or with the schema; error locations are
/// relabelled back to the names as given.
fn temp_source_name(i: usize) -> String {
    format!("fleetr-manifest-{i}.k")
}

/// Materialise `sources` as a temporary package so sibling imports resolve:
/// the manifest texts (and, in the un-imported form, the generated schema)
/// are written into a fresh directory, and every entry of each manifest's
/// own directory (or anchor directory) is symlinked beside them. Linking
/// the whole directory (not
/// only the packages the manifest imports directly) is what lets a sibling
/// package's own plain imports resolve too: the evaluator anchors those at
/// the package root, not at the sibling's real location (probed against
/// kcl v0.13.3, as were the plain and relative `.helper` forms and a
/// single-file `helper.k` sibling; a stray `.k` file in the package root
/// is not loaded unless imported). Three entries are never linked: the
/// `fleetr` package directory and a flat `fleetr.k` (the editor-completion
/// layout puts a copy of the schema beside the manifest; linking it would
/// duplicate the `fleetr` module ctl itself provides, and the embedded
/// schema is authoritative for evaluation even when the editor copy has
/// drifted) and `kcl.mod` (its package name and dependencies are the
/// manifest directory's, not this program's). Giving the evaluator the real paths
/// alongside a virtual schema instead evaluates to an empty program, and
/// `work_dir` alone does not anchor virtual names (both probed).
///
/// Returns the guard, the evaluator file names (schema first), and the
/// relabels back to the names as given. `Ok(None)` when the form cannot be
/// represented faithfully — manifests in different directories whose
/// entries collide under one name with different targets, or a platform
/// without symlinks — and the caller falls back to the virtual form with
/// its hint.
/// What `materialise_sibling_package` hands back: the guard, the evaluator
/// file names, and the relabels.
type SiblingPackage = (TempPackage, Vec<String>, Vec<(String, String)>);

#[cfg(unix)]
fn materialise_sibling_package(
    sources: &[Source],
    schema: &str,
    include_schema: bool,
) -> Result<Option<SiblingPackage>, Error> {
    use std::collections::BTreeMap;
    // Entry name -> (absolute target, directory part of the name as given).
    let mut entries: BTreeMap<String, (PathBuf, String)> = BTreeMap::new();
    for s in sources {
        let (dir, display_dir) = sibling_dir(s).expect("caller checked rooted sources");
        let shown_dir = if display_dir.is_empty() {
            ".".to_string()
        } else {
            display_dir.clone()
        };
        let dir =
            std::path::absolute(&dir).map_err(|e| Error::Manifest(format!("{shown_dir}: {e}")))?;
        let listing = std::fs::read_dir(&dir).map_err(|e| {
            Error::Manifest(format!("cannot list {shown_dir} for sibling packages: {e}"))
        })?;
        for entry in listing {
            let entry = entry.map_err(|e| {
                Error::Manifest(format!("cannot list {shown_dir} for sibling packages: {e}"))
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == SCHEMA_FILE
                || name == "fleetr"
                || name == "kcl.mod"
                || (0..sources.len()).any(|j| name == temp_source_name(j))
            {
                continue;
            }
            let target = dir.join(&name);
            match entries.get(&name) {
                // The same entry reached from two manifests in one
                // directory is fine; one name for two different targets
                // cannot be represented in a single package directory.
                Some((old, _)) if canonical(old) != canonical(&target) => return Ok(None),
                Some(_) => {}
                None => {
                    entries.insert(name, (target, display_dir.clone()));
                }
            }
        }
    }
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = loop {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("fleetr-manifest-{}-{n}", std::process::id()));
        // Mode 0700 from creation: the directory holds copies of the
        // manifest texts and links to every entry beside them, so other
        // local users must not list or read it even when the manifest
        // directory itself is private.
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => break root,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(Error::Manifest(format!(
                    "cannot materialise the manifest package at {}: {e}",
                    root.display()
                )))
            }
        }
    };
    let package = TempPackage { root };
    // The creation mode is still masked by umask; pin it to exactly 0700
    // before anything is written inside (the guard cleans up on error).
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&package.root, std::fs::Permissions::from_mode(0o700)).map_err(
            |e| {
                Error::Manifest(format!(
                    "cannot materialise the manifest package at {}: {e}",
                    package.root.display()
                ))
            },
        )?;
    }
    let write = |name: &str, body: &str| -> Result<PathBuf, Error> {
        let path = package.root.join(name);
        std::fs::write(&path, body).map_err(|e| {
            Error::Manifest(format!(
                "cannot materialise the manifest package at {}: {e}",
                path.display()
            ))
        })?;
        Ok(path)
    };
    let mut filenames = Vec::new();
    let mut relabels: Vec<(String, String)> = Vec::new();
    if include_schema {
        let schema_path = write(SCHEMA_FILE, schema)?;
        relabels.push((schema_path.display().to_string(), SCHEMA_FILE.to_string()));
        filenames.push(schema_path.display().to_string());
    }
    for (i, s) in sources.iter().enumerate() {
        let path = write(&temp_source_name(i), &s.code)?;
        relabels.push((path.display().to_string(), s.display.clone()));
        filenames.push(path.display().to_string());
    }
    for (name, (target, display_dir)) in &entries {
        std::os::unix::fs::symlink(target, package.root.join(name)).map_err(|e| {
            Error::Manifest(format!(
                "cannot link sibling package {} into the manifest package: {e}",
                target.display()
            ))
        })?;
        // Errors inside a sibling name its canonical real path (the
        // evaluator resolves the symlink); put it back in the spelling the
        // manifest was given in.
        let shown = if display_dir.is_empty() {
            name.clone()
        } else {
            format!("{display_dir}/{name}")
        };
        relabels.push((canonical(target).display().to_string(), shown.clone()));
        relabels.push((target.display().to_string(), shown));
    }
    // A missing sibling is named under the temporary root; anchor it at the
    // first manifest's directory (or anchor) as given instead.
    let first_dir = sibling_dir(&sources[0])
        .map(|(_, shown)| shown)
        .unwrap_or_default();
    let prefix = if first_dir.is_empty() {
        String::new()
    } else {
        format!("{first_dir}/")
    };
    relabels.push((format!("{}/", package.root.display()), prefix));
    let package_name = package
        .root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    push_package_relabels(
        &mut relabels,
        &package.root.display().to_string(),
        &package_name,
    );
    Ok(Some((package, filenames, relabels)))
}

/// `path` canonicalised, or itself when that fails (a dangling symlink
/// beside the manifest is linked as-is and only errors if imported).
#[cfg(unix)]
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(not(unix))]
fn materialise_sibling_package(
    _sources: &[Source],
    _schema: &str,
    _include_schema: bool,
) -> Result<Option<SiblingPackage>, Error> {
    Ok(None)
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
    // Sibling imports fail to resolve whenever a source has no directory
    // to resolve against (no real path, no anchor, and a bare in-memory
    // name), in either form: such sources evaluate under virtual names.
    // Collect the imports for the hint (and to
    // decide whether to materialise the temporary package below); the
    // branches where a real path or an anchor resolves the imports clear
    // the list, since a missing sibling there is a plain missing package,
    // no hint.
    let mut sibling_imports: Vec<String> = sources
        .iter()
        .flat_map(|s| other_imports(&s.code))
        .collect();
    // Held until evaluation finishes so the temporary package (when the
    // un-imported sibling form below materialises one) outlives it.
    let mut temp_package: Option<TempPackage> = None;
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
        // Two rooted forms evaluate from the temporary package (linked
        // directory entries beside the supplied texts; the schema still
        // arrives as the external `fleetr` package above):
        // - in-memory texts with sibling imports and a directory to
        //   resolve them against (an explicit anchor, or the directory in
        //   the source's name), so siblings resolve beside it and a
        //   same-named file there is never evaluated instead;
        // - any rooted source beside the editor-completion layout (a
        //   local `fleetr/` package or flat `fleetr.k` next to the
        //   manifest): evaluating at the real path would find the
        //   `fleetr` module twice, in the manifest's own package and in
        //   the vendor package, while the temporary package links
        //   everything except the entries ctl itself provides.
        // A missing sibling in either form is a plain missing package: no
        // hint. When the package cannot be materialised (colliding
        // entries, no symlinks), fall through to the forms below.
        // The editor-layout probe reads a directory from disk, so it
        // only applies to sources that name one explicitly (a real path
        // or an anchor); an unanchored source named with a directory
        // reaches the temporary package through its sibling imports
        // below, and without them keeps evaluating virtually.
        let explicitly_rooted = sources
            .iter()
            .all(|s| s.path.is_some() || s.anchor.is_some());
        let editor_layout = explicitly_rooted
            && sources.iter().any(|s| {
                sibling_dir(s).is_some_and(|(dir, _)| {
                    dir.join("fleetr").exists() || dir.join(SCHEMA_FILE).exists()
                })
            });
        let mut temp_form = false;
        if editor_layout
            || (!sibling_imports.is_empty()
                && sources.iter().all(|s| sibling_dir(s).is_some())
                && !sources.iter().all(|s| s.path.is_some()))
        {
            if let Some((package, filenames, package_relabels)) =
                materialise_sibling_package(sources, &schema, false)?
            {
                exec.k_filename_list = filenames;
                exec.k_code_list
                    .extend(sources.iter().map(|s| s.code.clone()));
                relabels.extend(package_relabels);
                temp_package = Some(package);
                sibling_imports.clear();
                temp_form = true;
            }
        }
        if temp_form {
            // Filenames and code are set above.
        } else if sources.iter().all(|s| s.path.is_some()) {
            // A missing sibling here is a plain missing package: no hint.
            sibling_imports.clear();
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
            push_package_relabels(&mut relabels, VIRTUAL_DIR, VIRTUAL_PACKAGE);
        }
    } else if let Some((package, filenames, package_relabels)) =
        if sibling_imports.is_empty() || !sources.iter().all(|s| sibling_dir(s).is_some()) {
            None
        } else {
            // Un-imported form with sibling imports and a directory for
            // every source (real paths, anchored texts, or in-memory names
            // carrying their directory): the schema joins the manifest's
            // package in a temporary directory with that directory's entries
            // linked beside it, so sibling packages resolve (see
            // `materialise_sibling_package`).
            materialise_sibling_package(sources, &schema, true)?
        }
    {
        exec.work_dir = package.root.display().to_string();
        exec.k_filename_list = filenames;
        exec.k_code_list.push(schema);
        exec.k_code_list
            .extend(sources.iter().map(|s| s.code.clone()));
        relabels.extend(package_relabels);
        temp_package = Some(package);
        // A missing sibling here is a plain missing package, as in the
        // import form: no hint.
        sibling_imports.clear();
    } else {
        // Un-imported form: the schema joins the manifest's package in memory.
        // shortcut: sibling package imports do not resolve for an
        // in-memory source whose name carries no directory, in either
        // form (the virtual names have no directory to resolve against,
        // and giving the evaluator the real path alongside the virtual
        // schema evaluates to an empty program, probed against kcl
        // v0.13.3). Sources with real paths, anchored in-memory sources
        // (`eval_sources_anchored`), and unanchored sources named with
        // their directory all resolve siblings in both forms, the last
        // two through the temporary-package form. What remains is only
        // the bare name, which names nowhere a sibling could live;
        // revisit if a caller ever needs it anchored implicitly (for
        // example at the process working directory).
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
        push_package_relabels(&mut relabels, VIRTUAL_DIR, VIRTUAL_PACKAGE);
    }
    let _ = &temp_package;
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("fleetr-ctl-kcl-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn source(dir: &Path) -> Source {
        Source {
            display: dir.join("main.k").display().to_string(),
            code: "import helper\n".to_string(),
            path: Some(dir.join("main.k")),
            anchor: None,
        }
    }

    #[test]
    fn sibling_package_is_cleaned_up_and_links_survive() {
        let dir = scratch("cleanup");
        std::fs::create_dir_all(dir.join("helper")).unwrap();
        std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
        std::fs::write(dir.join("fleetr.k"), "bogus\n").unwrap();
        let (package, filenames, _) =
            materialise_sibling_package(&[source(&dir)], "schema\n", true)
                .unwrap()
                .expect("one directory cannot collide");
        let root = package.root.clone();
        assert_eq!(
            std::fs::read_to_string(root.join(SCHEMA_FILE)).unwrap(),
            "schema\n",
            "the generated schema is not shadowed by the sibling fleetr.k"
        );
        assert!(root.join("helper/helper.k").exists());
        assert_eq!(filenames.len(), 2);
        drop(package);
        assert!(!root.exists(), "temporary package removed on drop");
        assert_eq!(
            std::fs::read_to_string(dir.join("helper/helper.k")).unwrap(),
            "replicas = 7\n",
            "removing the package removes links, not their targets"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sibling_package_root_is_private() {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch("private");
        std::fs::create_dir_all(dir.join("helper")).unwrap();
        std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
        let (package, _, _) = materialise_sibling_package(&[source(&dir)], "schema\n", true)
            .unwrap()
            .expect("one directory cannot collide");
        let mode = std::fs::metadata(&package.root).unwrap().mode() & 0o777;
        assert_eq!(
            mode, 0o700,
            "temporary package root has no group/other permission bits"
        );
        drop(package);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn colliding_sibling_entries_fall_back() {
        // Two manifests in different directories, each with its own
        // `helper`: one package directory cannot hold both.
        let a = scratch("collide-a");
        let b = scratch("collide-b");
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir.join("helper")).unwrap();
            std::fs::write(dir.join("helper/helper.k"), "replicas = 7\n").unwrap();
        }
        let got = materialise_sibling_package(&[source(&a), source(&b)], "schema\n", true).unwrap();
        assert!(got.is_none());
        std::fs::remove_dir_all(&a).ok();
        std::fs::remove_dir_all(&b).ok();
    }
}
