#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-application-call: launch desktop applications.
//!
//! Resolves an application id/name to its `.desktop` file (user dir
//! takes precedence over system dirs per XDG basedir rules), parses
//! the Exec key with freedesktop field codes (%f %F %u %U %i %c %k),
//! and spawns the real command. Fails fast on unknown apps, missing
//! Exec keys, or spawn errors — never silently no-ops.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug)]
pub enum CallError {
    NotFound(String),
    NoExec(String),
    Parse(String),
    Spawn(std::io::Error),
    RefusedHidden(String),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "application not found: {id}"),
            Self::NoExec(id) => write!(f, "{id} has no Exec key"),
            Self::Parse(m) => write!(f, "parse error: {m}"),
            Self::Spawn(e) => write!(f, "spawn failed: {e}"),
            Self::RefusedHidden(id) => write!(f, "{id} is hidden or NoDisplay"),
        }
    }
}

impl std::error::Error for CallError {}

/// A resolved desktop application ready to launch.
#[derive(Debug, Clone)]
pub struct DesktopApp {
    /// Desktop file id (basename without .desktop).
    pub id: String,
    pub name: String,
    pub exec: String,
    pub icon: String,
    /// Whether the app accepts URIs/files (%U/%F in Exec).
    pub accepts_files: bool,
    pub path: PathBuf,
    /// True if resolved from the user dir (~/.local/share/applications).
    pub user_override: bool,
}

/// Application launcher with configurable search dirs (tests).
pub struct AppCaller {
    /// Directories searched in order (first match wins).
    dirs: Vec<PathBuf>,
}

impl AppCaller {
    /// Standard XDG dirs: user first, then system.
    pub fn new() -> Self {
        let mut dirs = Vec::new();
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join(".local/share/applications"));
        }
        if let Ok(xdg) = std::env::var("XDG_DATA_DIRS") {
            for d in xdg.split(':') {
                if !d.is_empty() {
                    dirs.push(PathBuf::from(d).join("applications"));
                }
            }
        } else {
            dirs.push(PathBuf::from("/usr/local/share/applications"));
            dirs.push(PathBuf::from("/usr/share/applications"));
        }
        Self { dirs }
    }

    /// Caller rooted at explicit dirs (tests).
    pub fn at_dirs(dirs: Vec<PathBuf>) -> Self {
        Self { dirs }
    }

    /// Find a .desktop file by id or fuzzy name match.
    /// `query` may be "firefox", "firefox.desktop", or a display name.
    pub fn find(&self, query: &str) -> Result<DesktopApp, CallError> {
        let q = query.trim();
        if q.is_empty() {
            return Err(CallError::NotFound(query.to_string()));
        }
        // Direct id lookup first (with .desktop suffix handling).
        let direct = if q.ends_with(".desktop") {
            q.to_string()
        } else {
            format!("{q}.desktop")
        };
        for dir in &self.dirs {
            let p = dir.join(&direct);
            if p.exists() {
                return self.load(&p, true);
            }
        }
        // Fuzzy: scan all desktop files, match Name/Id case-insensitively.
        let ql = q.to_lowercase();
        let mut best: Option<DesktopApp> = None;
        for dir in &self.dirs {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().map(|x| x == "desktop").unwrap_or(false) {
                    if let Ok(app) = self.load(&p, dir_is_user(dir)) {
                        let id_l = app.id.to_lowercase();
                        let name_l = app.name.to_lowercase();
                        if id_l == ql || name_l == ql {
                            return Ok(app); // exact name match wins
                        }
                        if (id_l.contains(&ql) || name_l.contains(&ql)) && best.is_none() {
                            best = Some(app);
                        }
                    }
                }
            }
        }
        best.ok_or_else(|| CallError::NotFound(query.to_string()))
    }

    fn load(&self, path: &Path, user_override: bool) -> Result<DesktopApp, CallError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| CallError::Parse(format!("{}: {e}", path.display())))?;
        let id = path
            .file_name()
            .map(|n| n.to_string_lossy().trim_end_matches(".desktop").to_string())
            .unwrap_or_default();
        let mut name = id.clone();
        let mut exec = String::new();
        let mut icon = String::new();
        let mut hidden = false;
        let mut nodisplay = false;
        let mut in_entry = false;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_entry = line == "[Desktop Entry]";
                continue;
            }
            if !in_entry {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            if k.contains('[') {
                continue;
            }
            match k {
                "Name" => name = v.trim().to_string(),
                "Exec" => exec = v.trim().to_string(),
                "Icon" => icon = v.trim().to_string(),
                "Hidden" if v.trim() == "true" => hidden = true,
                "NoDisplay" if v.trim() == "true" => nodisplay = true,
                _ => {}
            }
        }
        if hidden || nodisplay {
            return Err(CallError::RefusedHidden(id));
        }
        if exec.is_empty() {
            return Err(CallError::NoExec(id));
        }
        let accepts_files = exec.contains("%U")
            || exec.contains("%F")
            || exec.contains("%u")
            || exec.contains("%f");
        Ok(DesktopApp {
            id,
            name,
            exec,
            icon,
            accepts_files,
            path: path.to_path_buf(),
            user_override,
        })
    }

    /// Expand Exec field codes. Supported: %f %F %u %U %i %c %k.
    /// Single-file codes consume one file arg each; %F/%U expand to
    /// all remaining file args joined by spaces.
    pub fn expand_exec(
        &self,
        app: &DesktopApp,
        files: &[String],
    ) -> Result<Vec<String>, CallError> {
        let tokens = shell_words(&app.exec)?;
        let mut argv: Vec<String> = Vec::new();
        let mut fi = 0usize; // next file index for %f/%u
        for tok in tokens {
            let mut expanded = String::new();
            let tchars: Vec<char> = tok.chars().collect();
            let mut ci = 0usize;
            while ci < tchars.len() {
                let c = tchars[ci];
                ci += 1;
                if c == '%' {
                    match tchars.get(ci).copied() {
                        Some(code) => {
                            ci += 1;
                            match code {
                                'f' | 'u' => {
                                    if fi < files.len() {
                                        expanded.push_str(&files[fi]);
                                        fi += 1;
                                    }
                                }
                                'F' | 'U' => {
                                    for f in &files[fi..] {
                                        if !expanded.is_empty() {
                                            expanded.push(' ');
                                        }
                                        expanded.push_str(f);
                                    }
                                    fi = files.len();
                                }
                                // %i %c %k and unknown codes contribute nothing.
                                _ => {}
                            }
                        }
                        None => expanded.push('%'),
                    }
                } else {
                    expanded.push(c);
                }
            }
            argv.extend(expanded.split_whitespace().map(|s| s.to_string()));
        }
        if !app.accepts_files && !files.is_empty() {
            return Err(CallError::Parse(format!(
                "{} does not accept files/URIs",
                app.id
            )));
        }
        if argv.is_empty() {
            return Err(CallError::Parse(format!("empty Exec for {}", app.id)));
        }
        Ok(argv)
    }

    /// Launch the app detached; returns child pid.
    pub fn launch(&self, app: &DesktopApp, files: &[String]) -> Result<u32, CallError> {
        let argv = self.expand_exec(app, files)?;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd.spawn().map_err(|_| {
            CallError::Spawn(std::io::Error::other(format!("cannot execute {}", argv[0])))
        })?;
        let pid = child.id();
        // Detach: drop the Child so the app keeps running independently.
        drop(child);
        Ok(pid)
    }

    /// Find + launch in one call.
    pub fn call(&self, query: &str, files: &[String]) -> Result<u32, CallError> {
        let app = self.find(query)?;
        self.launch(&app, files)
    }
}

impl Default for AppCaller {
    fn default() -> Self {
        Self::new()
    }
}

fn dir_is_user(dir: &Path) -> bool {
    dir.to_string_lossy().contains("/.local/share/applications")
}

/// Minimal shell-like tokenizer honoring single/double quotes.
fn shell_words(s: &str) -> Result<Vec<String>, CallError> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let chars: Vec<char> = s.chars().collect();
    let mut quote: Option<char> = None;
    for &c in &chars {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_word = true;
                }
                c if c.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                _ => {
                    cur.push(c);
                    in_word = true;
                }
            },
        }
    }
    if quote.is_some() {
        return Err(CallError::Parse("unterminated quote in Exec".into()));
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_desktop(dir: &Path, name: &str, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), body).unwrap();
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sigmaos-appcall-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn test_find_by_id() {
        let dir = tmpdir("find");
        write_desktop(
            &dir,
            "myapp.desktop",
            "[Desktop Entry]\nName=My App\nExec=myapp %U\nIcon=myicon\n",
        );
        let c = AppCaller::at_dirs(vec![dir.clone()]);
        let app = c.find("myapp").unwrap();
        assert_eq!(app.id, "myapp");
        assert_eq!(app.name, "My App");
        assert!(app.accepts_files);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_find_by_name_and_suffix() {
        let dir = tmpdir("find2");
        write_desktop(
            &dir,
            "cool.desktop",
            "[Desktop Entry]\nName=Cool Tool\nExec=cool\n",
        );
        let c = AppCaller::at_dirs(vec![dir.clone()]);
        assert!(c.find("Cool Tool").is_ok());
        assert!(c.find("cool.desktop").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_find_missing() {
        let dir = tmpdir("find3");
        let c = AppCaller::at_dirs(vec![dir.clone()]);
        assert!(matches!(c.find("nope"), Err(CallError::NotFound(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_hidden_refused() {
        let dir = tmpdir("hidden");
        write_desktop(
            &dir,
            "hid.desktop",
            "[Desktop Entry]\nName=Hid\nExec=hid\nNoDisplay=true\n",
        );
        let c = AppCaller::at_dirs(vec![dir.clone()]);
        assert!(matches!(c.find("hid"), Err(CallError::RefusedHidden(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_expand_exec_codes() {
        let dir = tmpdir("expand");
        write_desktop(
            &dir,
            "ed.desktop",
            "[Desktop Entry]\nName=Ed\nExec=editor --new-window %U\n",
        );
        let c = AppCaller::at_dirs(vec![dir.clone()]);
        let app = c.find("ed").unwrap();
        let argv = c
            .expand_exec(&app, &["file1.txt".into(), "file2.txt".into()])
            .unwrap();
        assert_eq!(argv[0], "editor");
        assert!(argv.contains(&"--new-window".to_string()));
        assert!(argv.contains(&"file1.txt".to_string()));
        assert!(argv.contains(&"file2.txt".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_expand_rejects_files_for_non_file_app() {
        let dir = tmpdir("expand2");
        write_desktop(
            &dir,
            "calc.desktop",
            "[Desktop Entry]\nName=Calc\nExec=calc\n",
        );
        let c = AppCaller::at_dirs(vec![dir.clone()]);
        let app = c.find("calc").unwrap();
        assert!(c.expand_exec(&app, &["x".into()]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_shell_words_quotes() {
        let w = shell_words("app --opt='a b' \"c d\"").unwrap();
        assert_eq!(w, vec!["app", "--opt=a b", "c d"]);
    }

    #[test]
    fn test_launch_real() {
        let dir = tmpdir("launch");
        write_desktop(
            &dir,
            "trueapp.desktop",
            "[Desktop Entry]\nName=TrueApp\nExec=/bin/true\n",
        );
        let c = AppCaller::at_dirs(vec![dir.clone()]);
        let app = c.find("trueapp").unwrap();
        let pid = c.launch(&app, &[]).unwrap();
        assert!(pid > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
