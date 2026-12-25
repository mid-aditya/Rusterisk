//! Command-line argument handling for the server binary.

pub const HELP: &str = "rusterisk pbx-server

Usage:
  pbx-server [--help | -h] [--version | -V]

Environment:
  RUSTERISK_CONFIG   Path to config.toml (default: ./config.toml)
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Run,
    Version,
    Help,
}

pub fn parse_args<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = String>,
{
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
    fn version_line_contains_package_version() {
        let line = version_line();
        assert!(line.starts_with("rusterisk "));
        assert!(line.contains(env!("CARGO_PKG_VERSION")));
        assert!(HELP.contains("RUSTERISK_CONFIG"));
    }
}
