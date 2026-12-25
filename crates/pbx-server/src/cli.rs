//! Command-line argument handling for the server binary.

pub const HELP: &str = "rusterisk pbx-server

Usage:
  pbx-server [--help | -h] [--version | -V]
  pbx-server backup --out <dir> [--config <path>]
  pbx-server restore --from <dir> [--config <path>]

Environment:
  RUSTERISK_CONFIG   Path to config.toml (default: ./config.toml)
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Run,
    Version,
    Help,
    Backup {
        config: Option<String>,
        out: String,
    },
    Restore {
        config: Option<String>,
        from: String,
    },
}

pub fn parse_args<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = args.into_iter().collect();
    let Some(first) = args.first() else {
        return Ok(Command::Run);
    };
    match first.as_str() {
        "backup" => parse_backup(&args[1..]),
        "restore" => parse_restore(&args[1..]),
        _ => parse_flags(&args),
    }
}

fn parse_flags(args: &[String]) -> Result<Command, String> {
    let mut wants_help = false;
    let mut wants_version = false;
    for arg in args {
        match arg.as_str() {
            "--help" | "-h" => wants_help = true,
            "--version" | "-V" => wants_version = true,
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if wants_help {
        Ok(Command::Help)
    } else if wants_version {
        Ok(Command::Version)
    } else {
        Ok(Command::Run)
    }
}

fn parse_backup(args: &[String]) -> Result<Command, String> {
    let mut config = None;
    let mut out = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" | "-c" => {
                config = Some(next_value(args, &mut index, "--config")?);
            }
            "--out" | "-o" => {
                out = Some(next_value(args, &mut index, "--out")?);
            }
            other => return Err(format!("unknown backup argument: {other}")),
        }
        index += 1;
    }
    let out = out.ok_or_else(|| "backup requires --out <dir>".to_string())?;
    Ok(Command::Backup { config, out })
}

fn parse_restore(args: &[String]) -> Result<Command, String> {
    let mut config = None;
    let mut from = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" | "-c" => {
                config = Some(next_value(args, &mut index, "--config")?);
            }
            "--from" | "-f" => {
                from = Some(next_value(args, &mut index, "--from")?);
            }
            other => return Err(format!("unknown restore argument: {other}")),
        }
        index += 1;
    }
    let from = from.ok_or_else(|| "restore requires --from <dir>".to_string())?;
    Ok(Command::Restore { config, from })
}

fn next_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} requires a value"))
}

pub fn version_line() -> String {
    format!("rusterisk {}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn parses_run_help_and_version() {
        assert_eq!(parse_args(args(&[])), Ok(Command::Run));
        assert_eq!(parse_args(args(&["--version"])), Ok(Command::Version));
        assert_eq!(parse_args(args(&["-V"])), Ok(Command::Version));
        assert_eq!(parse_args(args(&["--help"])), Ok(Command::Help));
        assert_eq!(parse_args(args(&["-h"])), Ok(Command::Help));
        assert_eq!(
            parse_args(args(&["--help", "--version"])),
            Ok(Command::Help)
        );
        assert!(parse_args(args(&["--unknown"]))
            .expect_err("unknown flag rejected")
            .contains("--unknown"));
    }

    #[test]
    fn parses_backup_and_restore_subcommands() {
        assert_eq!(
            parse_args(args(&["backup", "--out", "backups/one"])),
            Ok(Command::Backup {
                config: None,
                out: "backups/one".to_string(),
            })
        );
        assert_eq!(
            parse_args(args(&[
                "backup",
                "--config",
                "config.toml",
                "--out",
                "backups/one"
            ])),
            Ok(Command::Backup {
                config: Some("config.toml".to_string()),
                out: "backups/one".to_string(),
            })
        );
        assert_eq!(
            parse_args(args(&[
                "restore",
                "--from",
                "backups/one",
                "-c",
                "cfg.toml"
            ])),
            Ok(Command::Restore {
                config: Some("cfg.toml".to_string()),
                from: "backups/one".to_string(),
            })
        );
        assert!(parse_args(args(&["backup"]))
            .expect_err("missing --out")
            .contains("--out"));
        assert!(parse_args(args(&["restore"]))
            .expect_err("missing --from")
            .contains("--from"));
        assert!(parse_args(args(&["backup", "--out"]))
            .expect_err("missing value")
            .contains("--out"));
    }

    #[test]
    fn version_line_contains_package_version() {
        let line = version_line();
        assert!(line.starts_with("rusterisk "));
        assert!(line.contains(env!("CARGO_PKG_VERSION")));
        assert!(HELP.contains("RUSTERISK_CONFIG"));
        assert!(HELP.contains("backup --out"));
    }
}
