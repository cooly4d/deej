#![cfg_attr(all(windows, deej_release), windows_subsystem = "windows")]

use std::io::Write;
use std::process;

use deej::app::App;
use deej::logger::Logger;
use deej::{crash, debug, info, log};

// Set by build.rs.
const BUILD_TYPE: &str = env_or_empty(option_env!("DEEJ_BUILD_TYPE"));
const GIT_COMMIT: &str = env_or_empty(option_env!("DEEJ_GIT_COMMIT"));
const VERSION_TAG: &str = env_or_empty(option_env!("DEEJ_VERSION_TAG"));

const fn env_or_empty(value: Option<&'static str>) -> &'static str {
    match value {
        Some(value) => value,
        None => "",
    }
}

const USAGE: &str = "  -v\tshorthand for --verbose
  -verbose
    \tshow verbose logs (useful for debugging serial)";

fn main() {
    // Before anything else, so a panic on any thread reaches the crash log.
    if let Err(err) = crash::install(BUILD_TYPE == "release") {
        print_error(&format!("Cannot enable crash log: {err:#}"));
    }

    let mut args = std::env::args_os().map(|arg| arg.to_string_lossy().into_owned());
    let program = args.next().unwrap_or_default();
    let verbose = match parse_flags(args) {
        Ok(verbose) => verbose,
        Err(problem) => {
            if let Some(problem) = &problem {
                print_error(problem);
            }
            print_error(&format!("Usage of {program}:\n{USAGE}"));
            process::exit(if problem.is_some() { 2 } else { 0 });
        }
    };

    let logger = match Logger::new(BUILD_TYPE) {
        Ok(logger) => logger,
        // There is no log to write this to, but the crash log may still work.
        Err(err) => panic!("Failed to create logger: {err:#}"),
    };
    let named = logger.named("main");
    debug!(named, "Created logger");
    info!(named, "Version info",
        "gitCommit" => GIT_COMMIT, "versionTag" => VERSION_TAG, "buildType" => BUILD_TYPE);
    if verbose {
        debug!(
            named,
            "Verbose flag provided, all log messages will be shown"
        );
    }

    let app = App::new(&logger, verbose).unwrap_or_else(|err| {
        log!(named, Fatal, "Failed to create deej object", "error" => &err);
        process::exit(1);
    });
    let version = version_string(BUILD_TYPE, VERSION_TAG, GIT_COMMIT);
    if let Err(err) = app.run(version.as_deref()) {
        log!(named, Fatal, "Failed to initialize deej", "error" => &err);
        process::exit(1);
    }
    process::exit(0);
}

/// Unlike `eprintln!`, doesn't panic when stderr is gone.
fn print_error(message: &str) {
    let _ = writeln!(std::io::stderr(), "{message}");
}

/// For the tray menu. None when the build process didn't provide the details.
fn version_string(build_type: &str, tag: &str, commit: &str) -> Option<String> {
    let identifier = if tag.is_empty() { commit } else { tag };
    (!build_type.is_empty() && !identifier.is_empty())
        .then(|| format!("Version {build_type}-{identifier}"))
}

/// Follows Go's `flag` package and returns whether verbose mode is on. The error is the message to
/// show above the usage text, or None when the user asked for help.
fn parse_flags(args: impl Iterator<Item = String>) -> Result<bool, Option<String>> {
    let mut verbose = false;
    for arg in args {
        // The first argument that isn't a flag ends the flags.
        let Some(flag) = arg.strip_prefix('-').filter(|flag| !flag.is_empty()) else {
            break;
        };
        let flag = flag.strip_prefix('-').unwrap_or(flag);
        if flag.is_empty() {
            break;
        }
        if flag.starts_with(['-', '=']) {
            return Err(Some(format!("bad flag syntax: {arg}")));
        }

        let (name, value) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (flag, None),
        };
        match name {
            "v" | "verbose" => {
                verbose = match value {
                    None | Some("1" | "t" | "T" | "true" | "TRUE" | "True") => true,
                    Some("0" | "f" | "F" | "false" | "FALSE" | "False") => false,
                    Some(value) => {
                        return Err(Some(format!(
                            "invalid boolean value {value:?} for -{name}: parse error"
                        )))
                    }
                };
            }
            "h" | "help" => return Err(None),
            _ => return Err(Some(format!("flag provided but not defined: -{name}"))),
        }
    }
    Ok(verbose)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<bool, Option<String>> {
        parse_flags(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn flags_follow_go() {
        assert_eq!(parse(&[]), Ok(false));
        for arg in [
            "-v",
            "--v",
            "-verbose",
            "--verbose",
            "-v=true",
            "--verbose=1",
        ] {
            assert_eq!(parse(&[arg]), Ok(true), "{arg}");
        }
        assert_eq!(parse(&["-v", "--verbose=false"]), Ok(false));
        for args in [["file", "-v"], ["-", "-v"], ["--", "-v"]] {
            assert_eq!(parse(&args), Ok(false), "{args:?}");
        }
        for arg in ["-h", "--help"] {
            assert_eq!(parse(&["-v", arg]), Err(None), "{arg}");
        }
    }

    #[test]
    fn bad_flags_use_go_messages() {
        for (arg, message) in [
            ("--nope=1", "flag provided but not defined: -nope"),
            ("---v", "bad flag syntax: ---v"),
            ("-=v", "bad flag syntax: -=v"),
            ("-v=x", "invalid boolean value \"x\" for -v: parse error"),
        ] {
            assert_eq!(parse(&[arg]), Err(Some(message.into())));
        }
    }

    #[test]
    fn version_needs_build_details() {
        assert_eq!(
            version_string("release", "v1", "abc").as_deref(),
            Some("Version release-v1")
        );
        assert_eq!(
            version_string("dev", "", "abc").as_deref(),
            Some("Version dev-abc")
        );
        assert_eq!(version_string("", "v1", "abc"), None);
        assert_eq!(version_string("dev", "", ""), None);
    }
}
