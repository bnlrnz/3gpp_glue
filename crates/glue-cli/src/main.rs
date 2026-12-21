#![forbid(unsafe_code)]
//! Minimal `glue` multi-role executable.
//!
//! Phase 0 skeleton: parses the configuration flag and `serve --role <role>`,
//! validates the config and checks role agreement. Listener startup and role
//! composition are added by later tasks.

use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;

use glue_core::config::{Config, Role};
use glue_core::GlueError;

const USAGE: &str = "usage: glue -c <config> serve --role <role>
       glue serve --role <role> -c <config>";

#[derive(Debug, PartialEq, Eq)]
struct ServeArgs {
    config: PathBuf,
    role: Role,
}

fn main() -> ExitCode {
    match run(std::env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Help) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Err(CliError::Usage(message)) => {
            eprintln!("error: {message}\n{USAGE}");
            ExitCode::from(2)
        }
        Err(CliError::Runtime(error)) => {
            eprintln!("error: {error}");
            ExitCode::from(1)
        }
    }
}

#[derive(Debug)]
enum CliError {
    Help,
    Usage(String),
    Runtime(GlueError),
}

impl From<GlueError> for CliError {
    fn from(error: GlueError) -> Self {
        CliError::Runtime(error)
    }
}

fn run(args: impl IntoIterator<Item = String>) -> Result<(), CliError> {
    let parsed = parse_serve_args(args)?;
    let config = Config::load(&parsed.config).map_err(GlueError::from)?;
    if config.role != parsed.role {
        return Err(CliError::Runtime(GlueError::InvalidInput(format!(
            "requested role `{}` does not match config role `{}`",
            parsed.role, config.role
        ))));
    }
    Err(CliError::Runtime(GlueError::not_implemented(format!(
        "serving role `{}` (configuration `{}` is valid; listeners and role composition are not implemented yet)",
        config.role,
        parsed.config.display()
    ))))
}

fn parse_serve_args(args: impl IntoIterator<Item = String>) -> Result<ServeArgs, CliError> {
    let mut args = args.into_iter();
    let mut command: Option<String> = None;
    let mut config: Option<PathBuf> = None;
    let mut role: Option<Role> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Err(CliError::Help),
            "-c" | "--config" => {
                let value = args
                    .next()
                    .ok_or_else(|| CliError::Usage(format!("missing value for `{arg}`")))?;
                set_config(&mut config, PathBuf::from(value))?;
            }
            "--role" => {
                let value = args
                    .next()
                    .ok_or_else(|| CliError::Usage("missing value for `--role`".to_owned()))?;
                set_role(&mut role, &value)?;
            }
            other if other.starts_with("-c=") => {
                let value = &other[3..];
                if value.is_empty() {
                    return Err(CliError::Usage("missing value for `-c`".to_owned()));
                }
                set_config(&mut config, PathBuf::from(value))?;
            }
            other if other.starts_with("--config=") => {
                let value = &other[9..];
                if value.is_empty() {
                    return Err(CliError::Usage("missing value for `--config`".to_owned()));
                }
                set_config(&mut config, PathBuf::from(value))?;
            }
            other if other.starts_with("--role=") => {
                set_role(&mut role, &other[7..])?;
            }
            other if other.starts_with('-') => {
                return Err(CliError::Usage(format!("unknown option `{other}`")));
            }
            other => {
                if command.is_some() {
                    return Err(CliError::Usage(format!("unexpected argument `{other}`")));
                }
                if other != "serve" {
                    return Err(CliError::Usage(format!("unknown command `{other}`")));
                }
                command = Some(other.to_owned());
            }
        }
    }

    if command.is_none() {
        return Err(CliError::Usage(
            "missing command (expected `serve`)".to_owned(),
        ));
    }
    let config = config.ok_or_else(|| CliError::Usage("missing `-c <config>`".to_owned()))?;
    let role = role.ok_or_else(|| CliError::Usage("missing `--role <role>`".to_owned()))?;
    Ok(ServeArgs { config, role })
}

fn set_config(slot: &mut Option<PathBuf>, value: PathBuf) -> Result<(), CliError> {
    if slot.replace(value).is_some() {
        return Err(CliError::Usage(
            "config flag specified more than once".to_owned(),
        ));
    }
    Ok(())
}

fn set_role(slot: &mut Option<Role>, value: &str) -> Result<(), CliError> {
    let parsed = Role::from_str(value).map_err(|error| CliError::Usage(error.to_string()))?;
    if slot.replace(parsed).is_some() {
        return Err(CliError::Usage(
            "role flag specified more than once".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn accepts_config_before_or_after_serve() {
        let before = parse_serve_args(args(&[
            "-c",
            "/etc/glue/hub.toml",
            "serve",
            "--role",
            "hub",
        ]))
        .unwrap();
        let after = parse_serve_args(args(&[
            "serve",
            "--role=hub",
            "--config=/etc/glue/hub.toml",
        ]))
        .unwrap();
        let expected = ServeArgs {
            config: PathBuf::from("/etc/glue/hub.toml"),
            role: Role::Hub,
        };
        assert_eq!(before, expected);
        assert_eq!(after, expected);
    }

    #[test]
    fn rejects_missing_or_unknown_arguments() {
        assert!(matches!(
            parse_serve_args(args(&["serve", "--role", "hub"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_serve_args(args(&["-c", "x.toml", "serve", "--role", "bogus"])),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_serve_args(args(&["-c", "x.toml", "run", "--role", "hub"])),
            Err(CliError::Usage(_))
        ));
    }
}
