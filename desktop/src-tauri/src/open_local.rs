//! The `open_local_path` command: opening a local file from rendered
//! markdown with the safety decisions the opener plugin's glob scope
//! cannot express. Everything is decided HERE, in one place:
//!
//! - only absolute paths (`/`); the front end decodes percent-encoding
//!   once and this command never decodes again;
//! - a missing path gets ONE trailing `:line(:column)?` strip retry;
//! - symlinks resolve through canonicalize and the REAL target is
//!   classified;
//! - a whitelist of document/code/image/media/archive extensions opens
//!   directly; everything else — scripts, unknown or missing extensions,
//!   bundle directories — is only revealed in Finder, never executed
//!   through `open`.

use serde::Serialize;
use std::path::{Path, PathBuf};
use tauri::AppHandle;
use tauri_plugin_opener::OpenerExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Open,
    Reveal,
}

#[derive(Serialize)]
pub struct OpenLocalResult {
    action: &'static str,
    path: String,
}

/// Extensions whose files open directly in the default application
/// (lowercase, without the dot). Scripts and executables are absent on
/// purpose: `.py .rb .pl .php .js .mjs .cjs .sh .bash .zsh .fish
/// .command .tool .scpt .applescript .osascript .jar .terminal .webloc
/// .fileloc .inetloc .mpkg .osax .prefpane .mobileconfig` and everything
/// unknown fall to reveal. There is no separate reveal list — outside
/// the whitelist IS reveal.
const OPEN_EXTENSIONS: &[&str] = &[
    // text / configuration
    "txt", "md", "markdown", "json", "jsonl", "toml", "yaml", "yml", "xml", "csv", "tsv", "log",
    "conf", "cfg", "ini", "plist", // code (no script-type extensions)
    "rs", "ts", "tsx", "swift", "c", "h", "cpp", "hpp", "cc", "m", "mm", "go", "java", "kt", "css",
    "html", "htm", "sql", "r", "lua", "vim", "el", "lisp", "clj", "scala", "hs", "ml", "fs",
    "dart", "zig", // images
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "heic", "svg", "ico", "icns", "tiff",
    // documents
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "pages", "numbers", "key", "rtf", "odt",
    "epub", // audio/video/archives
    "mp3", "m4a", "wav", "aac", "flac", "mp4", "mov", "m4v", "webm", "avi", "mkv", "zip", "gz",
    "tar",
];

/// One trailing `:line` or `:line:column` suffix, as editors print them.
fn strip_line_suffix(input: &str) -> Option<&str> {
    let (base, last) = input.rsplit_once(':')?;
    if last.is_empty() || !last.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // `:line:column` — strip once more when the new base ends in `:line`.
    if let Some((base2, mid)) = base.rsplit_once(':') {
        if !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit()) {
            return Some(base2);
        }
    }
    Some(base)
}

fn classify(path: &Path, meta: &std::fs::Metadata) -> Action {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    if meta.is_dir() {
        // An extensionless directory is an ordinary folder and opens in
        // Finder; a directory WITH an extension is a potential bundle
        // (.app/.pkg/.workflow/unknown) — reveal only, never `open`.
        return if extension.is_none() {
            Action::Open
        } else {
            Action::Reveal
        };
    }
    if !meta.is_file() {
        // Anything that is neither a directory nor a regular file — a
        // unix domain socket, fifo or device node — never goes through
        // `open`: the whitelist is for regular documents only.
        return Action::Reveal;
    }
    match extension {
        Some(ext) if OPEN_EXTENSIONS.contains(&ext.as_str()) => Action::Open,
        _ => Action::Reveal,
    }
}

/// Validation, existence probe, line-suffix retry and canonicalization:
/// the pure part of the command, unit-tested without any GUI.
fn resolve(input: &str) -> Result<(PathBuf, Action), String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(crate::lang::tr("路径为空"));
    }
    if trimmed.contains('\0') {
        return Err(crate::lang::tr("路径包含 NUL 字符"));
    }
    if !trimmed.starts_with('/') {
        return Err(crate::lang::tr_args("只接受以 / 开头的绝对路径：{{v0}}", &[trimmed]));
    }
    // Only a genuine not-found may retry with the `:line(:column)`
    // suffix stripped — exactly once. Every other probe error
    // (ENAMETOOLONG, permissions, ...) is returned as-is: mistaking an
    // overlong name for a missing file would strip the suffix and open
    // a DIFFERENT file that happens to exist at the base name.
    let probe = |p: &str| -> Result<bool, String> {
        match std::fs::symlink_metadata(p) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(crate::lang::tr_args("无法访问路径 {{v0}}：{{v1}}", &[p, &error.to_string()])),
        }
    };
    let candidate: String = if probe(trimmed)? {
        trimmed.to_owned()
    } else if let Some(stripped) = strip_line_suffix(trimmed) {
        if probe(stripped)? {
            stripped.to_owned()
        } else {
            return Err(crate::lang::tr_args("文件不存在：{{v0}}", &[trimmed]));
        }
    } else {
        return Err(crate::lang::tr_args("文件不存在：{{v0}}", &[trimmed]));
    };
    let canonical = std::fs::canonicalize(&candidate)
        .map_err(|error| crate::lang::tr_args("无法解析路径 {{v0}}：{{v1}}", &[&candidate, &error.to_string()]))?;
    let meta = std::fs::metadata(&canonical)
        .map_err(|error| crate::lang::tr_args("无法读取路径 {{v0}} 的类型：{{v1}}", &[&canonical.display().to_string(), &error.to_string()]))?;
    let action = classify(&canonical, &meta);
    Ok((canonical, action))
}

#[tauri::command]
pub async fn open_local_path(app: AppHandle, path: String) -> Result<OpenLocalResult, String> {
    // `open` on macOS waits for the child to exit, so the filesystem work
    // and the plugin call run on the blocking pool, never the runtime's
    // async worker threads.
    tokio::task::spawn_blocking(move || {
        let (canonical, action) = resolve(&path)?;
        let opener = app.opener();
        match action {
            Action::Open => opener
                .open_path(canonical.display().to_string(), None::<&str>)
                .map_err(|error| crate::lang::tr_args("打不开 {{v0}}：{{v1}}", &[&canonical.display().to_string(), &error.to_string()]))?,
            Action::Reveal => opener.reveal_item_in_dir(&canonical).map_err(|error| {
                crate::lang::tr_args("无法在 Finder 中显示 {{v0}}：{{v1}}", &[&canonical.display().to_string(), &error.to_string()])
            })?,
        }
        Ok(OpenLocalResult {
            action: match action {
                Action::Open => "opened",
                Action::Reveal => "revealed",
            },
            path: canonical.display().to_string(),
        })
    })
    .await
    .map_err(|error| crate::lang::tr_args("open_local_path 任务失败：{{v0}}", &[&error.to_string()]))?
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "open-local-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&root).unwrap();
            // macOS temp dirs live under /private: canonicalize the root
            // so comparisons match canonical output.
            let root = std::fs::canonicalize(root).unwrap();
            Fixture { root }
        }
        fn file(&self, name: &str) -> PathBuf {
            let path = self.root.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, b"x").unwrap();
            path
        }
        fn dir(&self, name: &str) -> PathBuf {
            let path = self.root.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn action_of(fixture: &Fixture, name: &str) -> Action {
        let input = fixture.root.join(name).display().to_string();
        let (_, action) = resolve(&input).unwrap_or_else(|e| panic!("{name}: {e}"));
        action
    }

    #[test]
    fn whitelisted_extensions_open() {
        let f = Fixture::new();
        for name in [
            "a.md", "a.toml", "a.json", "a.jsonl", "a.txt", "a.rs", "a.ts", "a.tsx", "a.swift",
            "a.png", "a.pdf", "a.zip", "a.mp4", "a.yaml", "a.plist", "a.csv", "a.log", "a.html",
        ] {
            f.file(name);
            assert_eq!(action_of(&f, name), Action::Open, "{name}");
        }
        // Case-insensitive comparison.
        f.file("UPPER.MD");
        assert_eq!(action_of(&f, "UPPER.MD"), Action::Open);
    }

    #[test]
    fn scripts_unknown_and_extensionless_reveal() {
        let f = Fixture::new();
        for name in [
            "s.py",
            "s.rb",
            "s.pl",
            "s.php",
            "s.js",
            "s.mjs",
            "s.cjs",
            "s.sh",
            "s.bash",
            "s.zsh",
            "s.command",
            "s.tool",
            "s.scpt",
            "s.jar",
            "s.terminal",
            "s.webloc",
            "s.fileloc",
            "s.inetloc",
            "s.unknownext",
            "noextension",
        ] {
            f.file(name);
            assert_eq!(action_of(&f, name), Action::Reveal, "{name}");
        }
    }

    #[test]
    fn plain_directory_opens_bundle_directory_reveals() {
        let f = Fixture::new();
        f.dir("plain-dir");
        assert_eq!(action_of(&f, "plain-dir"), Action::Open);
        for name in ["Fake.app", "Fake.pkg", "Fake.workflow", "dir.unknownext"] {
            f.dir(name);
            assert_eq!(action_of(&f, name), Action::Reveal, "{name}");
        }
    }

    #[test]
    fn line_and_column_suffix_strip_once() {
        let f = Fixture::new();
        f.file("real.rs");
        let base = f.root.join("real.rs").display().to_string();
        let (path, action) = resolve(&format!("{base}:12")).unwrap();
        assert_eq!(action, Action::Open);
        assert_eq!(path, std::fs::canonicalize(f.root.join("real.rs")).unwrap());
        let (path, _) = resolve(&format!("{base}:12:34")).unwrap();
        assert_eq!(path, std::fs::canonicalize(f.root.join("real.rs")).unwrap());
        // A REAL existing file whose name contains the colon digits wins
        // over the strip rule.
        f.file("colon.md:12");
        let colon = f.root.join("colon.md:12").display().to_string();
        let (path, _) = resolve(&colon).unwrap();
        assert_eq!(
            path,
            std::fs::canonicalize(f.root.join("colon.md:12")).unwrap()
        );
        // Non-digit suffixes are never stripped.
        assert!(resolve(&format!("{base}:abc")).is_err());
        // Missing files error even after stripping.
        let missing = f.root.join("missing.rs").display().to_string();
        assert!(resolve(&format!("{missing}:12")).is_err());
        assert!(resolve(&missing).is_err());
    }

    #[test]
    fn symlink_to_script_reveals_symlink_to_document_opens() {
        let f = Fixture::new();
        f.file("evil.sh");
        f.file("doc.md");
        let link_script = f.root.join("link-script.md");
        let link_doc = f.root.join("link-doc");
        std::os::unix::fs::symlink(f.root.join("evil.sh"), &link_script).unwrap();
        std::os::unix::fs::symlink(f.root.join("doc.md"), &link_doc).unwrap();
        // Classification follows the REAL target, not the link's name.
        assert_eq!(
            resolve(&link_script.display().to_string()).unwrap().1,
            Action::Reveal
        );
        assert_eq!(
            resolve(&link_doc.display().to_string()).unwrap().1,
            Action::Open
        );
    }

    #[test]
    fn unix_socket_named_like_a_document_reveals() {
        // A unix domain socket whose NAME carries a whitelisted
        // extension is not a regular file: the whitelist is documents
        // only, so it reveals rather than opening through `open`. The
        // socket path must stay well below SUN_LEN (~104 bytes on
        // macOS), so the fixture uses a short /tmp root.
        let root = std::path::PathBuf::from(format!(
            "/tmp/olsk-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
                % 1_000_000_000u128
        ));
        std::fs::create_dir_all(&root).unwrap();
        let socket_path = root.join("fixture.txt");
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        let canonical_socket = std::fs::canonicalize(&socket_path).unwrap();
        let input = socket_path.display().to_string();
        let (path, action) = resolve(&input).expect("a socket still resolves");
        assert_eq!(path, canonical_socket);
        assert_eq!(action, Action::Reveal, "special files never open directly");
        drop(listener);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn overlong_name_error_never_strips_into_another_file() {
        // A 251-byte base name: legal as a file (255-byte NAME_MAX
        // minus the `.md`), but the same name with `:12345` appended
        // exceeds the limit, so the first probe answers ENAMETOOLONG,
        // NOT NotFound. The error must surface — stripping the suffix
        // must never fall back to the base file that happens to exist.
        let f = Fixture::new();
        let long_name = "a".repeat(247) + ".md";
        f.file(&long_name);
        let base = f.root.join(&long_name).display().to_string();
        // The existing base file resolves normally (a valid fixture).
        assert_eq!(resolve(&base).unwrap().1, Action::Open);
        // But the same name with `:12345` appended probes ENAMETOOLONG —
        // the resolve errors instead of opening the base file.
        let with_suffix = format!("{base}:12345");
        let result = resolve(&with_suffix);
        assert!(
            result.is_err(),
            "an overlong probe error must not degrade into opening the base file"
        );
        assert!(
            !result.unwrap_err().contains("文件不存在"),
            "the error reports the access failure, not a missing file"
        );
    }

    #[test]
    fn rejects_empty_nul_and_relative() {
        assert!(resolve("").is_err());
        assert!(resolve("   ").is_err());
        assert!(resolve("/etc/pass\0wd").is_err());
        assert!(resolve("etc/passwd").is_err());
        assert!(resolve("~/x.md").is_err());
        assert!(resolve("file:///etc/passwd").is_err());
    }
}
