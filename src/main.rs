#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! sigmaos-call — launch desktop applications by id or name.
//!
//! usage: sigmaos-call [options] <app> [files/uris...]
//!   app: desktop file id ("firefox"), id with .desktop, or display name
//!
//! Options:
//!   --dry-run    print resolved argv without launching
//!   --dirs DIR   extra applications dir (repeatable, colon-sep ok)

use std::process::ExitCode;

use application_call::AppCaller;

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-call: {msg}");
    ExitCode::FAILURE
}

const USAGE: &str = "usage: sigmaos-call [options] <app> [files/uris...]\n\
         \n\
         options:\n\
         \x20 --dry-run    print resolved argv without launching\n\
         \x20 --dirs DIR   extra applications directory (repeatable)";

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn help() -> ! {
    println!("{USAGE}");
    std::process::exit(0);
}

fn main() -> ExitCode {
    let mut dry_run = false;
    let mut extra_dirs: Vec<std::path::PathBuf> = Vec::new();
    let mut positional: Vec<String> = Vec::new();
    let mut it = std::env::args().skip(1).peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => help(),
            "--dry-run" => dry_run = true,
            "--dirs" => match it.next() {
                Some(d) => extra_dirs.extend(
                    d.split(':')
                        .filter(|s| !s.is_empty())
                        .map(std::path::PathBuf::from),
                ),
                None => {
                    eprintln!("sigmaos-call: --dirs requires a path");
                    return ExitCode::FAILURE;
                }
            },
            _ if a.starts_with('-') => {
                eprintln!("sigmaos-call: unknown option {a}");
                return ExitCode::FAILURE;
            }
            _ => positional.push(a),
        }
    }
    let Some(app_q) = positional.first() else {
        usage()
    };
    let files: Vec<String> = positional[1..].to_vec();

    let caller = if extra_dirs.is_empty() {
        AppCaller::new()
    } else {
        // User dir first, then extra dirs.
        let mut dirs = Vec::new();
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(std::path::PathBuf::from(home).join(".local/share/applications"));
        }
        dirs.extend(extra_dirs);
        dirs.push(std::path::PathBuf::from("/usr/share/applications"));
        AppCaller::at_dirs(dirs)
    };

    let app = match caller.find(app_q) {
        Ok(a) => a,
        Err(e) => return fail(e),
    };
    match caller.expand_exec(&app, &files) {
        Ok(argv) => {
            if dry_run {
                for a in &argv {
                    print!("{a} ");
                }
                println!();
                return ExitCode::SUCCESS;
            }
            match caller.launch(&app, &files) {
                Ok(pid) => {
                    println!("{}: launched pid {}", app.id, pid);
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        Err(e) => fail(e),
    }
}
