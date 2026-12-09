use crate::auth;
use crate::error::Result;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthOptions {
    pub profile: Option<String>,
    pub no_browser: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Serve,
    Help,
    Version,
    Auth(AuthOptions),
}

pub fn parse_args<I, S>(args: I) -> std::result::Result<Command, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut iter = args.into_iter().map(Into::into);
    let Some(first) = iter.next() else {
        return Ok(Command::Serve);
    };

    match first.as_str() {
        "--help" | "-h" => {
            if let Some(extra) = iter.next() {
                return Err(format!(
                    "Unexpected argument after {first}: {extra}\nRun `gworkspace-mcp --help` for usage."
                ));
            }
            Ok(Command::Help)
        }
        "--version" | "-V" => {
            if let Some(extra) = iter.next() {
                return Err(format!(
                    "Unexpected argument after {first}: {extra}\nRun `gworkspace-mcp --help` for usage."
                ));
            }
            Ok(Command::Version)
        }
        "auth" => parse_auth_args(iter),
        other => Err(format!(
            "Unknown argument: {other}\nRun `gworkspace-mcp --help` for usage."
        )),
    }
}

fn parse_auth_args(mut iter: impl Iterator<Item = String>) -> std::result::Result<Command, String> {
    let mut opts = AuthOptions {
        profile: None,
        no_browser: false,
    };

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(Command::Help),
            "--no-browser" => opts.no_browser = true,
            "--profile" => {
                let Some(value) = iter.next() else {
                    return Err("Missing value for --profile.".to_string());
                };
                validate_profile_flag(&value)?;
                opts.profile = Some(value);
            }
            _ if arg.starts_with("--profile=") => {
                let value = &arg["--profile=".len()..];
                validate_profile_flag(value)?;
                opts.profile = Some(value.to_string());
            }
            other => {
                return Err(format!(
                    "Unknown argument for auth: {other}\nRun `gworkspace-mcp --help` for usage."
                ));
            }
        }
    }

    Ok(Command::Auth(opts))
}

fn validate_profile_flag(value: &str) -> std::result::Result<(), String> {
    if !auth::is_valid_profile(value) {
        return Err(
            "Invalid --profile value: must contain only alphanumeric characters, hyphens, or underscores."
                .to_string(),
        );
    }
    Ok(())
}

pub fn print_version() {
    println!("gworkspace-mcp {}", env!("CARGO_PKG_VERSION"));
}

pub fn print_help() {
    println!(
        "\
gworkspace-mcp {}
MCP server for Google Workspace (Docs, Sheets, Drive, Gmail, Calendar, Apps Script)

Usage:
  gworkspace-mcp                    Start the stdio MCP server
  gworkspace-mcp auth [OPTIONS]     Run interactive OAuth 2.0 loopback login
  gworkspace-mcp --help             Show this help message
  gworkspace-mcp --version          Show version information

Auth options:
  --profile NAME    Store token under a named profile subdirectory
  --no-browser      Print the consent URL without opening a browser

Environment variables:
  GOOGLE_CLIENT_ID              OAuth 2.0 client ID (or use credentials.json)
  GOOGLE_CLIENT_SECRET          OAuth 2.0 client secret (or use credentials.json)
  GOOGLE_MCP_PROFILE            Default profile name
  GMAIL_ATTACHMENT_ROOTS        Allowed directories for Gmail attachments
  GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS  Allowed directories for Drive downloads",
        env!("CARGO_PKG_VERSION")
    );
}

pub async fn run_auth(opts: AuthOptions) -> Result<()> {
    auth::run_oauth_login(opts.profile.as_deref(), opts.no_browser).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_handles_serve_help_version_and_auth_flags() {
        assert_eq!(parse_args::<[&str; 0], &str>([]).unwrap(), Command::Serve);
        assert_eq!(parse_args(["--help"]).unwrap(), Command::Help);
        assert_eq!(parse_args(["-h"]).unwrap(), Command::Help);
        assert_eq!(parse_args(["auth", "--help"]).unwrap(), Command::Help);
        assert_eq!(parse_args(["--version"]).unwrap(), Command::Version);
        assert_eq!(parse_args(["-V"]).unwrap(), Command::Version);

        assert_eq!(
            parse_args(["auth"]).unwrap(),
            Command::Auth(AuthOptions {
                profile: None,
                no_browser: false,
            })
        );
        assert_eq!(
            parse_args(["auth", "--profile", "work", "--no-browser"]).unwrap(),
            Command::Auth(AuthOptions {
                profile: Some("work".to_string()),
                no_browser: true,
            })
        );
        assert_eq!(
            parse_args(["auth", "--no-browser", "--profile=personal_1"]).unwrap(),
            Command::Auth(AuthOptions {
                profile: Some("personal_1".to_string()),
                no_browser: true,
            })
        );
    }

    #[test]
    fn parse_args_rejects_invalid_flags_and_profiles() {
        assert!(parse_args(["--unknown"]).is_err());
        assert!(parse_args(["serve"]).is_err());
        assert!(parse_args(["--version", "extra"]).is_err());
        assert!(parse_args(["auth", "--profile"]).is_err());
        assert!(parse_args(["auth", "--profile="]).is_err());
        assert!(parse_args(["auth", "--profile", "../bad"]).is_err());
        assert!(parse_args(["auth", "--bogus"]).is_err());
    }
}
