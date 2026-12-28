//! Command-line argument handling for the server binary.

pub const HELP: &str = "rusterisk pbx-server

Usage:
  pbx-server [--help | -h] [--version | -V]
  pbx-server backup --out <dir> [--config <path>]
  pbx-server restore --from <dir> [--config <path>]
  pbx-server transcribe --file <wav> [--call-id <ref>] [--config <path>]
  pbx-server license keygen [--out <file>]
  pbx-server license sign --key <hex> --customer <name> [--edition <edition>] [--license-id <id>]
                          (--days <n> | --expires-at <unix> | --perpetual) [--not-before <unix>]
                          [--features a,b] [--max-calls <n>] [--max-endpoints <n>]
                          [--max-tenants <n>] [--out <file>]
  pbx-server license verify [--config <path>] [--token <token> | --file <token-file>]
                            [--public-key <hex>]
  pbx-server license status [--config <path>]
  pbx-server license activate [--config <path>] --file <token-file> [--public-key <hex>]
                              [--out <path>]

Environment:
  RUSTERISK_CONFIG   Path to config.toml (default: ./config.toml)
  RUSTERISK_LICENSE_PRIVATE_KEY   Ed25519 signing seed hex for `license sign`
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
    Transcribe {
        config: Option<String>,
        file: String,
        call_id: Option<String>,
    },
    LicenseKeygen {
        out: Option<String>,
    },
    LicenseSign {
        key: Option<String>,
        customer: String,
        edition: Option<String>,
        license_id: Option<String>,
        days: Option<i64>,
        expires_at: Option<i64>,
        perpetual: bool,
        not_before: Option<i64>,
        features: Vec<String>,
        max_calls: Option<u32>,
        max_endpoints: Option<u32>,
        max_tenants: Option<u32>,
        out: Option<String>,
    },
    LicenseVerify {
        config: Option<String>,
        token: Option<String>,
        file: Option<String>,
        public_key: Option<String>,
    },
    LicenseStatus {
        config: Option<String>,
    },
    LicenseActivate {
        config: Option<String>,
        file: String,
        public_key: Option<String>,
        out: Option<String>,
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
        "transcribe" => parse_transcribe(&args[1..]),
        "license" => parse_license(&args[1..]),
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

fn parse_transcribe(args: &[String]) -> Result<Command, String> {
    let mut config = None;
    let mut file = None;
    let mut call_id = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" | "-c" => {
                config = Some(next_value(args, &mut index, "--config")?);
            }
            "--file" | "-f" => {
                file = Some(next_value(args, &mut index, "--file")?);
            }
            "--call-id" => {
                call_id = Some(next_value(args, &mut index, "--call-id")?);
            }
            other => return Err(format!("unknown transcribe argument: {other}")),
        }
        index += 1;
    }
    let file = file.ok_or_else(|| "transcribe requires --file <wav>".to_string())?;
    Ok(Command::Transcribe {
        config,
        file,
        call_id,
    })
}

fn parse_license(args: &[String]) -> Result<Command, String> {
    let Some(sub) = args.first() else {
        return Err(
            "license requires a subcommand: keygen | sign | verify | status | activate".to_string(),
        );
    };
    let rest = &args[1..];
    match sub.as_str() {
        "keygen" => parse_license_keygen(rest),
        "sign" => parse_license_sign(rest),
        "verify" => parse_license_verify(rest),
        "status" => parse_license_status(rest),
        "activate" => parse_license_activate(rest),
        other => Err(format!("unknown license subcommand: {other}")),
    }
}

fn parse_license_keygen(args: &[String]) -> Result<Command, String> {
    let mut out = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--out" | "-o" => out = Some(next_value(args, &mut index, "--out")?),
            other => return Err(format!("unknown license keygen argument: {other}")),
        }
        index += 1;
    }
    Ok(Command::LicenseKeygen { out })
}

#[allow(clippy::too_many_lines)]
fn parse_license_sign(args: &[String]) -> Result<Command, String> {
    let mut key = None;
    let mut customer = None;
    let mut edition = None;
    let mut license_id = None;
    let mut days = None;
    let mut expires_at = None;
    let mut perpetual = false;
    let mut not_before = None;
    let mut features = Vec::new();
    let mut max_calls = None;
    let mut max_endpoints = None;
    let mut max_tenants = None;
    let mut out = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--key" | "-k" => key = Some(next_value(args, &mut index, "--key")?),
            "--customer" => customer = Some(next_value(args, &mut index, "--customer")?),
            "--edition" => edition = Some(next_value(args, &mut index, "--edition")?),
            "--license-id" => license_id = Some(next_value(args, &mut index, "--license-id")?),
            "--days" => {
                days = Some(parse_i64(
                    &next_value(args, &mut index, "--days")?,
                    "--days",
                )?)
            }
            "--expires-at" => {
                expires_at = Some(parse_i64(
                    &next_value(args, &mut index, "--expires-at")?,
                    "--expires-at",
                )?);
            }
            "--not-before" => {
                not_before = Some(parse_i64(
                    &next_value(args, &mut index, "--not-before")?,
                    "--not-before",
                )?);
            }
            "--perpetual" => perpetual = true,
            "--features" => {
                let value = next_value(args, &mut index, "--features")?;
                features = value
                    .split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            "--max-calls" => {
                max_calls = Some(parse_u32(
                    &next_value(args, &mut index, "--max-calls")?,
                    "--max-calls",
                )?);
            }
            "--max-endpoints" => {
                max_endpoints = Some(parse_u32(
                    &next_value(args, &mut index, "--max-endpoints")?,
                    "--max-endpoints",
                )?);
            }
            "--max-tenants" => {
                max_tenants = Some(parse_u32(
                    &next_value(args, &mut index, "--max-tenants")?,
                    "--max-tenants",
                )?);
            }
            "--out" | "-o" => out = Some(next_value(args, &mut index, "--out")?),
            other => return Err(format!("unknown license sign argument: {other}")),
        }
        index += 1;
    }
    let customer = customer.ok_or_else(|| "license sign requires --customer <name>".to_string())?;
    if let Some(days) = days {
        if days <= 0 {
            return Err("--days must be a positive integer".to_string());
        }
    }
    if perpetual && (days.is_some() || expires_at.is_some()) {
        return Err("--perpetual cannot be combined with --days or --expires-at".to_string());
    }
    if days.is_some() && expires_at.is_some() {
        return Err("--days and --expires-at cannot be combined".to_string());
    }
    if !perpetual && days.is_none() && expires_at.is_none() {
        return Err("license sign requires --days, --expires-at or --perpetual".to_string());
    }
    Ok(Command::LicenseSign {
        key,
        customer,
        edition,
        license_id,
        days,
        expires_at,
        perpetual,
        not_before,
        features,
        max_calls,
        max_endpoints,
        max_tenants,
        out,
    })
}

fn parse_license_verify(args: &[String]) -> Result<Command, String> {
    let mut config = None;
    let mut token = None;
    let mut file = None;
    let mut public_key = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" | "-c" => config = Some(next_value(args, &mut index, "--config")?),
            "--token" => token = Some(next_value(args, &mut index, "--token")?),
            "--file" | "-f" => file = Some(next_value(args, &mut index, "--file")?),
            "--public-key" => public_key = Some(next_value(args, &mut index, "--public-key")?),
            other => return Err(format!("unknown license verify argument: {other}")),
        }
        index += 1;
    }
    if token.is_some() && file.is_some() {
        return Err("--token and --file cannot be combined".to_string());
    }
    Ok(Command::LicenseVerify {
        config,
        token,
        file,
        public_key,
    })
}

fn parse_license_status(args: &[String]) -> Result<Command, String> {
    let mut config = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" | "-c" => config = Some(next_value(args, &mut index, "--config")?),
            other => return Err(format!("unknown license status argument: {other}")),
        }
        index += 1;
    }
    Ok(Command::LicenseStatus { config })
}

fn parse_license_activate(args: &[String]) -> Result<Command, String> {
    let mut config = None;
    let mut file = None;
    let mut public_key = None;
    let mut out = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" | "-c" => config = Some(next_value(args, &mut index, "--config")?),
            "--file" | "-f" => file = Some(next_value(args, &mut index, "--file")?),
            "--public-key" => public_key = Some(next_value(args, &mut index, "--public-key")?),
            "--out" | "-o" => out = Some(next_value(args, &mut index, "--out")?),
            other => return Err(format!("unknown license activate argument: {other}")),
        }
        index += 1;
    }
    let file = file.ok_or_else(|| "license activate requires --file <token-file>".to_string())?;
    Ok(Command::LicenseActivate {
        config,
        file,
        public_key,
        out,
    })
}

fn parse_i64(value: &str, flag: &str) -> Result<i64, String> {
    value
        .parse::<i64>()
        .map_err(|_| format!("{flag} must be an integer"))
}

fn parse_u32(value: &str, flag: &str) -> Result<u32, String> {
    value
        .parse::<u32>()
        .map_err(|_| format!("{flag} must be a non-negative integer"))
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
        assert_eq!(
            parse_args(args(&[
                "transcribe",
                "--file",
                "recordings/call.wav",
                "--call-id",
                "call-1"
            ])),
            Ok(Command::Transcribe {
                config: None,
                file: "recordings/call.wav".to_string(),
                call_id: Some("call-1".to_string()),
            })
        );
        assert!(parse_args(args(&["transcribe"]))
            .expect_err("missing --file")
            .contains("--file"));
    }

    #[test]
    fn version_line_contains_package_version() {
        let line = version_line();
        assert!(line.starts_with("rusterisk "));
        assert!(line.contains(env!("CARGO_PKG_VERSION")));
        assert!(HELP.contains("RUSTERISK_CONFIG"));
        assert!(HELP.contains("backup --out"));
        assert!(HELP.contains("transcribe --file"));
        assert!(HELP.contains("license keygen"));
        assert!(HELP.contains("license sign"));
        assert!(HELP.contains("RUSTERISK_LICENSE_PRIVATE_KEY"));
    }

    #[test]
    fn parses_license_subcommands() {
        assert_eq!(
            parse_args(args(&["license", "keygen"])),
            Ok(Command::LicenseKeygen { out: None })
        );
        assert_eq!(
            parse_args(args(&["license", "keygen", "--out", "vendor-key.json"])),
            Ok(Command::LicenseKeygen {
                out: Some("vendor-key.json".to_string())
            })
        );
        assert_eq!(
            parse_args(args(&[
                "license",
                "sign",
                "--key",
                "seed",
                "--customer",
                "Acme",
                "--days",
                "30"
            ])),
            Ok(Command::LicenseSign {
                key: Some("seed".to_string()),
                customer: "Acme".to_string(),
                edition: None,
                license_id: None,
                days: Some(30),
                expires_at: None,
                perpetual: false,
                not_before: None,
                features: Vec::new(),
                max_calls: None,
                max_endpoints: None,
                max_tenants: None,
                out: None,
            })
        );
        assert_eq!(
            parse_args(args(&[
                "license",
                "sign",
                "--customer",
                "Globex",
                "--edition",
                "pro",
                "--license-id",
                "lic-7",
                "--perpetual",
                "--not-before",
                "1700000000",
                "--features",
                "ai, call_recording ,",
                "--max-calls",
                "50",
                "--max-endpoints",
                "100",
                "--max-tenants",
                "5",
                "--out",
                "license.token"
            ])),
            Ok(Command::LicenseSign {
                key: None,
                customer: "Globex".to_string(),
                edition: Some("pro".to_string()),
                license_id: Some("lic-7".to_string()),
                days: None,
                expires_at: None,
                perpetual: true,
                not_before: Some(1_700_000_000),
                features: vec!["ai".to_string(), "call_recording".to_string()],
                max_calls: Some(50),
                max_endpoints: Some(100),
                max_tenants: Some(5),
                out: Some("license.token".to_string()),
            })
        );
        assert_eq!(
            parse_args(args(&[
                "license",
                "verify",
                "--config",
                "config.toml",
                "--file",
                "license.token",
                "--public-key",
                "abcd"
            ])),
            Ok(Command::LicenseVerify {
                config: Some("config.toml".to_string()),
                token: None,
                file: Some("license.token".to_string()),
                public_key: Some("abcd".to_string()),
            })
        );
        assert_eq!(
            parse_args(args(&["license", "status", "-c", "config.toml"])),
            Ok(Command::LicenseStatus {
                config: Some("config.toml".to_string()),
            })
        );
        assert_eq!(
            parse_args(args(&[
                "license",
                "activate",
                "--file",
                "incoming.token",
                "--out",
                "license.token"
            ])),
            Ok(Command::LicenseActivate {
                config: None,
                file: "incoming.token".to_string(),
                public_key: None,
                out: Some("license.token".to_string()),
            })
        );

        assert!(parse_args(args(&["license"]))
            .expect_err("missing subcommand")
            .contains("subcommand"));
        assert!(parse_args(args(&["license", "bogus"]))
            .expect_err("unknown subcommand")
            .contains("bogus"));
        assert!(parse_args(args(&["license", "sign", "--days", "30"]))
            .expect_err("missing customer")
            .contains("--customer"));
        assert!(parse_args(args(&["license", "sign", "--customer", "Acme"]))
            .expect_err("missing expiry")
            .contains("--days"));
        assert!(parse_args(args(&[
            "license",
            "sign",
            "--customer",
            "Acme",
            "--perpetual",
            "--days",
            "3"
        ]))
        .expect_err("ambiguous expiry")
        .contains("--perpetual"));
        assert!(
            parse_args(args(&["license", "verify", "--token", "a", "--file", "b"]))
                .expect_err("conflicting token sources")
                .contains("--token")
        );
        assert!(parse_args(args(&["license", "activate"]))
            .expect_err("missing file")
            .contains("--file"));
        assert!(parse_args(args(&[
            "license",
            "sign",
            "--customer",
            "Acme",
            "--days",
            "x"
        ]))
        .expect_err("bad integer")
        .contains("--days"));
    }
}
